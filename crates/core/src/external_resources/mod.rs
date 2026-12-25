//! Services outside podkit (`external_resources`): a name in an environment and variables
//! that applications and stacks of it read with `${{ext.<name>.<KEY>}}`.
//!
//! A literal value is write-only. It is sealed like an env var and leaves this module only
//! into the environment of what refers to it.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool};
use time::OffsetDateTime;

use crate::ids::{EnvironmentId, ExternalResourceId};
use crate::projects::overview::ResourceKind;
use crate::shared_env::resolve::{self, RefScope, ResolveError};
use crate::state::AppState;

pub mod routes;
pub mod service;

#[cfg(test)]
mod tests;

/// Picks the icon and the names a form starts with; nothing else depends on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[sqlx(type_name = "varchar", rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
#[cfg_attr(feature = "openapi", schemars(rename = "ExternalResourcesPreset"))]
pub enum Preset {
	Postgres,
	Mysql,
	Redis,
	Mongodb,
	S3,
	Custom,
}

impl Preset {
	pub const ALL: [Self; 6] = [
		Self::Postgres,
		Self::Mysql,
		Self::Redis,
		Self::Mongodb,
		Self::S3,
		Self::Custom,
	];

	#[must_use]
	pub const fn slug(self) -> &'static str {
		match self {
			Self::Postgres => "postgres",
			Self::Mysql => "mysql",
			Self::Redis => "redis",
			Self::Mongodb => "mongodb",
			Self::S3 => "s3",
			Self::Custom => "custom",
		}
	}

	/// The variable names a new resource of this kind starts with.
	#[must_use]
	pub const fn keys(self) -> &'static [&'static str] {
		match self {
			Self::Postgres => &["PGHOST", "PGPORT", "PGUSER", "PGPASSWORD", "PGDATABASE"],
			Self::Mysql => &[
				"MYSQL_HOST",
				"MYSQL_PORT",
				"MYSQL_USER",
				"MYSQL_PASSWORD",
				"MYSQL_DATABASE",
			],
			Self::Redis => &["REDIS_URL"],
			Self::Mongodb => &["MONGODB_URI"],
			Self::S3 => &[
				"S3_ENDPOINT",
				"S3_BUCKET",
				"AWS_ACCESS_KEY_ID",
				"AWS_SECRET_ACCESS_KEY",
			],
			Self::Custom => &[],
		}
	}
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, sqlx::Type, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[sqlx(type_name = "varchar", rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
pub enum VarSource {
	/// The value itself.
	#[default]
	Literal,
	/// A `${{secret.<provider>.<ref>}}`; nothing of the secret is stored.
	Secret,
}

/// Row of `external_resources`.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct ExternalResource {
	pub id: ExternalResourceId,
	pub environment_id: EnvironmentId,
	pub name: String,
	pub preset: Preset,
	pub detail: String,
	#[cfg_attr(feature = "openapi", schemars(with = "String"))]
	#[serde(serialize_with = "rfc3339")]
	pub created_at: OffsetDateTime,
}

fn rfc3339<S: serde::Serializer>(t: &OffsetDateTime, s: S) -> Result<S::Ok, S::Error> {
	s.serialize_str(
		&t.format(&time::format_description::well_known::Rfc3339)
			.map_err(serde::ser::Error::custom)?,
	)
}

/// Row of `external_vars`; the value is sealed.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct SealedVar {
	pub resource_id: ExternalResourceId,
	pub key: String,
	pub source: VarSource,
	pub value: Vec<u8>,
}

/// A resource with its sealed variables, ordered by key: what a copy is made of.
#[derive(Debug, Clone)]
pub struct Stored {
	pub resource: ExternalResource,
	pub vars: Vec<SealedVar>,
}

/// An opened variable, for the resolver only.
pub struct Variable {
	pub source: VarSource,
	pub value: String,
}

/// The variables of the resources a set of values names, by resource name and key.
pub type Referenced = HashMap<String, BTreeMap<String, Variable>>;

