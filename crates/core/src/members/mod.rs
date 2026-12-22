//! Team membership and roles. Which role a member holds decides what they may do.

pub mod invites;
pub mod roles;
mod routes;
pub mod service;

pub use routes::{permissions_router, router};

#[cfg(test)]
mod last_owner_tests;
#[cfg(test)]
mod remove_tests;

use time::OffsetDateTime;

use crate::error::ServerError;
use crate::ids::{ApiTokenId, RoleId, TeamId, TeamMemberId, UserId};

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
			WITH ended AS (
				DELETE FROM removed_team_members
				WHERE team_id = $2 AND email = lower((SELECT email FROM users WHERE id = $3))
			)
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

/// Whether an Owner removed `user`'s address from `team` and nobody has added them back since:
/// the team's identity provider does not add them again (see [`remove`]). Compared without
/// case, and not tied to the account, so another spelling or a new account for the same address
/// is the same person.
pub async fn was_removed(
	db: impl sqlx::PgExecutor<'_>,
	team: TeamId,
	user: UserId,
) -> Result<bool, sqlx::Error> {
	sqlx::query_scalar!(
		r#"SELECT EXISTS (
			SELECT 1 FROM removed_team_members r
			WHERE r.team_id = $1 AND r.email = lower((SELECT email FROM users WHERE id = $2))
		) AS "exists!""#,
		team as TeamId,
		user as UserId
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
	/// The caller no longer holds `update membership` in the team.
	NotAllowed,
	/// The member's current role, or the new one, can do more than the caller's.
	Beyond,
}

