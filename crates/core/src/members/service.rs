//! Membership use cases shared by the JSON API and the web UI: authorize, then
//! scope, then validate, then touch the database.

use std::collections::HashMap;

use sqlx::PgPool;
use time::OffsetDateTime;

use super::TeamMember;
pub use super::{MemberDetail, Role};
use crate::audit::{self, Diff, Target};
use crate::auth::permission::{Action, Resource, authorize};
use crate::auth::{normalize_email_lenient, users};
use crate::error::{AppResult, ServerError};
use crate::ids::{RoleId, TeamId, UserId};

/// What to answer a caller who no longer holds the permission they were checked for, a moment
/// after they did: a stranger to the team (removed meanwhile, or the team is gone) learns nothing
/// about it, a member is told they lack it.
async fn not_allowed(db: &PgPool, user: UserId, team: TeamId) -> ServerError {
	match crate::auth::team_gate::is_member(db, user, team).await {
		Ok(true) => ServerError::Forbidden,
		Ok(false) => ServerError::NotFound,
		Err(e) => e.into(),
	}
}

/// The team's members with their roles; needs `read membership`.
pub async fn list(db: &PgPool, user: UserId, team: TeamId) -> AppResult<Vec<MemberDetail>> {
	authorize(db, user, team, Action::Read, Resource::Membership).await?;
	Ok(super::list_details(db, team).await?)
}

/// How a member signs in and when they last did, for those who manage memberships.
#[derive(Debug, Clone, Copy, sqlx::FromRow)]
pub struct SignIn {
	pub user_id: UserId,
	pub suspended: bool,
	/// A confirmed authenticator app.
	pub totp: bool,
	pub passkey: bool,
	pub last_sign_in_at: Option<OffsetDateTime>,
}

/// Each member's [`SignIn`]; needs `update membership`.
pub async fn sign_ins(db: &PgPool, user: UserId, team: TeamId) -> AppResult<Vec<SignIn>> {
	authorize(db, user, team, Action::Update, Resource::Membership).await?;
	Ok(sqlx::query_as(
		"SELECT u.id AS user_id, u.suspended_at IS NOT NULL AS suspended,
			EXISTS (SELECT 1 FROM totp_credentials t WHERE t.user_id = u.id AND t.confirmed_at IS NOT NULL) AS totp,
			EXISTS (SELECT 1 FROM passkeys p WHERE p.user_id = u.id) AS passkey,
			u.last_sign_in_at
		FROM team_members m JOIN users u ON u.id = m.user_id WHERE m.team_id = $1",
	)
	.bind(team.0)
	.fetch_all(db)
	.await?)
}

/// The roles a team can assign: built-in ones plus its own; needs `read role`.
pub async fn roles(db: &PgPool, user: UserId, team: TeamId) -> AppResult<Vec<Role>> {
	authorize(db, user, team, Action::Read, Resource::Role).await?;
	Ok(super::list_roles(db, team).await?)
}

/// The one answer to an address that cannot be added directly, whether nobody has it or somebody
/// does: it says nothing about which accounts exist.
const NOT_ADDABLE: &str = "That person can't be added directly. Invite them by email instead: they join when they accept the link.";

/// Whether `user` may put `account` into a team without the account's holder saying yes: the
/// instance administrator, who lists every account anyway, and someone who already shares a
/// team with it. Anyone else invites, and the link is the holder's consent: an address that
/// anybody can register without proving it is theirs is never added on its typist's word.
async fn directly_addable(db: &PgPool, user: UserId, account: UserId) -> AppResult<bool> {
	if crate::quotas::service::is_instance_admin(db, user).await? {
		return Ok(true);
	}
	Ok(sqlx::query_scalar(
		"SELECT EXISTS (SELECT 1 FROM team_members a JOIN team_members b ON b.team_id = a.team_id
			WHERE a.user_id = $1 AND b.user_id = $2)",
	)
	.bind(user.0)
	.bind(account.0)
	.fetch_one(db)
	.await?)
}

/// Adds an existing user to the team by email; needs `create membership`, and the role may
/// not reach further than the caller's own. Only for the instance administrator and for an
/// account that shares a team with the caller; any other address, registered or not, answers
/// [`NOT_ADDABLE`] and is invited instead.
pub async fn add(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	email: &str,
	role: RoleId,
) -> AppResult<TeamMember> {
	authorize(db, user, team, Action::Create, Resource::Membership).await?;

	// The role is judged before the address, so what is refused about the role says nothing about
	// who has an account.
	super::ensure_assignable(db, team, role).await?;
	super::ensure_within(db, user, team, role).await?;
	let invitee = match users::find_by_email(db, &normalize_email_lenient(email)).await? {
		Some(found) if directly_addable(db, user, found.id).await? => found,
		_ => return Err(ServerError::Validation(NOT_ADDABLE.to_owned())),
	};

	if super::find(db, team, invitee.id).await?.is_some() {
		return Err(ServerError::AlreadyMember);
	}

	let mut tx = db.begin().await?;
	crate::teams::hold(&mut tx, team).await?;
	// Under the team's lock, the caller is asked again: someone removed or lowered while this
	// waited does not add anybody.
	super::lock_users(&mut tx, &[user, invitee.id]).await?;
	super::lock_team(&mut tx, team).await?;
	if !super::holds(&mut *tx, team, user, "create", "membership").await? {
		tx.rollback().await?;
		return Err(not_allowed(db, user, team).await);
	}
	if !super::role_within(&mut *tx, user, team, role).await? {
		return Err(ServerError::Validation(
			"You can't give someone a role that can do more than yours.".to_owned(),
		));
	}
	let added = super::insert(&mut *tx, team, invitee.id, role).await?;
	tx.commit().await?;
	audit::log(
		db,
		user,
		team,
		"member.add",
		Target::new("member", invitee.id),
		Diff::new().set("role_id", role.0),
	)
	.await;
	Ok(added)
}

