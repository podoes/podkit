//! What a signed-in caller may do with external resources. No function here returns a
//! literal value.

use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use super::{Consumer, ExternalResource, Preset, SealedVar, Stored, VarSource};
use crate::audit::{self, Diff, Target};
use crate::auth::permission::{Action, Resource, authorize};
use crate::db::is_unique_violation;
use crate::error::{AppResult, ServerError};
use crate::ids::{EnvironmentId, ExternalResourceId, ProjectId, TeamId, UserId};
use crate::shared_env::resolve::{self, RefScope};
use crate::state::AppState;
use crate::{environments, scope, validate};

pub const MAX_VARS: usize = 50;
const MAX_VALUE_BYTES: usize = 64 * 1024;
const NAME_CONSTRAINT: &str = "external_resources_environment_id_name_key";

fn validation(message: impl Into<String>) -> ServerError {
	ServerError::Validation(message.into())
}

/// A variable to set. `value` is the literal, or the secret reference.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct VarInput {
	pub key: String,
	#[serde(default)]
	pub source: VarSource,
	pub value: String,
}

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct NewExternal {
	/// The project's first when `None`.
	#[serde(default)]
	pub environment_id: Option<EnvironmentId>,
	pub name: String,
	pub preset: Preset,
	#[serde(default)]
	pub detail: String,
	#[serde(default)]
	pub variables: Vec<VarInput>,
}

/// What to change. A resource is not renamed: references are by name.
#[derive(Debug, Clone, Default, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", schemars(rename = "ExternalResourcesChange"))]
pub struct Change {
	#[serde(default)]
	pub preset: Option<Preset>,
	#[serde(default)]
	pub detail: Option<String>,
	/// Added, or replaced.
	#[serde(default)]
	pub set: Vec<VarInput>,
	#[serde(default)]
	pub unset: Vec<String>,
}

/// A variable as it is read: its name, and for a secret the reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct VarView {
	pub key: String,
	pub source: VarSource,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub reference: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "ExternalResourcesSummary"))]
pub struct Summary {
	#[serde(flatten)]
	pub resource: ExternalResource,
	pub variables: Vec<VarView>,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "ExternalResourcesDetail"))]
pub struct Detail {
	#[serde(flatten)]
	pub summary: Summary,
	/// The applications and stacks of the environment that refer to it.
	pub used_by: Vec<Consumer>,
}

fn view(s: &AppState, stored: Stored) -> Summary {
	let variables = stored
		.vars
		.into_iter()
		.map(|v| VarView {
			// Only a reference is ever opened here.
			reference: (v.source == VarSource::Secret)
				.then(|| s.secrets.decrypt(&v.value).ok())
				.flatten(),
			key: v.key,
			source: v.source,
		})
		.collect();
	Summary {
		resource: stored.resource,
		variables,
	}
}

fn check_name(name: &str) -> AppResult<&str> {
	let name = name.trim();
	if name.is_empty()
		|| name.chars().count() > 60
		|| resolve::external_reference(name, "K").is_none()
	{
		return Err(validation(
			"a name has 1 to 60 characters and no { or }: references are written with it",
		));
	}
	Ok(name)
}

fn check_detail(detail: &str) -> AppResult<&str> {
	let detail = detail.trim();
	if detail.chars().count() > 255 || detail.chars().any(char::is_control) {
		return Err(validation("the host has at most 255 characters"));
	}
	Ok(detail)
}

/// The sealed form of each variable, after its checks. A secret reference takes what writing
/// one into an application takes.
async fn seal(
	s: &AppState,
	user: UserId,
	team: TeamId,
	vars: &[VarInput],
) -> AppResult<Vec<(String, VarSource, Vec<u8>)>> {
	let mut out: Vec<(String, VarSource, Vec<u8>)> = Vec::with_capacity(vars.len());
	for var in vars {
		let key = var.key.trim();
		if !validate::env_key(key) || key.len() > 255 {
			return Err(validation(
				"a variable name is letters, digits and underscores, and does not start with a digit",
			));
		}
		if out.iter().any(|(k, ..)| k == key) {
			return Err(validation(format!("{key} is given twice")));
		}
		if var.value.len() > MAX_VALUE_BYTES {
			return Err(validation("a value can be at most 64 KiB"));
		}
		let value = match var.source {
			VarSource::Literal => var.value.as_str(),
			VarSource::Secret => {
				let value = var.value.trim();
				let refs = resolve::refs(value);
				let one = matches!(refs.as_slice(), [r] if r.scope == RefScope::Secret)
					&& resolve::substitute(value, |_| Some(String::new()))
						.is_ok_and(|v| v.is_empty());
				if !one {
					return Err(validation(format!(
						"{key} takes one secret reference, such as ${{{{secret.vault.path:field}}}}"
					)));
				}
				crate::shared_env::service::authorize_refs(&s.db, user, team, [value]).await?;
				value
			}
		};
		let sealed = s.secrets.encrypt(value).map_err(|e| {
			tracing::error!("failed to encrypt an external variable: {e}");
			ServerError::Internal
		})?;
		out.push((key.to_owned(), var.source, sealed));
	}
	Ok(out)
}

