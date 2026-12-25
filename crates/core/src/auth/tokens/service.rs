//! API token use cases shared by the JSON API and the web UI.

use sha2::{Digest, Sha256};
use sqlx::PgPool;
use time::{Duration, OffsetDateTime};

use super::{ApiToken, Ceiling, Grant, PREFIX, Scope};
use crate::audit::{self, Diff, Target};
use crate::auth::permission::{Action, Resource, authorize};
use crate::db::is_unique_violation;
use crate::error::{AppResult, ServerError};
use crate::ids::{ApiTokenId, ProjectId, TeamId, UserId};
use crate::scope;

const MAX_NAME_LEN: usize = 60;
const MAX_PROJECTS: usize = 100;
/// `last_used_at` is written at most this often per token.
const LAST_USED_EVERY: Duration = Duration::minutes(1);
const NAME_CONSTRAINT: &str = "api_tokens_user_id_team_id_name_key";
/// Hex characters of the public prefix and of the 32-byte secret.
const PREFIX_LEN: usize = 8;
const SECRET_LEN: usize = 64;

/// What a new token is made from.
pub struct CreateInput {
	pub name: String,
	pub scopes: Vec<Scope>,
	/// Empty means every project of the team.
	pub project_ids: Vec<ProjectId>,
	/// Only with the `sandbox` scope and without `root`.
	pub ceiling: Option<Ceiling>,
	pub expires_at: Option<OffsetDateTime>,
}

/// A new token and the only copy of its secret.
pub struct Created {
	pub token: ApiToken,
	/// The whole `pk_<prefix>_<secret>` string.
	pub secret: String,
}

fn digest(secret: &str) -> Vec<u8> {
	Sha256::digest(secret.as_bytes()).to_vec()
}

fn parse_scopes(raw: &[String]) -> Vec<Scope> {
	raw.iter().filter_map(|s| Scope::parse(s)).collect()
}

struct Row {
	id: ApiTokenId,
	name: String,
	prefix: String,
	scopes: Vec<String>,
	project_ids: Vec<i64>,
	expires_at: Option<OffsetDateTime>,
	last_used_at: Option<OffsetDateTime>,
	created_at: OffsetDateTime,
}

impl From<Row> for ApiToken {
	fn from(r: Row) -> Self {
		Self {
			id: r.id,
			name: r.name,
			prefix: r.prefix,
			scopes: parse_scopes(&r.scopes),
			project_ids: r.project_ids.into_iter().map(ProjectId).collect(),
			ceiling: None,
			expires_at: r.expires_at,
			last_used_at: r.last_used_at,
			created_at: r.created_at,
		}
	}
}

fn validate(body: &CreateInput) -> AppResult<()> {
	let name = body.name.trim();
	if name.is_empty() || name.chars().count() > MAX_NAME_LEN || name.chars().any(char::is_control)
	{
		return Err(ServerError::Validation(format!(
			"Name must be 1 to {MAX_NAME_LEN} characters."
		)));
	}
	if body.scopes.is_empty() {
		return Err(ServerError::Validation(
			"Pick at least one scope.".to_owned(),
		));
	}
	if body.project_ids.len() > MAX_PROJECTS {
		return Err(ServerError::Validation(format!(
			"A token can be limited to at most {MAX_PROJECTS} projects."
		)));
	}
	if body
		.expires_at
		.is_some_and(|t| t <= OffsetDateTime::now_utc())
	{
		return Err(ServerError::Validation(
			"The expiry must be in the future.".to_owned(),
		));
	}
	if let Some(ceiling) = &body.ceiling {
		check_ceiling(&body.scopes, ceiling)?;
	}
	Ok(())
}