const COLUMNS: &str = "id, environment_id, name::TEXT AS name, preset, detail::TEXT AS detail, \
	created_at";

async fn with_vars(
	db: &PgPool,
	resources: Vec<ExternalResource>,
) -> Result<Vec<Stored>, sqlx::Error> {
	let ids: Vec<i64> = resources.iter().map(|r| r.id.0).collect();
	let mut vars: Vec<SealedVar> = sqlx::query_as(
		"SELECT resource_id, key::TEXT AS key, source, value FROM external_vars
		WHERE resource_id = ANY($1) ORDER BY resource_id, key",
	)
	.bind(&ids)
	.fetch_all(db)
	.await?;
	Ok(resources
		.into_iter()
		.map(|resource| {
			let (own, rest) = std::mem::take(&mut vars)
				.into_iter()
				.partition(|v| v.resource_id == resource.id);
			vars = rest;
			Stored {
				resource,
				vars: own,
			}
		})
		.collect())
}

/// The resources of a project, or of one environment of it, by name.
///
/// # Errors
/// The database fails.
pub async fn list(
	db: &PgPool,
	project: crate::ids::ProjectId,
	environment: Option<EnvironmentId>,
) -> Result<Vec<Stored>, sqlx::Error> {
	let resources = sqlx::query_as(
		"SELECT x.id, x.environment_id, x.name::TEXT AS name, x.preset, x.detail::TEXT AS detail,
			x.created_at
		FROM external_resources x JOIN environments e ON e.id = x.environment_id
		WHERE e.project_id = $1 AND ($2::bigint IS NULL OR x.environment_id = $2)
		ORDER BY x.name, x.id",
	)
	.bind(project)
	.bind(environment)
	.fetch_all(db)
	.await?;
	with_vars(db, resources).await
}

/// One resource by id, of any environment: the caller checks whose it is.
///
/// # Errors
/// The database fails.
pub async fn find(db: &PgPool, id: ExternalResourceId) -> Result<Option<Stored>, sqlx::Error> {
	let found: Vec<ExternalResource> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
		"SELECT {COLUMNS} FROM external_resources WHERE id = $1"
	)))
	.bind(id)
	.fetch_all(db)
	.await?;
	Ok(with_vars(db, found).await?.pop())
}

/// Stores `stored` as a new resource of `environment`, under the same name.
///
/// # Errors
/// The name is taken, or the database fails.
pub async fn insert(
	conn: &mut PgConnection,
	environment: EnvironmentId,
	stored: &Stored,
) -> Result<ExternalResourceId, sqlx::Error> {
	let id = ExternalResourceId::generate();
	sqlx::query(
		"INSERT INTO external_resources (id, environment_id, name, preset, detail)
		VALUES ($1, $2, $3, $4, $5)",
	)
	.bind(id)
	.bind(environment)
	.bind(&stored.resource.name)
	.bind(stored.resource.preset)
	.bind(&stored.resource.detail)
	.execute(&mut *conn)
	.await?;
	for var in &stored.vars {
		upsert_var(&mut *conn, id, &var.key, var.source, &var.value).await?;
	}
	Ok(id)
}

async fn upsert_var(
	conn: &mut PgConnection,
	id: ExternalResourceId,
	key: &str,
	source: VarSource,
	sealed: &[u8],
) -> Result<(), sqlx::Error> {
	sqlx::query(
		"INSERT INTO external_vars (resource_id, key, source, value) VALUES ($1, $2, $3, $4)
		ON CONFLICT (resource_id, key) DO UPDATE SET source = $3, value = $4",
	)
	.bind(id)
	.bind(key)
	.bind(source)
	.bind(sealed)
	.execute(conn)
	.await?;
	Ok(())
}