fn name_taken(e: sqlx::Error) -> ServerError {
	if is_unique_violation(&e, NAME_CONSTRAINT) {
		ServerError::Conflict(
			"an external resource with that name already exists in this environment".to_owned(),
		)
	} else {
		e.into()
	}
}

/// A resource of a team's project, else `NotFound`.
async fn scoped(
	db: &PgPool,
	team: TeamId,
	project: ProjectId,
	id: ExternalResourceId,
) -> AppResult<Stored> {
	let found: bool = sqlx::query_scalar(
		"SELECT EXISTS (SELECT 1 FROM external_resources x
			JOIN environments e ON e.id = x.environment_id
			JOIN projects p ON p.id = e.project_id
		WHERE x.id = $1 AND p.id = $2 AND p.team_id = $3)",
	)
	.bind(id)
	.bind(project)
	.bind(team)
	.fetch_one(db)
	.await?;
	match super::find(db, id).await? {
		Some(stored) if found => Ok(stored),
		_ => Err(ServerError::NotFound),
	}
}

/// The resources of a project, or of one environment; needs `read external_resource`.
///
/// # Errors
/// `Forbidden`, or the project is not the team's.
pub async fn list_in_project(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	environment: Option<EnvironmentId>,
) -> AppResult<Vec<Summary>> {
	authorize(&s.db, user, team, Action::Read, Resource::ExternalResource).await?;
	let project = scope::project(&s.db, team, project).await?;
	Ok(super::list(&s.db, project.id, environment)
		.await?
		.into_iter()
		.map(|stored| view(s, stored))
		.collect())
}

/// One resource with what refers to it; needs `read external_resource`.
///
/// # Errors
/// `Forbidden`, `NotFound`.
pub async fn get(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: ExternalResourceId,
) -> AppResult<Detail> {
	authorize(&s.db, user, team, Action::Read, Resource::ExternalResource).await?;
	let stored = scoped(&s.db, team, project, id).await?;
	detail(s, stored).await
}

async fn detail(s: &AppState, stored: Stored) -> AppResult<Detail> {
	let name = &stored.resource.name;
	let mut used_by = super::consumers(s, stored.resource.environment_id, RefScope::Ext).await?;
	for consumer in &mut used_by {
		consumer.reads.retain(|r| &r.resource == name);
	}
	used_by.retain(|c| !c.reads.is_empty());
	Ok(Detail {
		summary: view(s, stored),
		used_by,
	})
}

fn keys<'a>(vars: impl Iterator<Item = &'a str>) -> String {
	vars.collect::<Vec<_>>().join(", ")
}

/// Makes a resource; needs `create external_resource`, and for a secret variable what writing
/// a secret reference takes.
///
/// # Errors
/// `Forbidden`, a refused field, or the name is taken.
pub async fn create(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	new: NewExternal,
) -> AppResult<Summary> {
	let db = &s.db;
	authorize(db, user, team, Action::Create, Resource::ExternalResource).await?;
	let project = scope::project(db, team, project).await?;
	let environment =
		environments::service::resolve(db, team, project.id, new.environment_id).await?;
	let name = check_name(&new.name)?.to_owned();
	let detail = check_detail(&new.detail)?.to_owned();
	if new.variables.len() > MAX_VARS {
		return Err(validation("a resource holds at most 50 variables"));
	}
	let sealed = seal(s, user, team, &new.variables).await?;
	let stored = Stored {
		resource: ExternalResource {
			id: ExternalResourceId(0),
			environment_id: environment,
			name,
			preset: new.preset,
			detail,
			created_at: time::OffsetDateTime::now_utc(),
		},
		vars: sealed
			.into_iter()
			.map(|(key, source, value)| SealedVar {
				resource_id: ExternalResourceId(0),
				key,
				source,
				value,
			})
			.collect(),
	};
	let mut tx = db.begin().await?;
	let id = super::insert(&mut tx, environment, &stored)
		.await
		.map_err(name_taken)?;
	tx.commit().await?;
	let made = super::find(db, id).await?.ok_or(ServerError::NotFound)?;
	audit::log(
		db,
		user,
		team,
		"external.create",
		Target::new("external", id)
			.named(&made.resource.name)
			.in_project(project.id),
		Diff::new()
			.set("name", made.resource.name.clone())
			.set("preset", made.resource.preset.slug())
			.set("variables", keys(made.vars.iter().map(|v| v.key.as_str()))),
	)
	.await;
	Ok(view(s, made))
}

