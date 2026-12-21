//! Environment use cases shared by the JSON API and the web UI: authorize,
//! then scope, then validate, then touch the database. Environments belong to
//! a project, so they reuse the `project` permissions: `read` to look,
//! `create` to add, `update` to rename and reorder, `delete` to remove.

use sqlx::PgPool;

use super::Environment;
use crate::audit::{self, Diff, Target};
use crate::auth::permission::{Action, Resource, authorize};
use crate::db;
use crate::error::{AppResult, ServerError};
use crate::ids::{EnvironmentId, ProjectId, TeamId, UserId};
use crate::networks;
use crate::scope;
use crate::state::AppState;
use crate::validate;

/// Constraint violated when a project reuses an environment slug.
const SLUG_UNIQUE: &str = "environments_project_id_slug_key";

const MAX_NAME_LEN: usize = 60;

/// Slugs the web UI keeps for its own pages under `/projects/{p}/`: an environment's page
/// is `/projects/{p}/{slug}`, so these would shadow it.
const RESERVED_SLUGS: &[&str] = &[
	"apps",
	"databases",
	"models",
	"environments",
	"stacks",
	"templates",
	"iac",
	"canvas",
];

/// How many resources a refusal to delete names before saying "and N more".
const LISTED: usize = 8;

pub(super) fn validate_fields(name: &str, slug: &str) -> AppResult<String> {
	let name = name.trim();
	validate::text("Name", name, MAX_NAME_LEN)?;
	if !validate::slug(slug) {
		return Err(ServerError::Validation(
			"Slug must be 1 to 60 lowercase letters, digits or hyphens, and not start or end with a hyphen."
				.to_owned(),
		));
	}
	if RESERVED_SLUGS.contains(&slug) {
		return Err(ServerError::Validation(format!(
			"The slug \"{slug}\" is reserved; pick another."
		)));
	}
	Ok(name.to_owned())
}

pub(super) fn slug_conflict(e: sqlx::Error) -> ServerError {
	if db::is_unique_violation(&e, SLUG_UNIQUE) {
		ServerError::Conflict(
			"An environment with that slug already exists in this project.".to_owned(),
		)
	} else {
		e.into()
	}
}

/// Adds an environment at the end of the project's list; needs `create project`.
pub async fn create(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	name: &str,
	slug: &str,
) -> AppResult<Environment> {
	authorize(db, user, team, Action::Create, Resource::Project).await?;
	scope::project(db, team, project).await?;
	let name = validate_fields(name, slug)?;
	let environment = super::insert(db, project, &name, slug)
		.await
		.map_err(slug_conflict)?;
	audit::log(
		db,
		user,
		team,
		"environment.create",
		Target::new("environment", environment.id)
			.named(slug)
			.in_project(project),
		Diff::new().set("name", name).set("slug", slug),
	)
	.await;
	Ok(environment)
}

/// A project's environments in display order; needs `read project`.
pub async fn list(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	project: ProjectId,
) -> AppResult<Vec<Environment>> {
	authorize(db, user, team, Action::Read, Resource::Project).await?;
	scope::project(db, team, project).await?;
	Ok(super::list_by_project(db, project).await?)
}

/// One environment; needs `read project`. An environment of another team or
/// project is `EnvironmentNotFound`.
pub async fn get(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: EnvironmentId,
) -> AppResult<Environment> {
	authorize(db, user, team, Action::Read, Resource::Project).await?;
	scope::environment(db, team, project, id).await
}

/// Renames an environment, and changes its slug when `slug` is given; needs
/// `update project`. Resources keep pointing at it by id.
pub async fn rename(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: EnvironmentId,
	name: &str,
	slug: Option<&str>,
) -> AppResult<Environment> {
	authorize(db, user, team, Action::Update, Resource::Project).await?;
	let current = scope::environment(db, team, project, id).await?;
	let slug = slug.unwrap_or(&current.slug);
	let name = validate_fields(name, slug)?;
	let updated = super::update(db, current.id, &name, slug)
		.await
		.map_err(slug_conflict)?;
	audit::log(
		db,
		user,
		team,
		"environment.update",
		Target::new("environment", updated.id)
			.named(&updated.slug)
			.in_project(project),
		Diff::new()
			.changed("name", current.name.clone(), updated.name.clone())
			.changed("slug", current.slug.clone(), updated.slug.clone()),
	)
	.await;
	Ok(updated)
}