/// The opened variables of the resources of `environment` that `own` refers to. No query when
/// nothing refers to one.
pub(crate) async fn referenced(
	s: &AppState,
	environment: EnvironmentId,
	own: &[(String, String)],
) -> Result<Referenced, ResolveError> {
	let names: BTreeSet<&str> = own
		.iter()
		.flat_map(|(_, value)| resolve::refs(value))
		.filter(|r| r.scope == RefScope::Ext)
		.map(|r| r.name)
		.collect();
	let mut out = Referenced::new();
	if names.is_empty() {
		return Ok(out);
	}
	let names: Vec<&str> = names.into_iter().collect();
	let resources: Vec<ExternalResource> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
		"SELECT {COLUMNS} FROM external_resources WHERE environment_id = $1 AND name = ANY($2)"
	)))
	.bind(environment)
	.bind(names)
	.fetch_all(&s.db)
	.await?;
	for stored in with_vars(&s.db, resources).await? {
		let mut vars = BTreeMap::new();
		for var in stored.vars {
			let value = s.secrets.decrypt(&var.value).map_err(|e| {
				tracing::error!(external = stored.resource.id.0, "decrypt failed: {e}");
				ResolveError::Decrypt(format!(
					"{} of external resource {}",
					var.key, stored.resource.name
				))
			})?;
			vars.insert(
				var.key,
				Variable {
					source: var.source,
					value,
				},
			);
		}
		out.insert(stored.resource.name, vars);
	}
	Ok(out)
}

/// An application or stack that reads from external resources of its environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Consumer {
	#[serde(serialize_with = "kind")]
	pub kind: ResourceKind,
	pub id: i64,
	pub name: String,
	/// Its own variables that refer to one: `(variable, resource, resource's variable)`.
	#[serde(rename = "variables")]
	pub reads: Vec<Read>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Read {
	/// The consumer's variable.
	pub name: String,
	/// The external resource's name.
	pub resource: String,
	/// The resource's variable.
	pub key: String,
}

#[allow(clippy::trivially_copy_pass_by_ref, reason = "the shape serde calls")]
fn kind<S: serde::Serializer>(kind: &ResourceKind, s: S) -> Result<S::Ok, S::Error> {
	s.serialize_str(kind.slug())
}

/// What the variables `(name, value)` read from the resources of `scope`.
pub(crate) fn reads<'a>(
	scope: RefScope,
	vars: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Vec<Read> {
	vars.into_iter()
		.flat_map(|(name, value)| {
			resolve::refs(value)
				.into_iter()
				.filter(|r| r.scope == scope)
				.map(move |r| Read {
					name: name.to_owned(),
					resource: r.name.to_owned(),
					key: r.field.unwrap_or_default().to_owned(),
				})
		})
		.collect()
}

/// Every application and stack of `environment` that reads from a resource of `scope`.
pub(crate) async fn consumers(
	s: &AppState,
	environment: EnvironmentId,
	scope: RefScope,
) -> Result<Vec<Consumer>, sqlx::Error> {
	let rows: Vec<(i64, String, String, Vec<u8>)> = sqlx::query_as(
		"SELECT a.id, a.name::TEXT, v.key::TEXT, v.value FROM env_vars v
		JOIN applications a ON a.id = v.application_id
		WHERE a.environment_id = $1 ORDER BY a.name, a.id, v.key",
	)
	.bind(environment)
	.fetch_all(&s.db)
	.await?;
	let mut out: Vec<Consumer> = Vec::new();
	for (id, name, key, sealed) in rows {
		let Ok(value) = s.secrets.decrypt(&sealed) else {
			continue;
		};
		let found = reads(scope, [(key.as_str(), value.as_str())]);
		if found.is_empty() {
			continue;
		}
		match out.last_mut().filter(|c| c.id == id) {
			Some(consumer) => consumer.reads.extend(found),
			None => out.push(Consumer {
				kind: ResourceKind::Application,
				id,
				name,
				reads: found,
			}),
		}
	}
	for stack in crate::stacks::list_by_environment(&s.db, environment).await? {
		let env = crate::stacks::decrypt_env(&s.secrets, &stack).unwrap_or_default();
		let found = reads(scope, env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
		if !found.is_empty() {
			out.push(Consumer {
				kind: ResourceKind::Stack,
				id: stack.id.0,
				name: stack.name,
				reads: found,
			});
		}
	}
	Ok(out)
}
