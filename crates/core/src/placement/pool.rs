//! The servers an environment may place resources on.

use serde::Serialize;
use sqlx::PgPool;

use crate::audit::{self, Diff, Target};
use crate::auth::permission::{Action, Resource, authorize};
use crate::error::AppResult;
use crate::ids::{EnvironmentId, ProjectId, ServerId, TeamId, UserId};
use crate::scope;
use crate::state::AppState;

/// One server of a pool.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct PoolServer {
	pub id: ServerId,
	pub name: String,
	/// False for a server another team lent to this one.
	pub owned: bool,
}

/// The pool, leaving out a server whose grant was revoked after it was added.
///
/// # Errors
/// `Forbidden` without `read project`; the environment is not the team's.
pub async fn list(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	environment: EnvironmentId,
) -> AppResult<Vec<PoolServer>> {
	authorize(db, user, team, Action::Read, Resource::Project).await?;
	scope::environment(db, team, project, environment).await?;
	Ok(sqlx::query_as::<_, PoolServer>(
		"SELECT s.id, s.name, s.team_id = $1 AS owned
		FROM environment_servers p JOIN servers s ON s.id = p.server_id
		WHERE p.environment_id = $2
			AND (s.team_id = $1
				OR EXISTS (SELECT 1 FROM server_grants g WHERE g.server_id = s.id AND g.team_id = $1))
		ORDER BY s.name, s.id",
	)
	.bind(team)
	.bind(environment)
	.fetch_all(db)
	.await?)
}

/// Replaces the pool. Every server must be one the team owns or was granted; an empty list
/// removes the pool.
///
/// # Errors
/// `Forbidden` without `update project`; `ServerNotFound` for a server the team may not use.
pub async fn set(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	environment: EnvironmentId,
	servers: &[ServerId],
) -> AppResult<Vec<PoolServer>> {
	authorize(&s.db, user, team, Action::Update, Resource::Project).await?;
	let env = scope::environment(&s.db, team, project, environment).await?;
	let mut ids = servers.to_vec();
	ids.sort_by_key(|id| id.0);
	ids.dedup();
	let mut names = Vec::new();
	for id in &ids {
		names.push(scope::placeable_server(&s.db, team, *id).await?.name);
	}
	let mut tx = s.db.begin().await?;
	sqlx::query("DELETE FROM environment_servers WHERE environment_id = $1")
		.bind(env.id)
		.execute(&mut *tx)
		.await?;
	for id in &ids {
		sqlx::query("INSERT INTO environment_servers (environment_id, server_id) VALUES ($1, $2)")
			.bind(env.id)
			.bind(id)
			.execute(&mut *tx)
			.await?;
	}
	tx.commit().await?;
	audit::log(
		&s.db,
		user,
		team,
		"environment.pool",
		Target::new("environment", env.id).named(&env.name),
		Diff::new().set("servers", names.join(", ").as_str()),
	)
	.await;
	list(&s.db, user, team, project, env.id).await
}
