//! Lending a server to another team. The grantee may place its applications, databases,
//! models and stacks on it and nothing else: no shell, firewall, bootstrap or settings.

use serde::Serialize;
use sqlx::PgPool;
use time::OffsetDateTime;

use crate::audit::{self, Diff, Target};
use crate::auth::permission::{Action, Resource, authorize};
use crate::error::{AppResult, ServerError};
use crate::ids::{ServerId, TeamId, UserId};
use crate::scope;
use crate::state::AppState;

/// A team a server is lent to.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "PlacementGrantsGrant"))]
pub struct Grant {
	pub team_id: TeamId,
	pub team_name: String,
	pub team_slug: String,
	#[cfg_attr(feature = "openapi", schemars(with = "String"))]
	#[serde(serialize_with = "rfc3339")]
	pub granted_at: OffsetDateTime,
	/// What the team has on the server now; revoking leaves it running.
	pub resources: i64,
}

fn rfc3339<S: serde::Serializer>(t: &OffsetDateTime, s: S) -> Result<S::Ok, S::Error> {
	s.serialize_str(
		&t.format(&time::format_description::well_known::Rfc3339)
			.map_err(serde::ser::Error::custom)?,
	)
}

/// A server lent to the team.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Lent {
	pub server_id: ServerId,
	pub server_name: String,
	pub owner_name: String,
}

/// Teams the server is lent to; only its owning team may ask.
///
/// # Errors
/// `Forbidden` without `read server`; `ServerNotFound` for another team's server.
pub async fn list(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	server: ServerId,
) -> AppResult<Vec<Grant>> {
	authorize(db, user, team, Action::Read, Resource::Server).await?;
	let server = scope::server(db, team, server).await?;
	Ok(sqlx::query_as::<_, Grant>(
		"SELECT g.team_id, t.name AS team_name, t.slug AS team_slug, g.granted_at,
			(SELECT COUNT(*) FROM applications a JOIN projects p ON p.id = a.project_id
				WHERE a.server_id = g.server_id AND p.team_id = g.team_id)
			+ (SELECT COUNT(*) FROM databases d JOIN projects p ON p.id = d.project_id
				WHERE d.server_id = g.server_id AND p.team_id = g.team_id)
			+ (SELECT COUNT(*) FROM models m JOIN projects p ON p.id = m.project_id
				WHERE m.server_id = g.server_id AND p.team_id = g.team_id)
			+ (SELECT COUNT(*) FROM stacks k JOIN projects p ON p.id = k.project_id
				WHERE k.server_id = g.server_id AND p.team_id = g.team_id) AS resources
		FROM server_grants g JOIN teams t ON t.id = g.team_id
		WHERE g.server_id = $1 ORDER BY t.name, t.id",
	)
	.bind(server.id)
	.fetch_all(db)
	.await?)
}

/// Servers other teams lent to this one.
///
/// # Errors
/// `Forbidden` without `read server`.
pub async fn lent_to(db: &PgPool, user: UserId, team: TeamId) -> AppResult<Vec<Lent>> {
	authorize(db, user, team, Action::Read, Resource::Server).await?;
	Ok(sqlx::query_as::<_, Lent>(
		"SELECT s.id AS server_id, s.name AS server_name, t.name AS owner_name
		FROM server_grants g JOIN servers s ON s.id = g.server_id JOIN teams t ON t.id = s.team_id
		WHERE g.team_id = $1 ORDER BY s.name, s.id",
	)
	.bind(team)
	.fetch_all(db)
	.await?)
}

/// Lends the server to the team with this slug.
///
/// # Errors
/// `Forbidden` without `update server`; `ServerNotFound` for another team's server;
/// `Validation` for an unknown team or the owner itself.
pub async fn grant(
	s: &AppState,
	user: UserId,
	team: TeamId,
	server: ServerId,
	grantee_slug: &str,
) -> AppResult<Vec<Grant>> {
	authorize(&s.db, user, team, Action::Update, Resource::Server).await?;
	let server = scope::server(&s.db, team, server).await?;
	let grantee: Option<(TeamId, String)> =
		sqlx::query_as("SELECT id, name FROM teams WHERE slug = $1")
			.bind(grantee_slug.trim())
			.fetch_optional(&s.db)
			.await?;
	let Some((grantee, grantee_name)) = grantee else {
		return Err(ServerError::Validation(format!(
			"No team has the slug \"{}\".",
			grantee_slug.trim()
		)));
	};
	if grantee == team {
		return Err(ServerError::Validation(
			"The server already belongs to this team.".to_string(),
		));
	}
	sqlx::query(
		"INSERT INTO server_grants (server_id, team_id, granted_by) VALUES ($1, $2, $3)
		ON CONFLICT DO NOTHING",
	)
	.bind(server.id)
	.bind(grantee)
	.bind(user)
	.execute(&s.db)
	.await?;
	// The borrower's DNS providers go to this server's agent now, not at the next sync.
	crate::dns_providers::resend_team(s, grantee).await;
	// So does the news that the host's logs are now two teams'.
	crate::log_search::sync::push_server(s, &server).await;
	audit::log(
		&s.db,
		user,
		team,
		"server.grant",
		Target::new("server", server.id).named(&server.name),
		Diff::new().set("team", grantee_name.as_str()),
	)
	.await;
	list(&s.db, user, team, server.id).await
}

/// What a revoke left behind.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Revoked {
	pub team_name: String,
	/// Applications, databases, models and stacks of the team that stay on the server.
	pub still_running: i64,
}

/// Takes the grant back. What the team already runs on the server keeps running and stays
/// theirs to stop or delete; they can no longer place anything new there.
///
/// # Errors
/// `Forbidden` without `update server`; `ServerNotFound` for another team's server.
pub async fn revoke(
	s: &AppState,
	user: UserId,
	team: TeamId,
	server: ServerId,
	grantee: TeamId,
) -> AppResult<Option<Revoked>> {
	authorize(&s.db, user, team, Action::Update, Resource::Server).await?;
	let server = scope::server(&s.db, team, server).await?;
	let found = list(&s.db, user, team, server.id)
		.await?
		.into_iter()
		.find(|g| g.team_id == grantee);
	let Some(found) = found else {
		return Ok(None);
	};
	sqlx::query("DELETE FROM server_grants WHERE server_id = $1 AND team_id = $2")
		.bind(server.id)
		.bind(grantee)
		.execute(&s.db)
		.await?;
	audit::log(
		&s.db,
		user,
		team,
		"server.grant_revoked",
		Target::new("server", server.id).named(&server.name),
		Diff::new()
			.set("team", found.team_name.as_str())
			.set("still_running", found.resources),
	)
	.await;
	Ok(Some(Revoked {
		team_name: found.team_name,
		still_running: found.resources,
	}))
}
