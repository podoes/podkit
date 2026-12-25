//! The console's use cases. See the module docs of [`super`].

use sqlx::{PgConnection, PgPool};
use time::OffsetDateTime;

use super::stop::{self, Stopped};
use crate::audit::{self, Diff, Target};
use crate::error::{AppResult, ServerError};
use crate::ids::{ServerId, TeamId, UserId};
use crate::members;
use crate::quotas::QuotaKind;
use crate::quotas::service::{self as quotas, is_instance_admin};
use crate::state::AppState;

/// Rows a list returns when the caller does not say.
pub const DEFAULT_LIMIT: i64 = 50;
/// The most rows a list returns, whatever the caller asks.
pub const MAX_LIMIT: i64 = 200;
/// The longest search text; the rest is dropped.
const MAX_SEARCH: usize = 100;

/// Which rows of a list: a search over names and addresses, and a page.
#[derive(Debug, Clone, Default)]
pub struct Query {
	pub search: Option<String>,
	pub limit: Option<i64>,
	pub offset: Option<i64>,
}

impl Query {
	/// The page size: [`DEFAULT_LIMIT`] when none is given, at least 1 and at most [`MAX_LIMIT`].
	#[must_use]
	pub fn limit(&self) -> i64 {
		self.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT)
	}

	/// Rows to skip, never negative.
	#[must_use]
	pub fn offset(&self) -> i64 {
		self.offset.unwrap_or(0).max(0)
	}

	/// The `ILIKE` pattern of the search: a match anywhere, with `%`, `_` and `\` in the text
	/// taken literally. `None` for no (or a blank) search.
	fn pattern(&self) -> Option<String> {
		let text: String = self
			.search
			.as_deref()?
			.trim()
			.chars()
			.take(MAX_SEARCH)
			.collect();
		if text.is_empty() {
			return None;
		}
		let escaped = text
			.replace('\\', "\\\\")
			.replace('%', "\\%")
			.replace('_', "\\_");
		Some(format!("%{escaped}%"))
	}
}

/// One page of a list, and how many rows match in all.
#[derive(Debug, Clone)]
pub struct Listing<T> {
	pub items: Vec<T>,
	pub total: i64,
}

/// A person, for the list: never a hash, a secret or a token.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct UserRow {
	pub id: UserId,
	pub name: String,
	pub email: String,
	pub created_at: OffsetDateTime,
	pub last_sign_in_at: Option<OffsetDateTime>,
	pub suspended_at: Option<OffsetDateTime>,
	pub instance_admin: bool,
	/// A confirmed authenticator app or a passkey.
	pub two_factor: bool,
	pub teams: i64,
}

/// A team a person belongs to.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Membership {
	pub team_id: TeamId,
	pub team_name: String,
	pub team_slug: String,
	pub role: String,
	/// Holds the built-in Owner role.
	pub owner: bool,
}

#[derive(Debug, Clone)]
pub struct UserDetail {
	pub user: UserRow,
	pub memberships: Vec<Membership>,
}

/// What a team uses of one kind, against its limit.
#[derive(Debug, Clone, Copy)]
pub struct Usage {
	pub kind: QuotaKind,
	pub used: i64,
	pub limit: Option<i64>,
}

/// A team, for the list.
#[derive(Debug, Clone)]
pub struct TeamRow {
	pub id: TeamId,
	pub name: String,
	pub slug: String,
	pub created_at: OffsetDateTime,
	pub suspended_at: Option<OffsetDateTime>,
	/// Names of the people who hold the Owner role.
	pub owners: Vec<String>,
	pub members: i64,
	pub servers: i64,
	/// Applications, databases, and CPU and memory reserved; every kind on the detail.
	pub usage: Vec<Usage>,
}

#[derive(Debug, sqlx::FromRow)]
struct TeamRaw {
	id: TeamId,
	name: String,
	slug: String,
	created_at: OffsetDateTime,
	suspended_at: Option<OffsetDateTime>,
	owners: Option<Vec<String>>,
	members: i64,
	servers: i64,
}

/// A member of a team, for its detail.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Member {
	pub user_id: UserId,
	pub name: String,
	pub email: String,
	pub role: String,
	pub owner: bool,
}

/// What a team still has, which stops it being deleted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, sqlx::FromRow)]
pub struct Resources {
	pub applications: i64,
	pub databases: i64,
	pub models: i64,
	pub stacks: i64,
	/// Volumes made on their own; the others go with their applications.
	pub volumes: i64,
	pub external_resources: i64,
	pub buckets: i64,
	/// Servers the team added; the `local` server (this host) is not counted.
	pub servers: i64,
	/// Model downloads of the team: their volumes stay on the host when the rows go.
	pub model_files: i64,
	/// Cloudflare tunnels of the team's servers: they stay alive at Cloudflare when the rows go.
	pub tunnels: i64,
	/// DNS providers, counted only while the team holds the host's last `local` server: nothing
	/// else would ever drop their secret files from the host.
	pub dns_providers: i64,
	/// Volume sources registered on the team's servers, its `local` one included: the folders
	/// other teams mount must not vanish with this one's server rows.
	pub volume_sources: i64,
	/// podkit's own backups run on a server of the team or write to one of its targets.
	pub control_plane_backup: bool,
}

