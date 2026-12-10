//! Team membership and roles. Which role a member holds decides what they may do.

pub mod invites;
pub mod roles;
mod routes;
pub mod service;

pub use routes::{permissions_router, router};

#[cfg(test)]
mod last_owner_tests;

use time::OffsetDateTime;

use crate::error::ServerError;
use crate::ids::{RoleId, TeamId, TeamMemberId, UserId};

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct TeamMember {
	pub user_id: UserId,
	pub role_id: RoleId,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Role {
	pub id: RoleId,
	/// `None` for a built-in role, shared across every team.
	pub team_id: Option<TeamId>,
	pub name: String,
}

/// A membership joined with the user and role it references.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct MemberDetail {
	pub user_id: UserId,
	pub email: String,
	pub display_name: String,
	pub role_id: RoleId,
	pub role_name: String,
	pub joined_at: OffsetDateTime,
	/// Hash of the member's picture, when they have one (see `avatars`).
	pub avatar: Option<String>,
}

pub async fn find(
	db: impl sqlx::PgExecutor<'_>,
	team: TeamId,
	user: UserId,
) -> Result<Option<TeamMember>, sqlx::Error> {
	sqlx::query_as!(
		TeamMember,
		r#"
			SELECT user_id AS "user_id: UserId", role_id AS "role_id: RoleId"
			FROM team_members
			WHERE team_id = $1 AND user_id = $2
		"#,
		team as TeamId,
		user as UserId
	)
	.fetch_optional(db)
	.await
}

pub async fn insert(
	db: impl sqlx::PgExecutor<'_>,
	team: TeamId,
	user: UserId,
	role: RoleId,
) -> Result<TeamMember, sqlx::Error> {
	sqlx::query_as!(
		TeamMember,
		r#"
			INSERT INTO team_members (id, team_id, user_id, role_id)
			VALUES ($1, $2, $3, $4)
			RETURNING user_id AS "user_id: UserId", role_id AS "role_id: RoleId"
		"#,
		TeamMemberId::generate() as TeamMemberId,
		team as TeamId,
		user as UserId,
		role as RoleId
	)
	.fetch_one(db)
	.await
}

/// What [`change_role`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum RoleChange {
	/// The role was set; `from` is the one it replaced and `dropped` how many open invites went
	/// with it.
	Changed { from: RoleId, dropped: u64 },
	/// The member is the team's only Owner and the new role is another one.
	LastOwner,
	/// The person is no longer in the team.
	Gone,
}

/// Takes the lock every writer of a team's Owners takes first, so counting the Owners and
/// changing one run one after the other. `FOR NO KEY UPDATE` leaves the foreign-key checks of
/// plain inserts (new members, invites) alone.
pub(crate) async fn lock_team(
	tx: &mut sqlx::PgConnection,
	team: TeamId,
) -> Result<(), sqlx::Error> {
	sqlx::query!(
		"SELECT id FROM teams WHERE id = $1 FOR NO KEY UPDATE",
		team as TeamId
	)
	.fetch_optional(tx)
	.await?;
	Ok(())
}

/// [`lock_team`] for every team `user` belongs to, in id order so two such callers cannot
/// deadlock. The caller holds the user's row, so no membership appears behind the lock.
pub(crate) async fn lock_teams_of(
	tx: &mut sqlx::PgConnection,
	user: UserId,
) -> Result<(), sqlx::Error> {
	sqlx::query!(
		"SELECT id FROM teams
		WHERE id IN (SELECT team_id FROM team_members WHERE user_id = $1)
		ORDER BY id FOR NO KEY UPDATE",
		user as UserId
	)
	.fetch_all(tx)
	.await?;
	Ok(())
}

/// Changes a member's role, then drops the team's open invites that no longer have a sender
/// allowed to make them (see [`invites::prune`]): a lowered role takes its invites with it.
///
/// The team's only Owner is not moved off Owner. The check and the write run under
/// [`lock_team`], so two Owners demoting each other, or a demotion beside an Owner's removal
/// ([`crate::admin::service::delete_user`]), cannot both pass it.
pub async fn change_role(
	db: &sqlx::PgPool,
	team: TeamId,
	user: UserId,
	role: RoleId,
) -> Result<RoleChange, sqlx::Error> {
	let mut tx = db.begin().await?;
	lock_team(&mut tx, team).await?;
	let Some(current) = find(&mut *tx, team, user).await? else {
		return Ok(RoleChange::Gone);
	};
	if role != current.role_id && last_owner(&mut *tx, team, current.role_id).await? {
		return Ok(RoleChange::LastOwner);
	}
	sqlx::query!(
		"UPDATE team_members SET role_id = $1 WHERE team_id = $2 AND user_id = $3",
		role as RoleId,
		team as TeamId,
		user as UserId
	)
	.execute(&mut *tx)
	.await?;
	tx.commit().await?;
	let dropped = invites::prune(db, team).await?;
	Ok(RoleChange::Changed {
		from: current.role_id,
		dropped,
	})
}