/// Puts the project's environments in the order given; needs `update project`.
/// `order` must name every environment of the project exactly once. The first
/// becomes the default environment of the resource endpoints.
pub async fn reorder(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	order: &[EnvironmentId],
) -> AppResult<Vec<Environment>> {
	authorize(db, user, team, Action::Update, Resource::Project).await?;
	scope::project(db, team, project).await?;

	let mut tx = db.begin().await?;
	// The rows in id order, whatever order `order` names them in: two reorders that update them
	// in different orders would each hold a row the other wants.
	sqlx::query("SELECT id FROM environments WHERE project_id = $1 ORDER BY id FOR UPDATE")
		.bind(project)
		.fetch_all(&mut *tx)
		.await?;
	let current = super::list_by_project(&mut *tx, project).await?;
	let mut want: Vec<_> = order.iter().map(|i| i.0).collect();
	let mut have: Vec<_> = current.iter().map(|e| e.id.0).collect();
	want.sort_unstable();
	have.sort_unstable();
	if want != have {
		return Err(ServerError::Validation(
			"The order must list every environment of the project exactly once.".to_owned(),
		));
	}
	for (position, id) in order.iter().enumerate() {
		let position = i32::try_from(position).unwrap_or(i32::MAX);
		super::set_position(&mut *tx, *id, position).await?;
	}
	let environments = super::list_by_project(&mut *tx, project).await?;
	tx.commit().await?;
	audit::log(
		db,
		user,
		team,
		"environment.reorder",
		Target::new("project", project).in_project(project),
		Diff::new().set(
			"order",
			environments
				.iter()
				.map(|e| e.slug.clone())
				.collect::<Vec<_>>(),
		),
	)
	.await;
	Ok(environments)
}

/// Deletes an environment; needs `delete project`. Refused with a 409 when the
/// environment still holds resources (the message names them) and when it is
/// the project's last environment. Once it is gone, its Podman networks are removed from the
/// servers in the background ([`crate::networks::cleanup`]).
pub async fn remove(
	state: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: EnvironmentId,
) -> AppResult<Environment> {
	let db = &state.db;
	authorize(db, user, team, Action::Delete, Resource::Project).await?;
	let environment = scope::environment(db, team, project, id).await?;

	if super::list_by_project(db, project).await?.len() <= 1 {
		return Err(ServerError::Conflict(
			"A project needs at least one environment, so the last one can't be deleted."
				.to_owned(),
		));
	}
	not_empty(db, &environment).await?;

	// The `networks` rows go with the environment, so the servers are read first.
	let servers = {
		let mut conn = db.acquire().await?;
		networks::cleanup::servers_of_environments(&mut conn, &[environment.id]).await?
	};
	// A resource created after the check above trips the foreign key.
	super::delete(db, environment.id).await.map_err(|e| {
		if db::is_reference_violation(&e) {
			ServerError::Conflict(
				"The environment still has resources; move or delete them first.".to_owned(),
			)
		} else {
			e.into()
		}
	})?;
	networks::cleanup::kick(state, servers);
	audit::log(
		db,
		user,
		team,
		"environment.delete",
		Target::new("environment", environment.id)
			.named(&environment.slug)
			.in_project(project),
		Diff::new().set("name", environment.name.clone()),
	)
	.await;
	Ok(environment)
}

async fn not_empty(db: &PgPool, environment: &Environment) -> AppResult<()> {
	let resources = super::resources(db, environment.id).await?;
	if resources.is_empty() {
		return Ok(());
	}
	Err(ServerError::Conflict(format!(
		"The {} environment still has resources; move or delete them first: {}.",
		environment.name,
		list_resources(&resources)
	)))
}

/// `application web, database db and 2 more`: the first few `(kind, name)` pairs and a count of
/// the rest.
pub(crate) fn list_resources(resources: &[(String, String)]) -> String {
	let mut listed: Vec<String> = resources
		.iter()
		.take(LISTED)
		.map(|(kind, name)| format!("{kind} {name}"))
		.collect();
	if resources.len() > LISTED {
		listed.push(format!("and {} more", resources.len() - LISTED));
	}
	listed.join(", ")
}

/// The environment a resource goes in: `requested` when given (it must belong
/// to `project`, else `EnvironmentNotFound`), otherwise the project's first.
/// No permission check: the resource's own service has already authorized the
/// caller and scoped the project.
pub async fn resolve(
	db: &PgPool,
	team: TeamId,
	project: ProjectId,
	requested: Option<EnvironmentId>,
) -> AppResult<EnvironmentId> {
	match requested {
		Some(id) => Ok(scope::environment(db, team, project, id).await?.id),
		None => super::first(db, project)
			.await?
			.ok_or(ServerError::EnvironmentNotFound),
	}
}