fn check_ceiling(scopes: &[Scope], ceiling: &Ceiling) -> AppResult<()> {
	let invalid = |m: &str| Err(ServerError::Validation(m.to_owned()));
	// `root` could make a token without one.
	if !scopes.contains(&Scope::Sandbox) || scopes.contains(&Scope::Root) {
		return invalid("Sandbox limits go with the sandbox scope, and not with root.");
	}
	if ceiling
		.runtimes
		.iter()
		.any(|r| !crate::sandboxes::RUNTIMES.contains(&r.as_str()))
	{
		return invalid("A runtime class is crun, runc or runsc.");
	}
	if ceiling.max_sandboxes.is_some_and(|n| n == 0 || n > 1000) {
		return invalid("The most sandboxes is between 1 and 1000.");
	}
	if ceiling.cpu.is_some_and(|c| !(0.1..=256.0).contains(&c)) {
		return invalid("The CPU limit is between 0.1 and 256 cores.");
	}
	if ceiling
		.memory_mb
		.is_some_and(|m| !(32..=1 << 20).contains(&m))
	{
		return invalid("The memory limit is between 32 MB and 1 TB.");
	}
	if ceiling
		.lifetime_s
		.is_some_and(|l| !(10..=crate::sandboxes::MAX_LIFETIME_S).contains(&l))
	{
		return invalid("The lifetime limit is between 10 seconds and 24 hours.");
	}
	Ok(())
}

/// Reads the ceilings of `tokens` into them.
async fn with_ceilings<'a>(
	db: &PgPool,
	tokens: impl Iterator<Item = &'a mut ApiToken>,
) -> AppResult<()> {
	let mut tokens: Vec<&mut ApiToken> = tokens.collect();
	let ids: Vec<i64> = tokens.iter().map(|t| t.id.0).collect();
	let found: Vec<(i64, sqlx::types::Json<Ceiling>)> = sqlx::query_as(
		"SELECT id, sandbox_ceiling FROM api_tokens
		WHERE id = ANY($1) AND sandbox_ceiling IS NOT NULL",
	)
	.bind(ids)
	.fetch_all(db)
	.await?;
	for (id, ceiling) in found {
		if let Some(token) = tokens.iter_mut().find(|t| t.id.0 == id) {
			token.ceiling = Some(ceiling.0);
		}
	}
	Ok(())
}

/// A token belongs to its owner in a team they are in: anyone else, whether the team exists or
/// not, is told it is not found, as everywhere else (see `auth::team_gate`).
async fn require_member(db: &PgPool, user: UserId, team: TeamId) -> AppResult<()> {
	if crate::auth::team_gate::is_member(db, user, team).await? {
		Ok(())
	} else {
		Err(ServerError::NotFound)
	}
}