/// Whether every permission of `role` is one `user` holds in `team` through their own role.
/// podkit's roles have no ranking of their own, so this is the rule for handing roles out:
/// nobody gives (or changes) more than they hold.
pub async fn role_within(
	db: impl sqlx::PgExecutor<'_>,
	user: UserId,
	team: TeamId,
	role: RoleId,
) -> Result<bool, sqlx::Error> {
	let wider = sqlx::query_scalar!(
		r#"
			SELECT EXISTS (
				SELECT 1 FROM role_permissions rp
				WHERE rp.role_id = $1
				AND rp.permission_id NOT IN (
					SELECT own.permission_id FROM team_members tm
					JOIN role_permissions own ON own.role_id = tm.role_id
					WHERE tm.team_id = $2 AND tm.user_id = $3
				)
			) AS "exists!"
		"#,
		role as RoleId,
		team as TeamId,
		user as UserId
	)
	.fetch_one(db)
	.await?;
	Ok(!wider)
}

/// Refuses handing out `role` when it can do anything `user` cannot do in `team`.
///
/// # Errors
/// `Validation` with a sentence for the person.
pub async fn ensure_within(
	db: impl sqlx::PgExecutor<'_>,
	user: UserId,
	team: TeamId,
	role: RoleId,
) -> Result<(), ServerError> {
	if role_within(db, user, team, role).await? {
		Ok(())
	} else {
		Err(ServerError::Validation(
			"You can't give someone a role that can do more than yours.".to_owned(),
		))
	}
}

/// Whether `role` is Owner and the team has no other Owner: the one member who can't be
/// moved off it, or the team is left with nobody who can end it. Only reliable under
/// [`lock_team`].
async fn last_owner(
	db: impl sqlx::PgExecutor<'_>,
	team: TeamId,
	role: RoleId,
) -> Result<bool, sqlx::Error> {
	sqlx::query_scalar!(
		r#"
			SELECT (
				EXISTS (SELECT 1 FROM roles WHERE id = $2 AND team_id IS NULL AND name = 'Owner')
				AND (SELECT COUNT(*) FROM team_members WHERE team_id = $1 AND role_id = $2) <= 1
			) AS "last!"
		"#,
		team.0,
		role.0
	)
	.fetch_one(db)
	.await
}

pub async fn list_details(
	db: impl sqlx::PgExecutor<'_>,
	team: TeamId,
) -> Result<Vec<MemberDetail>, sqlx::Error> {
	sqlx::query_as!(
		MemberDetail,
		r#"
			SELECT m.user_id AS "user_id: UserId", u.email AS "email!",
				u.name AS "display_name!", m.role_id AS "role_id: RoleId",
				r.name AS "role_name!", m.joined_at,
				(SELECT hash FROM user_avatars WHERE user_id = u.id) AS avatar
			FROM team_members m
			JOIN users u ON u.id = m.user_id
			JOIN roles r ON r.id = m.role_id
			WHERE m.team_id = $1
			ORDER BY m.joined_at, m.id
		"#,
		team as TeamId
	)
	.fetch_all(db)
	.await
}

/// Lists every role usable by a team: built-in roles plus the team's own.
pub async fn list_roles(
	db: impl sqlx::PgExecutor<'_>,
	team: TeamId,
) -> Result<Vec<Role>, sqlx::Error> {
	sqlx::query_as!(
		Role,
		r#"
			SELECT id AS "id: RoleId", team_id AS "team_id?: TeamId", name
			FROM roles
			WHERE team_id IS NULL OR team_id = $1
			ORDER BY team_id IS NOT NULL, id
		"#,
		team as TeamId
	)
	.fetch_all(db)
	.await
}

/// Fails with `RoleNotAllowed` unless `role` exists and is built-in or owned by `team`.
pub async fn ensure_assignable(
	db: impl sqlx::PgExecutor<'_>,
	team: TeamId,
	role: RoleId,
) -> Result<(), ServerError> {
	let found = sqlx::query_scalar!(
		r#"
			SELECT EXISTS (
				SELECT 1 FROM roles WHERE id = $1 AND (team_id IS NULL OR team_id = $2)
			) AS "exists!"
		"#,
		role as RoleId,
		team as TeamId
	)
	.fetch_one(db)
	.await?;

	if found {
		Ok(())
	} else {
		Err(ServerError::RoleNotAllowed)
	}
}