/// Changes a member's role; needs `update membership`. The role must be
/// built-in or the team's own, and neither the member's current role nor the new one may
/// reach further than the caller's own. Open invites the member sent that their new role no
/// longer covers are dropped.
pub async fn update_role(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	member: UserId,
	role: RoleId,
) -> AppResult<()> {
	authorize(db, user, team, Action::Update, Resource::Membership).await?;

	let member = super::find(db, team, member)
		.await?
		.ok_or_else(|| ServerError::Validation("member not found".to_string()))?;

	super::ensure_assignable(db, team, role).await?;
	if !super::role_within(db, user, team, member.role_id).await? {
		return Err(ServerError::Validation(
			"You can't change the role of someone who can do more than you.".to_owned(),
		));
	}
	super::ensure_within(db, user, team, role).await?;
	let (from, dropped) = match super::change_role(db, team, Some(user), member.user_id, role)
		.await?
	{
		super::RoleChange::Changed { from, dropped } => (from, dropped),
		super::RoleChange::LastOwner => {
			return Err(ServerError::Validation(
				"The team's only Owner can't be given another role. Make someone else Owner first."
					.to_owned(),
			));
		}
		super::RoleChange::Gone => {
			return Err(ServerError::Validation("member not found".to_string()));
		}
		super::RoleChange::NotAllowed => return Err(not_allowed(db, user, team).await),
		super::RoleChange::Beyond => {
			return Err(ServerError::Validation(
				"You can't change the role of someone who can do more than you, or give a role that can do more than yours."
					.to_owned(),
			));
		}
	};
	let mut diff = Diff::new().change("role_id", from.0, role.0);
	if dropped > 0 {
		diff = diff.set("invites_dropped", dropped);
	}
	audit::log(
		db,
		user,
		team,
		"member.update",
		Target::new("member", member.user_id),
		diff,
	)
	.await;
	Ok(())
}

/// Removes a member from the team; needs `delete membership`, and the member's role may not
/// reach further than the caller's own. Their API tokens in the team, the open invites to their
/// address and their way back in through the team's identity provider go with them; their
/// account, sessions and other teams stay. Not for oneself. The team's only Owner is not
/// removed ([`super::remove`] shares the check and the lock with [`super::change_role`]).
///
/// # Errors
/// `Validation` for oneself or a member who can do more than the caller, `NotFound` for
/// someone who is not a member, `Conflict` for the team's only Owner.
pub async fn remove(db: &PgPool, user: UserId, team: TeamId, member: UserId) -> AppResult<()> {
	authorize(db, user, team, Action::Delete, Resource::Membership).await?;
	if member == user {
		return Err(ServerError::Validation(
			"You can't remove yourself. Ask another Owner to do it.".to_owned(),
		));
	}
	let (role, tokens, invites_dropped) = match super::remove(db, team, user, member).await? {
		super::Removal::Removed {
			role,
			tokens,
			invites_dropped,
		} => (role, tokens, invites_dropped),
		super::Removal::LastOwner => {
			return Err(ServerError::Conflict(
				"This member is the only Owner of the team. Make someone else an Owner first."
					.to_owned(),
			));
		}
		super::Removal::Gone => return Err(ServerError::NotFound),
		super::Removal::NotAllowed => return Err(not_allowed(db, user, team).await),
		super::Removal::Beyond => {
			return Err(ServerError::Validation(
				"You can't remove someone who can do more than you.".to_owned(),
			));
		}
	};
	for token in &tokens {
		audit::log(
			db,
			user,
			team,
			"api_token.revoke",
			Target::new("api_token", *token),
			Diff::new()
				.set("user_id", member.0)
				.set("reason", "member.remove"),
		)
		.await;
	}
	audit::log(
		db,
		user,
		team,
		"member.remove",
		Target::new("member", member),
		Diff::new()
			.set("role_id", role.0)
			.set("tokens_revoked", tokens.len())
			.set("invites_dropped", invites_dropped),
	)
	.await;
	Ok(())
}

/// Which members are locked out of signing in after too many wrong attempts, and for how many
/// more seconds; needs `read membership`. Members who are free are left out.
pub async fn locked(db: &PgPool, user: UserId, team: TeamId) -> AppResult<HashMap<UserId, u64>> {
	authorize(db, user, team, Action::Read, Resource::Membership).await?;
	let ids: Vec<UserId> = super::list_details(db, team)
		.await?
		.into_iter()
		.map(|m| m.user_id)
		.collect();
	Ok(crate::throttle::locked_users(db, &ids).await?)
}

/// Lets a locked member try again now; needs `update membership`. Only the account's own
/// counters are cleared: an address that sprayed too many guesses still waits.
pub async fn unlock(db: &PgPool, user: UserId, team: TeamId, member: UserId) -> AppResult<()> {
	authorize(db, user, team, Action::Update, Resource::Membership).await?;
	let member = super::find(db, team, member)
		.await?
		.ok_or_else(|| ServerError::Validation("member not found".to_string()))?;
	crate::throttle::clear_account(db, member.user_id).await;
	audit::log(
		db,
		user,
		team,
		"member.unlock",
		Target::new("member", member.user_id),
		Diff::new(),
	)
	.await;
	Ok(())
}