/// Makes a token for `user` in `team`. Any member may; the token can never do more than
/// the user can. Projects it is limited to must be the team's own (another team's is a
/// 404).
pub async fn create(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	mut body: CreateInput,
) -> AppResult<Created> {
	require_member(db, user, team).await?;
	validate(&body)?;
	body.scopes
		.sort_by_key(|s| Scope::ALL.iter().position(|a| a == s));
	body.scopes.dedup();
	body.project_ids.sort_by_key(|p| p.0);
	body.project_ids.dedup();
	for project in &body.project_ids {
		scope::project(db, team, *project).await?;
	}

	let prefix = crypto::generate_token(PREFIX_LEN / 2);
	let secret = crypto::generate_token(SECRET_LEN / 2);
	let scopes: Vec<String> = body.scopes.iter().map(|s| s.as_str().to_owned()).collect();
	let projects: Vec<i64> = body.project_ids.iter().map(|p| p.0).collect();
	let mut tx = db.begin().await?;
	crate::teams::hold(&mut tx, team).await?;
	// Waits for a removal of the member that is running, and sees its result: a token never
	// outlives the membership it was made under (see `members::remove`).
	sqlx::query_scalar!(
		"SELECT user_id FROM team_members WHERE team_id = $1 AND user_id = $2 FOR KEY SHARE",
		team as TeamId,
		user as UserId,
	)
	.fetch_optional(&mut *tx)
	.await?
	.ok_or(ServerError::NotFound)?;
	let row = sqlx::query_as!(
		Row,
		r#"
			INSERT INTO api_tokens
				(id, team_id, user_id, name, prefix, hash, scopes, project_ids, expires_at)
			VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
			RETURNING id AS "id: ApiTokenId",
				name, prefix, scopes, project_ids, expires_at,
				last_used_at, created_at
		"#,
		ApiTokenId::generate() as ApiTokenId,
		team as TeamId,
		user as UserId,
		body.name.trim(),
		prefix,
		digest(&secret),
		&scopes,
		&projects,
		body.expires_at,
	)
	.fetch_one(&mut *tx)
	.await
	.map_err(|e| {
		if is_unique_violation(&e, NAME_CONSTRAINT) {
			ServerError::Conflict("you already have a token with that name".to_owned())
		} else {
			e.into()
		}
	})?;
	let mut token: ApiToken = row.into();
	if let Some(ceiling) = body.ceiling {
		sqlx::query("UPDATE api_tokens SET sandbox_ceiling = $2 WHERE id = $1")
			.bind(token.id)
			.bind(sqlx::types::Json(&ceiling))
			.execute(&mut *tx)
			.await?;
		token.ceiling = Some(ceiling);
	}
	tx.commit().await?;
	audit::log(
		db,
		user,
		team,
		"api_token.create",
		Target::new("api_token", token.id).named(&token.name),
		Diff::new()
			.set("name", token.name.clone())
			.set(
				"scopes",
				token.scopes.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
			)
			.set(
				"project_ids",
				token.project_ids.iter().map(|p| p.0).collect::<Vec<_>>(),
			)
			.set(
				"expires_at",
				token.expires_at.map(OffsetDateTime::unix_timestamp),
			)
			.set("sandbox_ceiling", serde_json::json!(token.ceiling))
			.secret("secret"),
	)
	.await;
	Ok(Created {
		token,
		secret: format!("{PREFIX}{prefix}_{secret}"),
	})
}

/// The caller's own tokens in the team, newest first. Never the secrets: they are not
/// stored.
pub async fn list(db: &PgPool, user: UserId, team: TeamId) -> AppResult<Vec<ApiToken>> {
	require_member(db, user, team).await?;
	let rows = sqlx::query_as!(
		Row,
		r#"
			SELECT id AS "id: ApiTokenId",
				name, prefix, scopes, project_ids, expires_at,
				last_used_at, created_at
			FROM api_tokens WHERE team_id = $1 AND user_id = $2 ORDER BY created_at DESC, id DESC
		"#,
		team as TeamId,
		user as UserId,
	)
	.fetch_all(db)
	.await?;
	let mut tokens: Vec<ApiToken> = rows.into_iter().map(Into::into).collect();
	with_ceilings(db, tokens.iter_mut()).await?;
	Ok(tokens)
}

/// Deletes one of the caller's tokens; it stops working at once. Someone else's token, or
/// one from another team, is `TokenNotFound`.
pub async fn revoke(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	id: ApiTokenId,
) -> AppResult<ApiTokenId> {
	require_member(db, user, team).await?;
	let gone = sqlx::query!(
		"DELETE FROM api_tokens WHERE id = $1 AND team_id = $2 AND user_id = $3",
		id as ApiTokenId,
		team as TeamId,
		user as UserId,
	)
	.execute(db)
	.await?
	.rows_affected();
	if gone == 0 {
		return Err(ServerError::TokenNotFound);
	}
	audit::log(
		db,
		user,
		team,
		"api_token.revoke",
		Target::new("api_token", id),
		Diff::new(),
	)
	.await;
	Ok(id)
}

/// Refuses acting on a member whose role can do more than `actor`'s, the rule removing a member
/// has.
async fn ensure_may_act_on(
	db: &PgPool,
	actor: UserId,
	team: TeamId,
	their_role: crate::ids::RoleId,
) -> AppResult<()> {
	if crate::members::role_within(db, actor, team, their_role).await? {
		Ok(())
	} else {
		Err(ServerError::Validation(
			"You can't act on the tokens of someone who can do more than you.".to_owned(),
		))
	}
}