impl Resources {
	#[must_use]
	pub const fn is_empty(&self) -> bool {
		self.applications
			+ self.databases
			+ self.models
			+ self.stacks
			+ self.volumes
			+ self.external_resources
			+ self.buckets
			+ self.servers
			+ self.model_files
			+ self.tunnels
			+ self.dns_providers
			+ self.volume_sources
			== 0
			&& !self.control_plane_backup
	}

	/// "2 applications, 1 database", for a refusal.
	#[must_use]
	pub fn describe(&self) -> String {
		let parts = [
			(self.applications, "application"),
			(self.databases, "database"),
			(self.models, "model"),
			(self.stacks, "stack"),
			(self.volumes, "volume"),
			(self.external_resources, "external resource"),
			(self.buckets, "storage bucket"),
			(self.servers, "server"),
			(self.model_files, "model file"),
			(self.tunnels, "tunnel"),
			(self.dns_providers, "DNS provider"),
			(self.volume_sources, "volume source"),
		];
		parts
			.iter()
			.filter(|(n, _)| *n > 0)
			.map(|(n, noun)| format!("{n} {noun}{}", if *n == 1 { "" } else { "s" }))
			.collect::<Vec<_>>()
			.join(", ")
	}

	/// Why the team of this `name` cannot be deleted yet, or `None` when nothing is left.
	#[must_use]
	pub fn refusal(&self, name: &str) -> Option<String> {
		if self.is_empty() {
			return None;
		}
		let mut parts = Vec::new();
		let counts = self.describe();
		if !counts.is_empty() {
			parts.push(format!(
				"{name} still has {counts}. Delete them first, or suspend the team instead."
			));
		}
		if self.control_plane_backup {
			parts.push(format!(
				"podkit's own backups use a server or backup target of {name}: choose others under Settings → Registration → Backup of podkit itself first."
			));
		}
		Some(parts.join(" "))
	}
}

/// Another team that still has things on a server of the team being deleted.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct Borrower {
	pub name: String,
	pub count: i64,
}

/// Why a team cannot be deleted yet, one sentence per cause: what it still has
/// ([`Resources::refusal`]), and the teams that still use a server it lends. Empty when it can
/// go. The 409 of a delete is these joined by a space, and the console shows the same.
fn refusals(name: &str, resources: &Resources, borrowers: &[Borrower]) -> Vec<String> {
	let mut out: Vec<String> = resources.refusal(name).into_iter().collect();
	if !borrowers.is_empty() {
		let list = borrowers
			.iter()
			.map(|b| {
				format!(
					"{} ({} thing{})",
					b.name,
					b.count,
					if b.count == 1 { "" } else { "s" }
				)
			})
			.collect::<Vec<_>>()
			.join(", ");
		out.push(format!(
			"{name} lends a server that other teams still use: {list}. They must move or delete them first."
		));
	}
	out
}

#[derive(Debug, Clone)]
pub struct TeamDetail {
	pub team: TeamRow,
	pub members: Vec<Member>,
	pub resources: Resources,
	/// Teams that use a server of this one.
	pub borrowers: Vec<Borrower>,
	/// Empty when the team can be deleted.
	pub blockers: Vec<String>,
}

/// What suspending a team did.
#[derive(Debug, Clone)]
pub struct Suspended {
	pub team: TeamRow,
	/// Set when the administrator chose `stop everything`.
	pub stopped: Option<Stopped>,
}

/// 404 for anyone but the instance administrator, so the console does not exist for them.
async fn require(db: &PgPool, admin: UserId) -> AppResult<()> {
	if is_instance_admin(db, admin).await? {
		Ok(())
	} else {
		Err(ServerError::NotFound)
	}
}

/// The team an instance-wide event is written under: the caller's first team where they can
/// read the audit log. The log is per team, so an event with no team of its own goes where the
/// caller can read it; an Owner of any team can.
async fn home_team(db: &PgPool, user: UserId) -> Option<TeamId> {
	sqlx::query_scalar(
		"SELECT m.team_id FROM team_members m
		WHERE m.user_id = $1 AND EXISTS (
			SELECT 1 FROM role_permissions rp JOIN permissions p ON p.id = rp.permission_id
			WHERE rp.role_id = m.role_id AND p.action = 'read' AND p.resource = 'audit')
		ORDER BY m.team_id LIMIT 1",
	)
	.bind(user.0)
	.fetch_optional(db)
	.await
	.ok()
	.flatten()
	.map(TeamId)
}

/// Writes the event to [`home_team`]. With none, the process log is its only record.
pub(crate) async fn record(db: &PgPool, actor: UserId, action: &str, target: Target, diff: Diff) {
	if let Some(team) = home_team(db, actor).await {
		audit::log(db, actor, team, action, target, diff).await;
	} else {
		log_unrecorded(action, actor, &target);
	}
}

/// The process log's line for an event no team can read. Ids only: the target's name and the
/// diff can hold an email (`admin.user_deleted`).
pub(super) fn log_unrecorded(action: &str, actor: UserId, target: &Target) {
	tracing::info!(
		action,
		actor = actor.0,
		target_kind = target.kind,
		target_id = target.id,
		"no team of the actor can read the audit log, so the event is only logged"
	);
}

// --- users -----------------------------------------------------------------------------------

