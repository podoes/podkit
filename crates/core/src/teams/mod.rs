//! Teams: the tenancy root. Every other resource belongs to one.

mod routes;
pub mod service;

pub use routes::router;

use sqlx::PgPool;
use time::OffsetDateTime;

use crate::error::{AppResult, ServerError};
use crate::ids::{RoleId, ServerId, TeamId, TeamMemberId, UserId};
use crate::servers;

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Team {
	pub id: TeamId,
	pub name: String,
	pub slug: String,
	pub logo: String,
	/// Hash of the team's picture, when it has one (see `avatars`).
	pub avatar: Option<String>,
}

/// Holds the team's row for the rest of the transaction: a team delete (which takes the row
/// `FOR UPDATE`, see [`crate::admin::service::remove_team`]) waits for it, and one that got there
/// first is seen as the team being gone.
///
/// Every transaction that adds a row pointing at a team takes this lock before any other row
/// it keeps (an invite it consumes, a send it books), so the order is always the team first.
/// A plain insert takes the same lock at its foreign key, but only when it runs, which for
/// an invite accept is after the invite row is held: against a delete that already holds the
/// team and wants the invite, that is a deadlock, and for a lone insert a delete that wins
/// leaves a foreign key violation (a 500). `FOR KEY SHARE` is what the foreign key takes, so
/// no writer that did not conflict before conflicts now.
///
/// # Errors
/// `NotFound` when the team is gone.
pub(crate) async fn hold(tx: &mut sqlx::PgConnection, team: TeamId) -> AppResult<()> {
	sqlx::query_scalar::<_, i64>("SELECT id FROM teams WHERE id = $1 FOR KEY SHARE")
		.bind(team.0)
		.fetch_optional(tx)
		.await?
		.map(|_| ())
		.ok_or(ServerError::NotFound)
}

/// When the team was made, for its settings page.
///
/// # Errors
/// `NotFound` when the team is gone.
pub async fn created_at(db: &PgPool, team: TeamId) -> AppResult<OffsetDateTime> {
	sqlx::query_scalar("SELECT created_at FROM teams WHERE id = $1")
		.bind(team.0)
		.fetch_optional(db)
		.await?
		.ok_or(ServerError::NotFound)
}

/// Lists every team a user is a member of.
pub async fn list_for_user(
	db: impl sqlx::PgExecutor<'_>,
	user: UserId,
) -> Result<Vec<Team>, sqlx::Error> {
	sqlx::query_as!(
		Team,
		r#"
			SELECT teams.id AS "id: TeamId", teams.name, teams.slug, teams.logo,
				(SELECT hash FROM team_avatars WHERE team_id = teams.id) AS avatar
			FROM teams
			JOIN team_members ON teams.id = team_members.team_id
			WHERE team_members.user_id = $1
			ORDER BY teams.id
		"#,
		user as UserId
	)
	.fetch_all(db)
	.await
}

/// Creates a team and assigns `owner` the global `Owner` role, in one transaction. `admin` says
/// `owner` is the instance administrator: the team gets the `local` server (this host's
/// Podman) and no limits. Anyone else's team is lent a server or adds its own, and starts with
/// the instance's default limits.
///
/// # Errors
/// Fails if the transaction can't be committed, or if the `Owner` role is missing
/// (it's seeded by migration `0009_seed_rbac_defaults` and should always exist).
pub async fn create_with_owner(
	db: &PgPool,
	name: &str,
	slug: &str,
	logo: &str,
	owner: UserId,
	admin: bool,
) -> Result<Team, sqlx::Error> {
	let mut tx = db.begin().await?;

	let team = sqlx::query_as!(
		Team,
		r#"
			INSERT INTO teams (id, name, slug, logo)
			VALUES ($1, $2, $3, $4)
			RETURNING id AS "id: TeamId", name, slug, logo,
				(SELECT hash FROM team_avatars WHERE team_id = teams.id) AS avatar
		"#,
		TeamId::generate() as TeamId,
		name,
		slug,
		logo
	)
	.fetch_one(&mut *tx)
	.await?;

	let owner_role_id = sqlx::query_scalar!(
		r#"SELECT id AS "id: RoleId" FROM roles WHERE team_id IS NULL AND name = 'Owner'"#
	)
	.fetch_one(&mut *tx)
	.await?;

	sqlx::query!(
		"INSERT INTO team_members (id, team_id, user_id, role_id) VALUES ($1, $2, $3, $4)",
		TeamMemberId::generate() as TeamMemberId,
		team.id as TeamId,
		owner as UserId,
		owner_role_id as RoleId
	)
	.execute(&mut *tx)
	.await?;

	// Local servers hold no ssh credentials and are active immediately,
	// no connectivity probe needed.
	if admin {
		sqlx::query!(
			r#"
				INSERT INTO servers (id, team_id, name, hostname, podman_socket_path, is_local, status)
				VALUES ($1, $2, 'local', 'localhost', $3, TRUE, 'active')
			"#,
			ServerId::generate() as ServerId,
			team.id as TeamId,
			servers::local_podman_socket()
		)
		.execute(&mut *tx)
		.await?;
		// The proxy is the host's: a new row asks for the one the others chose.
		sqlx::query(
			"UPDATE servers SET ingress_proxy = (
				SELECT o.ingress_proxy FROM servers o
				WHERE o.is_local AND o.team_id <> $1 AND o.ingress_proxy IS NOT NULL LIMIT 1)
			WHERE team_id = $1 AND is_local",
		)
		.bind(team.id)
		.execute(&mut *tx)
		.await?;
	} else {
		crate::quotas::defaults::apply(&mut tx, team.id).await?;
	}

	tx.commit().await?;

	Ok(team)
}

#[cfg(test)]
mod gate_tests;

#[cfg(test)]
pub(crate) mod delete_tests;