/// Whether `user` holds `action resource` in `team` through their role. Read under
/// [`lock_team`] it is what the writers of a team's members re-ask, so a caller who was removed
/// or lowered a moment ago does not finish what they started.
async fn holds(
	db: impl sqlx::PgExecutor<'_>,
	team: TeamId,
	user: UserId,
	action: &str,
	resource: &str,
) -> Result<bool, sqlx::Error> {
	sqlx::query_scalar!(
		r#"
			SELECT EXISTS (
				SELECT 1 FROM team_members tm
				JOIN role_permissions rp ON rp.role_id = tm.role_id
				JOIN permissions p ON p.id = rp.permission_id
				WHERE tm.team_id = $1 AND tm.user_id = $2
				AND p.action = $3 AND p.resource = $4
			) AS "exists!"
		"#,
		team as TeamId,
		user as UserId,
		action,
		resource
	)
	.fetch_one(db)
	.await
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

/// Holds the rows of `users` against deletion for the transaction, in id order, before any team
/// lock is taken: [`crate::admin::service::delete_user`] holds a user and then wants their teams,
/// so a writer that holds a team and then reaches for a user (a foreign key check) would meet it
/// in a cycle.
pub(crate) async fn lock_users(
	tx: &mut sqlx::PgConnection,
	users: &[UserId],
) -> Result<(), sqlx::Error> {
	let ids: Vec<i64> = users.iter().map(|u| u.0).collect();
	sqlx::query!(
		"SELECT id FROM users WHERE id = ANY($1) ORDER BY id FOR KEY SHARE",
		&ids
	)
	.fetch_all(tx)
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
///
/// `by` is the person asking, `None` for the identity provider. Under the lock they must still
/// hold `update membership`, and neither the member's role nor the new one may do more than
/// theirs: someone removed or lowered while their request waited does not grant anything.
pub async fn change_role(
	db: &sqlx::PgPool,
	team: TeamId,
	by: Option<UserId>,
	user: UserId,
	role: RoleId,
) -> Result<RoleChange, sqlx::Error> {
	let mut tx = db.begin().await?;
	lock_team(&mut tx, team).await?;
	if let Some(by) = by
		&& !holds(&mut *tx, team, by, "update", "membership").await?
	{
		return Ok(RoleChange::NotAllowed);
	}
	let Some(current) = find(&mut *tx, team, user).await? else {
		return Ok(RoleChange::Gone);
	};
	if let Some(by) = by
		&& !(role_within(&mut *tx, by, team, current.role_id).await?
			&& role_within(&mut *tx, by, team, role).await?)
	{
		return Ok(RoleChange::Beyond);
	}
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

/// What [`remove`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum Removal {
	/// The member is out. The tokens and open invites that gave them access went with them.
	Removed {
		role: RoleId,
		/// The team's API tokens of theirs, all deleted.
		tokens: Vec<ApiTokenId>,
		/// Open invites to their address, deleted.
		invites_dropped: u64,
	},
	/// The member is the team's only Owner.
	LastOwner,
	/// The person is no longer in the team.
	Gone,
	/// The caller no longer holds `delete membership` in the team.
	NotAllowed,
	/// The member's role can do more than the caller's.
	Beyond,
}

/// Takes `user` out of `team` and closes every way back in that the team itself controls: their
/// API tokens in the team, the open invites to their address, and the team's identity provider
/// adding them again at a sign-in ([`was_removed`]). Their account, their sessions and their
/// other teams are untouched.
///
/// Runs under [`lock_team`], like [`change_role`], and counts the Owners the same way
/// ([`last_owner`]): the team's only Owner is not removed, and two Owners removing each other
/// cannot both pass. What `by` may do is read again under the lock, so a caller removed or
/// lowered a moment ago does not finish a removal they started before.
pub async fn remove(
	db: &sqlx::PgPool,
	team: TeamId,
	by: UserId,
	user: UserId,
) -> Result<Removal, sqlx::Error> {
	let mut tx = db.begin().await?;
	lock_users(&mut tx, &[by, user]).await?;
	lock_team(&mut tx, team).await?;
	let allowed = holds(&mut *tx, team, by, "delete", "membership").await?;
	if !allowed {
		return Ok(Removal::NotAllowed);
	}
	let Some(current) = find(&mut *tx, team, user).await? else {
		return Ok(Removal::Gone);
	};
	if !role_within(&mut *tx, by, team, current.role_id).await? {
		return Ok(Removal::Beyond);
	}
	if last_owner(&mut *tx, team, current.role_id).await? {
		return Ok(Removal::LastOwner);
	}
	sqlx::query!(
		"DELETE FROM team_members WHERE team_id = $1 AND user_id = $2",
		team as TeamId,
		user as UserId
	)
	.execute(&mut *tx)
	.await?;
	let tokens = sqlx::query_scalar!(
		r#"DELETE FROM api_tokens WHERE team_id = $1 AND user_id = $2 RETURNING id AS "id: ApiTokenId""#,
		team as TeamId,
		user as UserId
	)
	.fetch_all(&mut *tx)
	.await?;
	let invites_dropped = sqlx::query!(
		"DELETE FROM team_invites
		WHERE team_id = $1 AND lower(email) = lower((SELECT email FROM users WHERE id = $2))",
		team as TeamId,
		user as UserId
	)
	.execute(&mut *tx)
	.await?
	.rows_affected();
	sqlx::query!(
		"DELETE FROM notification_user_state WHERE team_id = $1 AND user_id = $2",
		team as TeamId,
		user as UserId
	)
	.execute(&mut *tx)
	.await?;
	sqlx::query!(
		"INSERT INTO removed_team_members (team_id, email, removed_by)
		SELECT $1, lower(email), $3 FROM users WHERE id = $2
		ON CONFLICT (team_id, email) DO UPDATE SET removed_at = NOW(), removed_by = $3",
		team as TeamId,
		user as UserId,
		by as UserId
	)
	.execute(&mut *tx)
	.await?;
	tx.commit().await?;
	// What they sent stays only while its sender may still send it. The member is out either way,
	// so a failure here is logged and the caller still audits and answers.
	if let Err(e) = invites::prune(db, team).await {
		tracing::warn!(%team, "failed to prune invites after removing a member: {e}");
	}
	Ok(Removal::Removed {
		role: current.role_id,
		tokens,
		invites_dropped,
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