const USER_COLUMNS: &str = "u.id, u.name, u.email, u.created_at, u.last_sign_in_at, u.suspended_at,
	u.instance_admin,
	(EXISTS (SELECT 1 FROM totp_credentials t WHERE t.user_id = u.id AND t.confirmed_at IS NOT NULL)
		OR EXISTS (SELECT 1 FROM passkeys p WHERE p.user_id = u.id)) AS two_factor,
	(SELECT COUNT(*) FROM team_members m WHERE m.user_id = u.id) AS teams";

/// The size of the instance.
#[derive(Debug, Clone, Copy, sqlx::FromRow)]
pub struct Totals {
	pub teams: i64,
	pub users: i64,
	pub without_two_factor: i64,
}

/// How many teams and people there are, and how many people have no second factor.
///
/// # Errors
/// `NotFound` for anyone but the administrator.
pub async fn totals(db: &PgPool, admin: UserId) -> AppResult<Totals> {
	require(db, admin).await?;
	Ok(sqlx::query_as(
		"SELECT (SELECT COUNT(*) FROM teams) AS teams, COUNT(*) AS users,
			COUNT(*) FILTER (WHERE NOT EXISTS (SELECT 1 FROM totp_credentials t WHERE t.user_id = u.id AND t.confirmed_at IS NOT NULL)
				AND NOT EXISTS (SELECT 1 FROM passkeys p WHERE p.user_id = u.id)) AS without_two_factor
		FROM users u",
	)
	.fetch_one(db)
	.await?)
}

/// The people of this instance, oldest first.
///
/// # Errors
/// `NotFound` for anyone but the administrator.
pub async fn users(db: &PgPool, admin: UserId, query: &Query) -> AppResult<Listing<UserRow>> {
	require(db, admin).await?;
	let pattern = query.pattern();
	let total: i64 = sqlx::query_scalar(
		r"SELECT COUNT(*) FROM users u
		WHERE ($1::text IS NULL OR u.name ILIKE $1 OR u.email ILIKE $1)",
	)
	.bind(&pattern)
	.fetch_one(db)
	.await?;
	let items = sqlx::query_as(sqlx::AssertSqlSafe(format!(
		"SELECT {USER_COLUMNS} FROM users u
		WHERE ($1::text IS NULL OR u.name ILIKE $1 OR u.email ILIKE $1)
		ORDER BY u.created_at, u.id LIMIT $2 OFFSET $3"
	)))
	.bind(&pattern)
	.bind(query.limit())
	.bind(query.offset())
	.fetch_all(db)
	.await?;
	Ok(Listing { items, total })
}

async fn user_row(db: impl sqlx::PgExecutor<'_>, id: UserId) -> AppResult<UserRow> {
	sqlx::query_as(sqlx::AssertSqlSafe(format!(
		"SELECT {USER_COLUMNS} FROM users u WHERE u.id = $1"
	)))
	.bind(id.0)
	.fetch_optional(db)
	.await?
	.ok_or(ServerError::NotFound)
}

/// One person and the teams they are in.
///
/// # Errors
/// `NotFound` for anyone but the administrator, and for an unknown person.
pub async fn user(db: &PgPool, admin: UserId, id: UserId) -> AppResult<UserDetail> {
	require(db, admin).await?;
	let user = user_row(db, id).await?;
	let memberships = sqlx::query_as(
		r"SELECT t.id AS team_id, t.name AS team_name, t.slug AS team_slug, r.name AS role,
			(r.team_id IS NULL AND r.name = 'Owner') AS owner
		FROM team_members m JOIN teams t ON t.id = m.team_id JOIN roles r ON r.id = m.role_id
		WHERE m.user_id = $1 ORDER BY t.id",
	)
	.bind(id.0)
	.fetch_all(db)
	.await?;
	Ok(UserDetail { user, memberships })
}

/// Suspends a person: they cannot sign in, and their sessions and API tokens end at once.
/// Their teams keep running. The administrator cannot be suspended.
///
/// # Errors
/// `NotFound` for anyone but the administrator and for an unknown person, `Validation` for
/// the administrator.
pub async fn suspend_user(db: &PgPool, admin: UserId, id: UserId) -> AppResult<UserRow> {
	require(db, admin).await?;
	let mut tx = db.begin().await?;
	let (is_admin, suspended): (bool, Option<OffsetDateTime>) =
		sqlx::query_as("SELECT instance_admin, suspended_at FROM users WHERE id = $1 FOR UPDATE")
			.bind(id.0)
			.fetch_optional(&mut *tx)
			.await?
			.ok_or(ServerError::NotFound)?;
	if is_admin {
		return Err(ServerError::Validation(
			"The administrator cannot be suspended: transfer the role to someone else first."
				.to_owned(),
		));
	}
	if suspended.is_none() {
		sqlx::query("UPDATE users SET suspended_at = NOW() WHERE id = $1")
			.bind(id.0)
			.execute(&mut *tx)
			.await?;
	}
	// Whatever else is open: a session, a token, a half-done sign-in.
	sqlx::query("DELETE FROM sessions WHERE user_id = $1")
		.bind(id.0)
		.execute(&mut *tx)
		.await?;
	sqlx::query("DELETE FROM api_tokens WHERE user_id = $1")
		.bind(id.0)
		.execute(&mut *tx)
		.await?;
	sqlx::query("DELETE FROM auth_flows WHERE user_id = $1")
		.bind(id.0)
		.execute(&mut *tx)
		.await?;
	let row = user_row(&mut *tx, id).await?;
	tx.commit().await?;
	if suspended.is_none() {
		record(
			db,
			admin,
			"admin.user_suspended",
			Target::new("user", id).named(&row.name),
			Diff::new().set("email", row.email.clone()),
		)
		.await;
	}
	Ok(row)
}