/// Changes the preset, the host and the variables; needs `update external_resource`.
/// Applications see new values at their next deploy.
///
/// # Errors
/// `Forbidden`, `NotFound`, a refused field, or removing a variable that is referred to.
pub async fn update(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: ExternalResourceId,
	change: Change,
) -> AppResult<Detail> {
	let db = &s.db;
	authorize(db, user, team, Action::Update, Resource::ExternalResource).await?;
	let stored = scoped(db, team, project, id).await?;
	let preset = change.preset.unwrap_or(stored.resource.preset);
	let detail = match &change.detail {
		Some(detail) => check_detail(detail)?.to_owned(),
		None => stored.resource.detail.clone(),
	};
	let sealed = seal(s, user, team, &change.set).await?;
	let kept = stored
		.vars
		.iter()
		.filter(|v| !change.unset.contains(&v.key) && !sealed.iter().any(|(k, ..)| *k == v.key));
	if kept.count() + sealed.len() > MAX_VARS {
		return Err(validation("a resource holds at most 50 variables"));
	}
	if !change.unset.is_empty() {
		let readers: Vec<String> = self::detail(s, stored.clone())
			.await?
			.used_by
			.into_iter()
			.filter(|c| c.reads.iter().any(|r| change.unset.contains(&r.key)))
			.map(|c| c.name)
			.collect();
		if !readers.is_empty() {
			return Err(ServerError::Conflict(format!(
				"Still referred to by {}. Remove those variables there first.",
				readers.join(", ")
			)));
		}
	}
	let mut tx = db.begin().await?;
	sqlx::query("UPDATE external_resources SET preset = $2, detail = $3 WHERE id = $1")
		.bind(id)
		.bind(preset)
		.bind(&detail)
		.execute(&mut *tx)
		.await?;
	sqlx::query("DELETE FROM external_vars WHERE resource_id = $1 AND key = ANY($2)")
		.bind(id)
		.bind(&change.unset)
		.execute(&mut *tx)
		.await?;
	for (key, source, value) in &sealed {
		super::upsert_var(&mut tx, id, key, *source, value).await?;
	}
	tx.commit().await?;
	audit::log(
		db,
		user,
		team,
		"external.update",
		Target::new("external", id)
			.named(&stored.resource.name)
			.in_project(project),
		Diff::new()
			.changed("preset", stored.resource.preset.slug(), preset.slug())
			.changed("detail", stored.resource.detail.clone(), detail)
			.set(
				"variables_set",
				keys(sealed.iter().map(|(k, ..)| k.as_str())),
			)
			.set(
				"variables_removed",
				keys(change.unset.iter().map(String::as_str)),
			),
	)
	.await;
	let stored = scoped(db, team, project, id).await?;
	self::detail(s, stored).await
}

/// Deletes a resource nothing refers to; needs `delete external_resource`.
///
/// # Errors
/// `Forbidden`, `NotFound`, or `Conflict` naming what refers to it.
pub async fn remove(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: ExternalResourceId,
) -> AppResult<ExternalResourceId> {
	let db = &s.db;
	authorize(db, user, team, Action::Delete, Resource::ExternalResource).await?;
	let stored = scoped(db, team, project, id).await?;
	let name = stored.resource.name.clone();
	let used_by = detail(s, stored).await?.used_by;
	if !used_by.is_empty() {
		let names: Vec<String> = used_by.into_iter().map(|c| c.name).collect();
		return Err(ServerError::Conflict(format!(
			"{name} is still referred to by {}. Unwire them first.",
			names.join(", ")
		)));
	}
	sqlx::query("DELETE FROM external_resources WHERE id = $1")
		.bind(id)
		.execute(db)
		.await?;
	audit::log(
		db,
		user,
		team,
		"external.delete",
		Target::new("external", id).named(&name).in_project(project),
		Diff::new().set("name", name.clone()),
	)
	.await;
	Ok(id)
}