/// A token of a member, with whose it is.
#[derive(Debug, Clone)]
pub struct MemberToken {
	pub user_id: UserId,
	pub token: ApiToken,
}

/// The tokens every member of the team made in it, one member's when `member` is given, newest
/// first; needs `read api_token`, which only an Owner holds by default. Never the secrets.
///
/// # Errors
/// `NotFound` when `member` is not in the team.
pub async fn list_of_members(
	db: &PgPool,
	actor: UserId,
	team: TeamId,
	member: Option<UserId>,
) -> AppResult<Vec<MemberToken>> {
	authorize(db, actor, team, Action::Read, Resource::ApiToken).await?;
	if let Some(member) = member {
		let theirs = crate::members::find(db, team, member)
			.await?
			.ok_or(ServerError::NotFound)?;
		ensure_may_act_on(db, actor, team, theirs.role_id).await?;
	}
	// A member whose role can do more than the actor's is left out: their tokens are not the
	// actor's to see, as they are not theirs to remove.
	let rows = sqlx::query!(
		r#"
			SELECT t.id AS "id: ApiTokenId", t.user_id AS "user_id: UserId",
				t.name, t.prefix, t.scopes, t.project_ids, t.expires_at, t.last_used_at, t.created_at
			FROM api_tokens t
			WHERE t.team_id = $1 AND ($2::bigint IS NULL OR t.user_id = $2)
			AND NOT EXISTS (
				SELECT 1 FROM team_members tm
				JOIN role_permissions rp ON rp.role_id = tm.role_id
				WHERE tm.team_id = $1 AND tm.user_id = t.user_id
				AND rp.permission_id NOT IN (
					SELECT own.permission_id FROM team_members a
					JOIN role_permissions own ON own.role_id = a.role_id
					WHERE a.team_id = $1 AND a.user_id = $3
				)
			)
			ORDER BY t.user_id, t.created_at DESC, t.id DESC
		"#,
		team as TeamId,
		member.map(|m| m.0),
		actor as UserId,
	)
	.fetch_all(db)
	.await?;
	let mut tokens: Vec<MemberToken> = rows
		.into_iter()
		.map(|r| MemberToken {
			user_id: r.user_id,
			token: Row {
				id: r.id,
				name: r.name,
				prefix: r.prefix,
				scopes: r.scopes,
				project_ids: r.project_ids,
				expires_at: r.expires_at,
				last_used_at: r.last_used_at,
				created_at: r.created_at,
			}
			.into(),
		})
		.collect();
	with_ceilings(db, tokens.iter_mut().map(|m| &mut m.token)).await?;
	Ok(tokens)
}

/// Deletes a token another member made in the team; it stops working at once. Needs `delete
/// api_token`. A token of someone who is not in the team, or of another team, is
/// `TokenNotFound`.
pub async fn revoke_of_member(
	db: &PgPool,
	actor: UserId,
	team: TeamId,
	member: UserId,
	id: ApiTokenId,
) -> AppResult<ApiTokenId> {
	authorize(db, actor, team, Action::Delete, Resource::ApiToken).await?;
	let theirs = crate::members::find(db, team, member)
		.await?
		.ok_or(ServerError::TokenNotFound)?;
	ensure_may_act_on(db, actor, team, theirs.role_id).await?;
	let gone = sqlx::query!(
		"DELETE FROM api_tokens WHERE id = $1 AND team_id = $2 AND user_id = $3",
		id as ApiTokenId,
		team as TeamId,
		member as UserId,
	)
	.execute(db)
	.await?
	.rows_affected();
	if gone == 0 {
		return Err(ServerError::TokenNotFound);
	}
	audit::log(
		db,
		actor,
		team,
		"api_token.revoke",
		Target::new("api_token", id),
		Diff::new().set("user_id", member.0),
	)
	.await;
	Ok(id)
}