/// Lets a suspended person sign in again. Their old sessions and tokens stay gone.
///
/// # Errors
/// `NotFound` for anyone but the administrator and for an unknown person.
pub async fn unsuspend_user(db: &PgPool, admin: UserId, id: UserId) -> AppResult<UserRow> {
	require(db, admin).await?;
	let was = sqlx::query(
		"UPDATE users SET suspended_at = NULL WHERE id = $1 AND suspended_at IS NOT NULL",
	)
	.bind(id.0)
	.execute(db)
	.await?
	.rows_affected();
	let row = user_row(db, id).await?;
	if was > 0 {
		record(
			db,
			admin,
			"admin.user_unsuspended",
			Target::new("user", id).named(&row.name),
			Diff::new().set("email", row.email.clone()),
		)
		.await;
	}
	Ok(row)
}

/// The id of the global Owner role.
async fn owner_role(tx: &mut PgConnection) -> AppResult<i64> {
	Ok(
		sqlx::query_scalar("SELECT id FROM roles WHERE team_id IS NULL AND name = 'Owner'")
			.fetch_one(tx)
			.await?,
	)
}

/// Takes every second factor off an account whose person lost them, or had one added by
/// somebody else: authenticator app, passkeys, recovery codes and any half-done sign-in or
/// enrolment. Their sessions end. API tokens stay, as after a password reset. Refused for the
/// administrator, like suspending them.
///
/// # Errors
/// `NotFound` for anyone but the administrator and for an unknown person, `Validation` for
/// the administrator.
pub async fn reset_second_factors(db: &PgPool, admin: UserId, id: UserId) -> AppResult<UserRow> {
	require(db, admin).await?;
	let mut tx = db.begin().await?;
	let is_admin: bool =
		sqlx::query_scalar("SELECT instance_admin FROM users WHERE id = $1 FOR UPDATE")
			.bind(id.0)
			.fetch_optional(&mut *tx)
			.await?
			.ok_or(ServerError::NotFound)?;
	if is_admin {
		return Err(ServerError::Validation(
			"The administrator's second factors cannot be reset here: they are removed on their own Security page."
				.to_owned(),
		));
	}
	for sql in [
		"DELETE FROM totp_credentials WHERE user_id = $1",
		"DELETE FROM passkeys WHERE user_id = $1",
		"DELETE FROM recovery_codes WHERE user_id = $1",
		"DELETE FROM sessions WHERE user_id = $1",
		"DELETE FROM auth_flows WHERE user_id = $1",
	] {
		sqlx::query(sql).bind(id.0).execute(&mut *tx).await?;
	}
	let row = user_row(&mut *tx, id).await?;
	tx.commit().await?;
	record(
		db,
		admin,
		"admin.user_second_factors_reset",
		Target::new("user", id).named(&row.name),
		Diff::new().set("email", row.email.clone()),
	)
	.await;
	Ok(row)
}

/// Deletes a person and what is theirs alone: memberships, sessions, tokens, two-step
/// verification, passkeys, linked sign-ins, and the invitations sent to their address.
/// What they made in a team stays with the team (rows that point at them lose the
/// pointer). Refused for the administrator and for the only Owner of a team.
///
/// # Errors
/// `NotFound` for anyone but the administrator and for an unknown person, `Validation` for
/// the administrator, `Conflict` naming the teams that would be left without an Owner.
pub async fn delete_user(db: &PgPool, admin: UserId, id: UserId) -> AppResult<()> {
	require(db, admin).await?;
	let mut tx = db.begin().await?;
	let (is_admin, name, email): (bool, String, String) =
		sqlx::query_as("SELECT instance_admin, name, email FROM users WHERE id = $1 FOR UPDATE")
			.bind(id.0)
			.fetch_optional(&mut *tx)
			.await?
			.ok_or(ServerError::NotFound)?;
	if is_admin {
		return Err(ServerError::Validation(
			"The administrator cannot be deleted: transfer the role to someone else first."
				.to_owned(),
		));
	}
	let owner = owner_role(&mut tx).await?;
	// The user's row is held, so no membership appears; hold their teams still while the check
	// and the delete run, the same lock a role change takes.
	members::lock_teams_of(&mut tx, id).await?;
	let alone: Vec<String> = sqlx::query_scalar(
		"SELECT t.name FROM team_members m JOIN teams t ON t.id = m.team_id
		WHERE m.user_id = $1 AND m.role_id = $2
			AND NOT EXISTS (SELECT 1 FROM team_members o
				WHERE o.team_id = m.team_id AND o.role_id = $2 AND o.user_id <> $1)
		ORDER BY t.id",
	)
	.bind(id.0)
	.bind(owner)
	.fetch_all(&mut *tx)
	.await?;
	if !alone.is_empty() {
		return Err(ServerError::Conflict(format!(
			"{name} is the only Owner of {}. Make someone else an Owner or delete the team first.",
			alone.join(", ")
		)));
	}
	sqlx::query("DELETE FROM team_invites WHERE lower(email) = lower($1)")
		.bind(&email)
		.execute(&mut *tx)
		.await?;
	sqlx::query("DELETE FROM users WHERE id = $1 AND NOT instance_admin")
		.bind(id.0)
		.execute(&mut *tx)
		.await?;
	tx.commit().await?;
	record(
		db,
		admin,
		"admin.user_deleted",
		Target::new("user", id).named(&name),
		Diff::new().set("email", email),
	)
	.await;
	Ok(())
}

