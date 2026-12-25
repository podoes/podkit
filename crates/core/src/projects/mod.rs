//! Projects: group a team's applications.

pub mod graph;
pub mod nav;
pub mod overview;
mod routes;
pub mod service;
pub mod trends;

#[cfg(test)]
mod lock_order_tests;
#[cfg(test)]
mod race_tests;
#[cfg(test)]
mod view_tests;

pub use routes::router;

use crate::ids::{ProjectId, TeamId};

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Project {
	pub id: ProjectId,
	pub team_id: TeamId,
	pub name: String,
	/// URL-safe unique identifier, scoped to the team.
	pub slug: String,
}

pub async fn list_by_team(
	db: impl sqlx::PgExecutor<'_>,
	team: TeamId,
) -> Result<Vec<service::ProjectSummary>, sqlx::Error> {
	let rows = sqlx::query!(
		r#"
			SELECT p.id AS "id: ProjectId", p.team_id AS "team_id: TeamId", p.name, p.slug
			FROM projects p
			WHERE p.team_id = $1
			ORDER BY p.name, p.id
		"#,
		team as TeamId
	)
	.fetch_all(db)
	.await?;
	Ok(rows
		.into_iter()
		.map(|r| service::ProjectSummary {
			project: Project {
				id: r.id,
				team_id: r.team_id,
				name: r.name,
				slug: r.slug,
			},
		})
		.collect())
}

pub async fn insert(
	db: impl sqlx::PgExecutor<'_>,
	team: TeamId,
	name: &str,
	slug: &str,
) -> Result<Project, sqlx::Error> {
	sqlx::query_as!(
		Project,
		r#"
			INSERT INTO projects (id, team_id, name, slug)
			VALUES ($1, $2, $3, $4)
			RETURNING id AS "id: ProjectId", team_id AS "team_id: TeamId", name, slug
		"#,
		ProjectId::generate() as ProjectId,
		team as TeamId,
		name,
		slug
	)
	.fetch_one(db)
	.await
}

/// Holds the project's row for the rest of the transaction, the way [`crate::teams::hold`] holds a
/// team: a transaction that adds several rows under a project takes it first, after the team,
/// so the order is team, project, server for every one of them and for a delete (a team
/// delete takes the team and then its projects, a project delete [`lock`]s the project).
/// `FOR KEY SHARE` is what the foreign key takes, so no writer conflicts that did not before.
///
/// # Errors
/// `ProjectNotFound` when the project is gone, or is another team's.
pub(crate) async fn hold(
	tx: &mut sqlx::PgConnection,
	team: TeamId,
	id: ProjectId,
) -> crate::error::AppResult<()> {
	sqlx::query_scalar::<_, i64>(
		"SELECT id FROM projects WHERE id = $1 AND team_id = $2 FOR KEY SHARE",
	)
	.bind(id.0)
	.bind(team.0)
	.fetch_optional(tx)
	.await?
	.map(|_| ())
	.ok_or(crate::error::ServerError::ProjectNotFound)
}

/// Takes the project's row `FOR UPDATE` for the rest of the transaction, the first step of a
/// delete (see [`service::remove`]).
///
/// # Errors
/// `ProjectNotFound` when the project is gone, or is another team's.
pub(crate) async fn lock(
	tx: &mut sqlx::PgConnection,
	team: TeamId,
	id: ProjectId,
) -> crate::error::AppResult<()> {
	sqlx::query_scalar::<_, i64>(
		"SELECT id FROM projects WHERE id = $1 AND team_id = $2 FOR UPDATE",
	)
	.bind(id.0)
	.bind(team.0)
	.fetch_optional(tx)
	.await?
	.map(|_| ())
	.ok_or(crate::error::ServerError::ProjectNotFound)
}

pub async fn delete(
	db: impl sqlx::PgExecutor<'_>,
	team: TeamId,
	id: ProjectId,
) -> Result<(), sqlx::Error> {
	sqlx::query!(
		"DELETE FROM projects WHERE id = $1 AND team_id = $2",
		id as ProjectId,
		team as TeamId
	)
	.execute(db)
	.await?;
	Ok(())
}

/// The team a project belongs to; `None` when there is no such project.
pub async fn team_of(
	db: impl sqlx::PgExecutor<'_>,
	id: ProjectId,
) -> Result<Option<TeamId>, sqlx::Error> {
	sqlx::query_scalar("SELECT team_id FROM projects WHERE id = $1")
		.bind(id)
		.fetch_optional(db)
		.await
}

/// What lives in a project, as `(kind, name)` pairs: applications, databases, models, then
/// stacks.
pub async fn resources(
	db: impl sqlx::PgExecutor<'_>,
	id: ProjectId,
) -> Result<Vec<(String, String)>, sqlx::Error> {
	sqlx::query_as(
		"SELECT kind, name FROM (
			SELECT 'application' AS kind, name, 0 AS ord, id FROM applications WHERE project_id = $1
			UNION ALL
			SELECT 'database', name, 1, id FROM databases WHERE project_id = $1
			UNION ALL
			SELECT 'model', name, 2, id FROM models WHERE project_id = $1
			UNION ALL
			SELECT 'stack', name, 3, id FROM stacks WHERE project_id = $1
			UNION ALL
			SELECT 'volume', v.label, 4, v.id FROM volumes v
				JOIN environments e ON e.id = v.environment_id
				WHERE e.project_id = $1 AND v.standalone
			UNION ALL
			SELECT 'storage bucket', b.name, 5, b.id FROM buckets b
				JOIN environments e ON e.id = b.environment_id
				WHERE e.project_id = $1
			UNION ALL
			SELECT 'external resource', x.name, 5, x.id FROM external_resources x
				JOIN environments e ON e.id = x.environment_id
				WHERE e.project_id = $1
		) r ORDER BY ord, id",
	)
	.bind(id.0)
	.fetch_all(db)
	.await
}

pub async fn update_name(
	db: impl sqlx::PgExecutor<'_>,
	id: ProjectId,
	name: &str,
) -> Result<Project, sqlx::Error> {
	sqlx::query_as!(
		Project,
		r#"
			UPDATE projects SET name = $2 WHERE id = $1
			RETURNING id AS "id: ProjectId", team_id AS "team_id: TeamId", name, slug
		"#,
		id as ProjectId,
		name
	)
	.fetch_one(db)
	.await
}
