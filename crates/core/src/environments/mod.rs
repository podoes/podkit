//! Environments: the level between a project and its resources. Every
//! application, database and model lives in exactly one environment of its
//! project (`production`, `staging`, ...).
//!
//! A project's `production` environment is made by a database trigger on
//! `projects`, so it exists from the same statement that creates the project.
//! The composite foreign key `(environment_id, project_id)` on each resource
//! table keeps a resource out of another project's environment.

pub mod clone;
mod routes;
pub mod service;

pub use routes::router;

#[cfg(test)]
mod tests;

use sqlx::PgExecutor;
use time::OffsetDateTime;

use crate::ids::{EnvironmentId, ProjectId};

#[derive(Debug, Clone)]
pub struct Environment {
	pub id: EnvironmentId,
	pub project_id: ProjectId,
	pub name: String,
	/// URL-safe identifier, unique within the project.
	pub slug: String,
	/// Display order within the project; the lowest is the default.
	pub position: i32,
	pub created_at: OffsetDateTime,
}

pub async fn list_by_project(
	db: impl PgExecutor<'_>,
	project: ProjectId,
) -> Result<Vec<Environment>, sqlx::Error> {
	sqlx::query_as!(
		Environment,
		r#"
			SELECT id AS "id: EnvironmentId", project_id AS "project_id: ProjectId",
				name, slug, position, created_at
			FROM environments
			WHERE project_id = $1
			ORDER BY position, id
		"#,
		project as ProjectId
	)
	.fetch_all(db)
	.await
}

/// The project's default environment: the first by position.
pub async fn first(
	db: impl PgExecutor<'_>,
	project: ProjectId,
) -> Result<Option<EnvironmentId>, sqlx::Error> {
	sqlx::query_scalar!(
		r#"
			SELECT id AS "id: EnvironmentId" FROM environments
			WHERE project_id = $1
			ORDER BY position, id
			LIMIT 1
		"#,
		project as ProjectId
	)
	.fetch_optional(db)
	.await
}

pub async fn insert(
	db: impl PgExecutor<'_>,
	project: ProjectId,
	name: &str,
	slug: &str,
) -> Result<Environment, sqlx::Error> {
	sqlx::query_as!(
		Environment,
		r#"
			INSERT INTO environments (id, project_id, name, slug, position)
			VALUES ($1, $2, $3, $4,
				(SELECT COALESCE(MAX(position) + 1, 0) FROM environments WHERE project_id = $2))
			RETURNING id AS "id: EnvironmentId", project_id AS "project_id: ProjectId",
				name, slug, position, created_at
		"#,
		EnvironmentId::generate() as EnvironmentId,
		project as ProjectId,
		name,
		slug
	)
	.fetch_one(db)
	.await
}

pub async fn update(
	db: impl PgExecutor<'_>,
	id: EnvironmentId,
	name: &str,
	slug: &str,
) -> Result<Environment, sqlx::Error> {
	sqlx::query_as!(
		Environment,
		r#"
			UPDATE environments SET name = $2, slug = $3
			WHERE id = $1
			RETURNING id AS "id: EnvironmentId", project_id AS "project_id: ProjectId",
				name, slug, position, created_at
		"#,
		id as EnvironmentId,
		name,
		slug
	)
	.fetch_one(db)
	.await
}

pub async fn set_position(
	db: impl PgExecutor<'_>,
	id: EnvironmentId,
	position: i32,
) -> Result<(), sqlx::Error> {
	sqlx::query!(
		"UPDATE environments SET position = $2 WHERE id = $1",
		id as EnvironmentId,
		position
	)
	.execute(db)
	.await?;
	Ok(())
}

pub async fn delete(db: impl PgExecutor<'_>, id: EnvironmentId) -> Result<(), sqlx::Error> {
	sqlx::query!(
		"DELETE FROM environments WHERE id = $1",
		id as EnvironmentId
	)
	.execute(db)
	.await?;
	Ok(())
}

/// What lives in an environment, as `(kind, name)` pairs: applications, then
/// databases, models, stacks, volumes, external resources, storage buckets, scheduled tasks and the variables shared in it (their names, never values).
pub async fn resources(
	db: impl PgExecutor<'_>,
	id: EnvironmentId,
) -> Result<Vec<(String, String)>, sqlx::Error> {
	sqlx::query_as(
		"SELECT kind, name::TEXT FROM (
			SELECT 'application' AS kind, name, 0 AS ord, id FROM applications
				WHERE environment_id = $1
			UNION ALL
			SELECT 'database', name, 1, id FROM databases WHERE environment_id = $1
			UNION ALL
			SELECT 'model', name, 2, id FROM models WHERE environment_id = $1
			UNION ALL
			SELECT 'stack', name, 3, id FROM stacks WHERE environment_id = $1
			UNION ALL
			SELECT 'volume', label, 4, id FROM volumes
				WHERE environment_id = $1 AND standalone
			UNION ALL
			SELECT 'external resource', name, 5, id FROM external_resources
				WHERE environment_id = $1
			UNION ALL
			SELECT 'storage bucket', name, 5, id FROM buckets WHERE environment_id = $1
			UNION ALL
			SELECT 'scheduled task', name, 6, id FROM cron_tasks WHERE environment_id = $1
			UNION ALL
			SELECT 'shared variable', key, 7, id FROM shared_env_vars WHERE environment_id = $1
		) r
		ORDER BY ord, id",
	)
	.bind(id)
	.fetch_all(db)
	.await
}

/// The optional `?environment_id=` of a resource list endpoint.
#[derive(Debug, Default, serde::Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct EnvironmentFilter {
	#[serde(default)]
	pub environment_id: Option<EnvironmentId>,
}