// --- teams -----------------------------------------------------------------------------------

const TEAM_COLUMNS: &str = "t.id, t.name, t.slug, t.created_at, t.suspended_at,
	(SELECT array_agg(u.name ORDER BY m.joined_at, u.id) FROM team_members m
		JOIN users u ON u.id = m.user_id JOIN roles r ON r.id = m.role_id
		WHERE m.team_id = t.id AND r.team_id IS NULL AND r.name = 'Owner') AS owners,
	(SELECT COUNT(*) FROM team_members m WHERE m.team_id = t.id) AS members,
	(SELECT COUNT(*) FROM servers s WHERE s.team_id = t.id) AS servers";

/// The kinds the list shows.
const LIST_KINDS: [QuotaKind; 4] = [
	QuotaKind::Applications,
	QuotaKind::Databases,
	QuotaKind::CpuMillis,
	QuotaKind::MemoryMb,
];

async fn usage(db: &PgPool, team: TeamId, kinds: &[QuotaKind]) -> AppResult<Vec<Usage>> {
	let limits = quotas::limits(db, team).await?;
	let now = OffsetDateTime::now_utc();
	let mut out = Vec::with_capacity(kinds.len());
	for &kind in kinds {
		out.push(Usage {
			kind,
			used: quotas::used(db, team, kind, now).await?,
			limit: limits.get(&kind).copied(),
		});
	}
	Ok(out)
}

async fn team_row(db: &PgPool, id: TeamId, kinds: &[QuotaKind]) -> AppResult<TeamRow> {
	let raw: TeamRaw = sqlx::query_as(sqlx::AssertSqlSafe(format!(
		"SELECT {TEAM_COLUMNS} FROM teams t WHERE t.id = $1"
	)))
	.bind(id.0)
	.fetch_optional(db)
	.await?
	.ok_or(ServerError::NotFound)?;
	with_usage(db, raw, kinds).await
}

async fn with_usage(db: &PgPool, raw: TeamRaw, kinds: &[QuotaKind]) -> AppResult<TeamRow> {
	Ok(TeamRow {
		usage: usage(db, raw.id, kinds).await?,
		id: raw.id,
		name: raw.name,
		slug: raw.slug,
		created_at: raw.created_at,
		suspended_at: raw.suspended_at,
		owners: raw.owners.unwrap_or_default(),
		members: raw.members,
		servers: raw.servers,
	})
}

/// The teams of this instance, oldest first.
///
/// # Errors
/// `NotFound` for anyone but the administrator.
pub async fn teams(db: &PgPool, admin: UserId, query: &Query) -> AppResult<Listing<TeamRow>> {
	require(db, admin).await?;
	let pattern = query.pattern();
	let total: i64 = sqlx::query_scalar(
		r"SELECT COUNT(*) FROM teams t WHERE ($1::text IS NULL OR t.name ILIKE $1 OR t.slug ILIKE $1)",
	)
	.bind(&pattern)
	.fetch_one(db)
	.await?;
	let raws: Vec<TeamRaw> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
		"SELECT {TEAM_COLUMNS} FROM teams t
		WHERE ($1::text IS NULL OR t.name ILIKE $1 OR t.slug ILIKE $1)
		ORDER BY t.created_at, t.id LIMIT $2 OFFSET $3"
	)))
	.bind(&pattern)
	.bind(query.limit())
	.bind(query.offset())
	.fetch_all(db)
	.await?;
	let mut items = Vec::with_capacity(raws.len());
	for raw in raws {
		items.push(with_usage(db, raw, &LIST_KINDS).await?);
	}
	Ok(Listing { items, total })
}

/// What a team still has that blocks its deletion.
async fn resources(db: impl sqlx::PgExecutor<'_>, team: TeamId) -> Result<Resources, sqlx::Error> {
	sqlx::query_as(
		r"SELECT
			(SELECT COUNT(*) FROM applications a JOIN projects p ON p.id = a.project_id WHERE p.team_id = $1) AS applications,
			(SELECT COUNT(*) FROM databases d JOIN projects p ON p.id = d.project_id WHERE p.team_id = $1) AS databases,
			(SELECT COUNT(*) FROM models m JOIN projects p ON p.id = m.project_id WHERE p.team_id = $1) AS models,
			(SELECT COUNT(*) FROM stacks k JOIN projects p ON p.id = k.project_id WHERE p.team_id = $1) AS stacks,
			(SELECT COUNT(*) FROM volumes v JOIN environments e ON e.id = v.environment_id
				JOIN projects p ON p.id = e.project_id WHERE p.team_id = $1 AND v.standalone) AS volumes,
			(SELECT COUNT(*) FROM external_resources x JOIN environments e ON e.id = x.environment_id
				JOIN projects p ON p.id = e.project_id WHERE p.team_id = $1) AS external_resources,
			(SELECT COUNT(*) FROM buckets b JOIN environments e ON e.id = b.environment_id
				JOIN projects p ON p.id = e.project_id WHERE p.team_id = $1) AS buckets,
			(SELECT COUNT(*) FROM servers s WHERE s.team_id = $1 AND NOT s.is_local) AS servers,
			(SELECT COUNT(*) FROM model_files f WHERE f.team_id = $1) AS model_files,
			(SELECT COUNT(*) FROM volume_sources r JOIN servers s ON s.id = r.server_id
				WHERE s.team_id = $1) AS volume_sources,
			(SELECT COUNT(*) FROM server_tunnels t
				JOIN servers s ON s.id = t.server_id
				JOIN cloudflare_accounts c ON c.id = t.cloudflare_account_id
				WHERE s.team_id = $1 OR c.team_id = $1) AS tunnels,
			(SELECT COUNT(*) FROM dns_providers d WHERE d.team_id = $1
				AND EXISTS (SELECT 1 FROM servers WHERE team_id = $1 AND is_local)
				AND NOT EXISTS (SELECT 1 FROM servers WHERE team_id <> $1 AND is_local)) AS dns_providers,
			EXISTS (SELECT 1 FROM control_plane_backup_settings b
				WHERE b.server_id IN (SELECT id FROM servers WHERE team_id = $1)
					OR b.target_id IN (SELECT id FROM backup_targets WHERE team_id = $1)) AS control_plane_backup",
	)
	.bind(team.0)
	.fetch_one(db)
	.await
}