/// Splits `pk_<prefix>_<secret>` and checks its shape, so a malformed string never
/// reaches the database.
fn split(raw: &str) -> Option<(&str, &str)> {
	let (prefix, secret) = raw.strip_prefix(PREFIX)?.split_once('_')?;
	let hex = |s: &str, len: usize| s.len() == len && s.bytes().all(|b| b.is_ascii_hexdigit());
	(hex(prefix, PREFIX_LEN) && hex(secret, SECRET_LEN)).then_some((prefix, secret))
}

/// The grant behind a presented token: `InvalidToken` when it is malformed, unknown or
/// revoked, `TokenExpired` past its expiry. Writes `last_used_at` at most once a minute.
pub async fn resolve(db: &PgPool, raw: &str) -> Result<Grant, ServerError> {
	// An address that keeps sending wrong tokens waits (SEC-01); a right token is not slowed.
	crate::throttle::check_token(db).await?;
	let Some((prefix, secret)) = split(raw) else {
		crate::throttle::token_failed(db).await;
		return Err(ServerError::InvalidToken);
	};
	let row = sqlx::query!(
		r#"
			SELECT t.id AS "id: ApiTokenId", t.team_id AS "team_id: TeamId",
				t.user_id AS "user_id: UserId", scopes, project_ids, expires_at, last_used_at,
				u.suspended_at IS NOT NULL AS "suspended!"
			FROM api_tokens t JOIN users u ON u.id = t.user_id
			WHERE prefix = $1 AND hash = $2
		"#,
		prefix,
		digest(secret),
	)
	.fetch_optional(db)
	.await?;
	let Some(row) = row else {
		crate::throttle::token_failed(db).await;
		return Err(ServerError::InvalidToken);
	};

	if row.suspended {
		return Err(ServerError::AccountSuspended);
	}
	let now = OffsetDateTime::now_utc();
	if row.expires_at.is_some_and(|t| t <= now) {
		return Err(ServerError::TokenExpired);
	}
	if row.last_used_at.is_none_or(|t| now - t >= LAST_USED_EVERY)
		&& let Err(e) = sqlx::query!(
			"UPDATE api_tokens SET last_used_at = NOW()
			WHERE id = $1 AND (last_used_at IS NULL OR last_used_at < NOW() - INTERVAL '1 minute')",
			row.id as ApiTokenId,
		)
		.execute(db)
		.await
	{
		tracing::warn!("failed to record API token use: {e}");
	}
	let scopes = parse_scopes(&row.scopes);
	// Only a `sandbox` token can have one.
	let ceiling = if scopes.contains(&Scope::Sandbox) {
		sqlx::query_scalar::<_, Option<sqlx::types::Json<Ceiling>>>(
			"SELECT sandbox_ceiling FROM api_tokens WHERE id = $1",
		)
		.bind(row.id)
		.fetch_one(db)
		.await?
		.map(|c| c.0)
	} else {
		None
	};
	Ok(Grant {
		ceiling,
		token: row.id,
		team: row.team_id,
		user: row.user_id,
		scopes,
		projects: row.project_ids.into_iter().map(ProjectId).collect(),
	})
}

#[cfg(test)]
mod unit {
	use super::*;

	#[test]
	fn token_shape_is_checked_before_the_database() {
		let secret = "a".repeat(SECRET_LEN);
		let ok = format!("pk_12345678_{secret}");
		assert_eq!(split(&ok), Some(("12345678", secret.as_str())));
		for bad in [
			"",
			"pk_",
			"pk_12345678",
			"pk_1234567_aaaa",
			&format!("pk_12345678_{}", "a".repeat(SECRET_LEN - 1)),
			&format!("pk_1234567z_{secret}"),
			&format!("xx_12345678_{secret}"),
			&format!("pk_12345678_{}z", "a".repeat(SECRET_LEN - 1)),
		] {
			assert!(split(bad).is_none(), "{bad:?}");
		}
	}
}