/// One team: its people and what it uses.
///
/// # Errors
/// `NotFound` for anyone but the administrator, and for an unknown team.
pub async fn team(db: &PgPool, admin: UserId, id: TeamId) -> AppResult<TeamDetail> {
	require(db, admin).await?;
	let team = team_row(db, id, &QuotaKind::ALL).await?;
	let members = sqlx::query_as(
		r"SELECT u.id AS user_id, u.name, u.email, r.name AS role,
			(r.team_id IS NULL AND r.name = 'Owner') AS owner
		FROM team_members m JOIN users u ON u.id = m.user_id JOIN roles r ON r.id = m.role_id
		WHERE m.team_id = $1 ORDER BY m.joined_at, u.id",
	)
	.bind(id.0)
	.fetch_all(db)
	.await?;
	let resources = resources(db, id).await?;
	let borrowers = borrowers(db, id).await?;
	let blockers = refusals(&team.name, &resources, &borrowers);
	Ok(TeamDetail {
		team,
		members,
		resources,
		borrowers,
		blockers,
	})
}

/// Suspends a team: deploys, creates, redeploys, restarts and changes are refused while it can
/// still be read, and what runs keeps running unless `stop` is set, which queues the stop of
/// its running applications, databases, models and stacks. Backups keep running.
///
/// # Errors
/// `NotFound` for anyone but the administrator and for an unknown team.
pub async fn suspend_team(
	s: &AppState,
	admin: UserId,
	id: TeamId,
	stop: bool,
) -> AppResult<Suspended> {
	require(&s.db, admin).await?;
	let changed =
		sqlx::query("UPDATE teams SET suspended_at = NOW() WHERE id = $1 AND suspended_at IS NULL")
			.bind(id.0)
			.execute(&s.db)
			.await?
			.rows_affected();
	let row = team_row(&s.db, id, &LIST_KINDS).await?;
	let stopped = if stop {
		Some(stop::everything(s, id).await?)
	} else {
		None
	};
	if changed > 0 || stop {
		let diff = Diff::new().set("stop", stop);
		let target = || Target::new("team", id).named(&row.slug);
		audit::log(
			&s.db,
			admin,
			id,
			"admin.team_suspended",
			target(),
			diff.clone(),
		)
		.await;
		if home_team(&s.db, admin).await != Some(id) {
			record(&s.db, admin, "admin.team_suspended", target(), diff).await;
		}
	}
	Ok(Suspended { team: row, stopped })
}

/// Lifts a suspension. Nothing that was stopped starts again by itself.
///
/// # Errors
/// `NotFound` for anyone but the administrator and for an unknown team.
pub async fn unsuspend_team(db: &PgPool, admin: UserId, id: TeamId) -> AppResult<TeamRow> {
	require(db, admin).await?;
	let changed = sqlx::query(
		"UPDATE teams SET suspended_at = NULL WHERE id = $1 AND suspended_at IS NOT NULL",
	)
	.bind(id.0)
	.execute(db)
	.await?
	.rows_affected();
	let row = team_row(db, id, &LIST_KINDS).await?;
	if changed > 0 {
		let target = || Target::new("team", id).named(&row.slug);
		audit::log(
			db,
			admin,
			id,
			"admin.team_unsuspended",
			target(),
			Diff::new(),
		)
		.await;
		if home_team(db, admin).await != Some(id) {
			record(db, admin, "admin.team_unsuspended", target(), Diff::new()).await;
		}
	}
	Ok(row)
}

/// Deletes a team with its members' memberships, settings, tokens and audit log. Refused
/// while it has an application, database, model, stack or server of its own, a model
/// download, a Cloudflare tunnel, podkit's own backups, or (on the host's last `local`
/// server) DNS providers, and while another team still uses a server it lends: delete or move
/// those first, or suspend the team instead.
///
/// # Errors
/// `NotFound` for anyone but the administrator and for an unknown team, `Conflict` with
/// what is left.
pub async fn delete_team(s: &AppState, admin: UserId, id: TeamId) -> AppResult<()> {
	let db = &s.db;
	require(db, admin).await?;
	let gone = remove_team(db, id).await?;
	crate::sandboxes::sweeper::kick(s, gone.sandboxes);
	crate::networks::cleanup::kick(s, gone.servers);
	record(
		db,
		admin,
		"admin.team_deleted",
		Target::new("team", id).named(&gone.slug),
		Diff::new().set("name", gone.name),
	)
	.await;
	Ok(())
}

/// A team that was deleted.
#[derive(Debug)]
pub(crate) struct Removed {
	pub name: String,
	pub slug: String,
	/// The servers that held a Podman network of the team's environments, as they were before
	/// the delete: the team's own `local` server goes with it, so the caller (which has the
	/// networks removed with [`crate::networks::cleanup::kick`]) cannot look it up again.
	pub servers: Vec<crate::servers::Server>,
	/// The team's sandboxes, whose containers the caller has removed with
	/// [`crate::sandboxes::sweeper::kick`].
	pub sandboxes: crate::sandboxes::sweeper::Left,
}

/// The one place a team is deleted, for the administrator and for an Owner: locks the team
/// row, its projects and its servers (in that order, each by id), refuses while anything is
/// left that the delete would destroy or strand, and deletes the row, whose foreign keys take
/// the memberships, roles, invites, tokens, settings and audit log with it.
///
/// A create in a project takes a share lock on the project row and a placement on a server one
/// on the server row, not on the team row, so the project and server locks are what make the
/// check hold: a create under way finishes first and is counted, a later one waits and then
/// fails on its missing project. Two deletes meet one after the other (the second finds no
/// team).
///
/// # Errors
/// `NotFound` for an unknown team, `Conflict` with what is left, and with the teams that still
/// use a server this team lends.
pub(crate) async fn remove_team(db: &PgPool, id: TeamId) -> AppResult<Removed> {
	let mut tx = db.begin().await?;
	let (name, slug): (String, String) =
		sqlx::query_as("SELECT name, slug FROM teams WHERE id = $1 FOR UPDATE")
			.bind(id.0)
			.fetch_optional(&mut *tx)
			.await?
			.ok_or(ServerError::NotFound)?;
	for lock in [
		"SELECT id FROM projects WHERE team_id = $1 ORDER BY id FOR UPDATE",
		"SELECT id FROM servers WHERE team_id = $1 ORDER BY id FOR UPDATE",
	] {
		sqlx::query(lock).bind(id.0).execute(&mut *tx).await?;
	}
	let resources = resources(&mut *tx, id).await?;
	let borrowers = borrowers(&mut *tx, id).await?;
	let blockers = refusals(&name, &resources, &borrowers);
	if !blockers.is_empty() {
		return Err(ServerError::Conflict(blockers.join(" ")));
	}
	let held: Vec<ServerId> = sqlx::query_scalar(
		"SELECT DISTINCT server_id FROM networks
		WHERE team_id = $1 AND kind = 'environment' AND NOT imported ORDER BY server_id",
	)
	.bind(id.0)
	.fetch_all(&mut *tx)
	.await?;
	let mut servers = Vec::with_capacity(held.len());
	for server in held {
		servers.extend(crate::servers::find(&mut *tx, server).await?);
	}
	let sandboxes = crate::sandboxes::sweeper::of_team(&mut tx, id).await?;
	let own: Vec<i64> = sqlx::query_scalar("SELECT id FROM servers WHERE team_id = $1")
		.bind(id.0)
		.fetch_all(&mut *tx)
		.await?;
	let own: Vec<ServerId> = own.into_iter().map(ServerId).collect();
	crate::firewall::hand_over(&mut tx, &own).await?;
	sqlx::query("DELETE FROM teams WHERE id = $1")
		.bind(id.0)
		.execute(&mut *tx)
		.await?;
	tx.commit().await?;
	Ok(Removed {
		name,
		slug,
		servers,
		sandboxes,
	})
}

/// Other teams' rows on the servers of `team`, per team: what the foreign keys of `servers`
/// refuse to delete, and the cron tasks that would silently go. The test
/// `only_the_borrower_tables_restrict_a_server` keeps this list whole.
async fn borrowers(
	db: impl sqlx::PgExecutor<'_>,
	team: TeamId,
) -> Result<Vec<Borrower>, sqlx::Error> {
	sqlx::query_as(
		r"SELECT t.name, COUNT(*) FROM (
			SELECT p.team_id FROM applications r JOIN projects p ON p.id = r.project_id
				JOIN servers s ON s.id = r.server_id WHERE s.team_id = $1
			UNION ALL
			SELECT p.team_id FROM databases r JOIN projects p ON p.id = r.project_id
				JOIN servers s ON s.id = r.server_id WHERE s.team_id = $1
			UNION ALL
			SELECT p.team_id FROM models r JOIN projects p ON p.id = r.project_id
				JOIN servers s ON s.id = r.server_id WHERE s.team_id = $1
			UNION ALL
			SELECT p.team_id FROM stacks r JOIN projects p ON p.id = r.project_id
				JOIN servers s ON s.id = r.server_id WHERE s.team_id = $1
			UNION ALL
			SELECT p.team_id FROM buckets r JOIN environments e ON e.id = r.environment_id
				JOIN projects p ON p.id = e.project_id
				JOIN servers s ON s.id = r.server_id WHERE s.team_id = $1
			UNION ALL
			SELECT p.team_id FROM cron_tasks r JOIN projects p ON p.id = r.project_id
				JOIN servers s ON s.id = r.server_id WHERE s.team_id = $1
			UNION ALL
			SELECT p.team_id FROM volumes r JOIN environments e ON e.id = r.environment_id
				JOIN projects p ON p.id = e.project_id
				JOIN servers s ON s.id = r.server_id WHERE s.team_id = $1
			UNION ALL
			SELECT r.team_id FROM model_files r JOIN servers s ON s.id = r.server_id
				WHERE s.team_id = $1
			UNION ALL
			SELECT r.team_id FROM sandboxes r JOIN servers s ON s.id = r.server_id
				WHERE s.team_id = $1 AND r.status IN ('creating', 'running')
		) b JOIN teams t ON t.id = b.team_id
		WHERE b.team_id <> $1
		GROUP BY t.id, t.name ORDER BY t.name, t.id",
	)
	.bind(team.0)
	.fetch_all(db)
	.await
}

// --- the administrator role ------------------------------------------------------------------

/// Who gets the role, and the proof that the administrator means it.
#[derive(Debug)]
pub struct Transfer<'a> {
	pub to: UserId,
	pub password: &'a str,
	/// An authenticator or recovery code; needed when the administrator has two-step
	/// verification.
	pub code: Option<&'a str>,
}

/// The password, and the second factor when there is one: a session alone is not enough to
/// give the instance away.
async fn reauthenticate(
	s: &AppState,
	user: UserId,
	password: &str,
	code: Option<&str>,
) -> AppResult<()> {
	use crate::throttle::{self, Who};
	use crate::two_factor::service as two_factor;
	if !two_factor::has_password(&s.db, user).await? {
		return Err(ServerError::Validation(
			"This account has no password, so it cannot confirm a transfer. Set a password first."
				.to_owned(),
		));
	}
	two_factor::confirm_password(&s.db, user, password).await?;
	if two_factor::enrolled(&s.db, user).await? {
		let Some(code) = code.filter(|c| !c.trim().is_empty()) else {
			return Err(ServerError::TwoFactorCodeRequired);
		};
		let attempt = throttle::begin(&s.db, Who::User(user)).await?;
		let right = two_factor::check_code(s, user, code).await?;
		attempt.finish(right).await;
		if !right {
			return Err(ServerError::InvalidCredentials);
		}
	}
	Ok(())
}

/// Moves the flag from `from` to `to` in one transaction, holding the row of each: the
/// database allows one administrator, and nothing here counts first and writes after.
///
/// # Errors
/// `NotFound` when `from` is not the administrator (any more) or `to` does not exist,
/// `Validation` for a suspended `to` or for the same account.
pub async fn move_role(db: &PgPool, from: UserId, to: UserId) -> AppResult<()> {
	if from == to {
		return Err(ServerError::Validation(
			"That account is the administrator already.".to_owned(),
		));
	}
	let mut tx = db.begin().await?;
	let current: Option<bool> =
		sqlx::query_scalar("SELECT instance_admin FROM users WHERE id = $1 FOR UPDATE")
			.bind(from.0)
			.fetch_optional(&mut *tx)
			.await?;
	if current != Some(true) {
		return Err(ServerError::NotFound);
	}
	let target: Option<Option<OffsetDateTime>> =
		sqlx::query_scalar("SELECT suspended_at FROM users WHERE id = $1 FOR UPDATE")
			.bind(to.0)
			.fetch_optional(&mut *tx)
			.await?;
	match target {
		None => {
			return Err(ServerError::Validation(
				"That account does not exist.".to_owned(),
			));
		}
		Some(Some(_)) => {
			return Err(ServerError::Validation(
				"A suspended account cannot be the administrator: lift its suspension first."
					.to_owned(),
			));
		}
		Some(None) => {}
	}
	sqlx::query("UPDATE users SET instance_admin = FALSE WHERE id = $1")
		.bind(from.0)
		.execute(&mut *tx)
		.await?;
	sqlx::query("UPDATE users SET instance_admin = TRUE WHERE id = $1")
		.bind(to.0)
		.execute(&mut *tx)
		.await?;
	tx.commit().await?;
	Ok(())
}

/// Hands the administrator role to `request.to`. The old administrator keeps their sessions
/// and teams but not the console: the role is read on every request.
///
/// # Errors
/// `NotFound` for anyone but the administrator, `Validation` for a wrong password or an
/// account that cannot take the role, `TwoFactorCodeRequired` or `InvalidCredentials` for
/// the second factor.
pub async fn transfer(s: &AppState, admin: UserId, request: &Transfer<'_>) -> AppResult<()> {
	require(&s.db, admin).await?;
	reauthenticate(s, admin, request.password, request.code).await?;
	move_role(&s.db, admin, request.to).await?;
	let name: String = sqlx::query_scalar("SELECT name FROM users WHERE id = $1")
		.bind(request.to.0)
		.fetch_one(&s.db)
		.await?;
	let team = match home_team(&s.db, admin).await {
		Some(t) => Some(t),
		None => home_team(&s.db, request.to).await,
	};
	if let Some(team) = team {
		audit::log(
			&s.db,
			admin,
			team,
			"instance.admin_transferred",
			Target::new("user", request.to).named(&name),
			Diff::new().set("from", admin.0).set("to", request.to.0),
		)
		.await;
	}
	Ok(())
}
