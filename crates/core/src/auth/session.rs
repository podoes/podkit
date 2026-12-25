//! Opaque server-side sessions. The client holds a random token; only its
//! SHA-256 digest is stored, so a database leak does not yield usable tokens.

use sha2::{Digest, Sha256};
use sqlx::PgExecutor;
use time::{Duration, OffsetDateTime};

use crate::error::ServerError;
use crate::ids::UserId;

pub const SESSION_TTL: Duration = Duration::hours(24);

fn digest(token: &str) -> Vec<u8> {
	Sha256::digest(token.as_bytes()).to_vec()
}

/// How a session began, for the session list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
	/// Email and password (and a second factor when the account has one).
	Password,
	/// An identity provider.
	Sso,
	/// A passkey, with no password.
	Passkey,
}

impl Method {
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Password => "password",
			Self::Sso => "sso",
			Self::Passkey => "passkey",
		}
	}
}

/// Starts a password session for `user` and returns the plaintext token (shown once).
#[cfg(test)]
pub async fn create(db: impl PgExecutor<'_>, user: UserId) -> Result<String, ServerError> {
	create_with(db, user, Method::Password).await
}

/// [`create`], recording how the person signed in and where from (the address and browser
/// of the request being served). Every sign-in (password, identity provider, passkey) ends
/// here, so the one refusal of a suspended account is here.
///
/// # Errors
/// `AccountSuspended` for a suspended account; a database failure otherwise.
pub async fn create_with(
	db: impl PgExecutor<'_>,
	user: UserId,
	method: Method,
) -> Result<String, ServerError> {
	create_checked(db, user, method, None).await
}

/// [`create_with`] that also needs the account's `password_version` to be `version` (when
/// given): the password a sign-in checked must still be the account's. The check and the
/// insert are one statement on the user's row, which a password change or reset also locks,
/// so one of the two goes first and the other sees it: a session made before a reset is ended
/// by it, one that would be made after is refused.
///
/// # Errors
/// `AccountSuspended` for a suspended account, `InvalidCredentials` when the password changed.
pub async fn create_checked(
	db: impl PgExecutor<'_>,
	user: UserId,
	method: Method,
	version: Option<i64>,
) -> Result<String, ServerError> {
	let token = crypto::generate_token(32);
	let expires_at = OffsetDateTime::now_utc() + SESSION_TTL;
	let (ip, user_agent) = crate::audit::origin();
	let (made, suspended) = sqlx::query_as::<_, (bool, Option<bool>)>(
		"WITH who AS (
			UPDATE users SET last_sign_in_at = NOW()
			WHERE id = $2 AND suspended_at IS NULL AND ($7::bigint IS NULL OR password_version = $7)
			RETURNING id
		), made AS (
			INSERT INTO sessions (token_hash, user_id, expires_at, method, ip, user_agent)
			SELECT $1, id, $3, $4, $5, $6 FROM who RETURNING 1
		)
		SELECT EXISTS (SELECT 1 FROM made),
			(SELECT suspended_at IS NOT NULL FROM users WHERE id = $2)",
	)
	.bind(digest(&token))
	.bind(user.0)
	.bind(expires_at)
	.bind(method.as_str())
	.bind(ip)
	.bind(user_agent)
	.bind(version)
	.fetch_one(db)
	.await?;
	if !made {
		// A suspended account is told so (the password was right); otherwise the password
		// changed under a sign-in that had checked it.
		return Err(if suspended == Some(true) || version.is_none() {
			ServerError::AccountSuspended
		} else {
			ServerError::InvalidCredentials
		});
	}
	Ok(token)
}

/// One of a person's open sessions.
#[derive(Debug, Clone)]
pub struct Entry {
	pub id: i64,
	pub created_at: OffsetDateTime,
	pub method: String,
	pub ip: Option<String>,
	pub user_agent: Option<String>,
	/// The session the list is being read from.
	pub current: bool,
}

/// `user`'s unexpired sessions, newest first; `current` is the token making the request.
pub async fn list(
	db: impl PgExecutor<'_>,
	user: UserId,
	current: &str,
) -> Result<Vec<Entry>, sqlx::Error> {
	sqlx::query_as!(
		Entry,
		r#"
			SELECT id AS "id!", created_at, method, ip, user_agent,
				token_hash = $2 AS "current!"
			FROM sessions
			WHERE user_id = $1 AND expires_at > NOW()
			ORDER BY created_at DESC, id DESC
		"#,
		user.0,
		digest(current)
	)
	.fetch_all(db)
	.await
}

/// Ends one of `user`'s sessions; `false` when it is not theirs (or is already gone).
pub async fn revoke_id(
	db: impl PgExecutor<'_>,
	user: UserId,
	id: i64,
) -> Result<bool, sqlx::Error> {
	Ok(sqlx::query!(
		"DELETE FROM sessions WHERE id = $1 AND user_id = $2",
		id,
		user.0
	)
	.execute(db)
	.await?
	.rows_affected()
		> 0)
}

/// Ends every session of `user` except the one making the request; returns how many.
pub async fn revoke_others(
	db: impl PgExecutor<'_>,
	user: UserId,
	keep: &str,
) -> Result<u64, sqlx::Error> {
	Ok(sqlx::query!(
		"DELETE FROM sessions WHERE user_id = $1 AND token_hash <> $2",
		user.0,
		digest(keep)
	)
	.execute(db)
	.await?
	.rows_affected())
}

/// Returns the owner of an unexpired session, or `None` for unknown/expired tokens and for the
/// session of a suspended account: every web, API, WebSocket and SSE request resolves its
/// session here, so a suspension ends them all at once.
pub async fn resolve(db: impl PgExecutor<'_>, token: &str) -> Result<Option<UserId>, sqlx::Error> {
	sqlx::query_scalar!(
		r#"
			SELECT s.user_id AS "user_id: UserId" FROM sessions s
			JOIN users u ON u.id = s.user_id
			WHERE s.token_hash = $1 AND s.expires_at > NOW() AND u.suspended_at IS NULL
		"#,
		digest(token)
	)
	.fetch_optional(db)
	.await
}

pub async fn revoke(db: impl PgExecutor<'_>, token: &str) -> Result<(), sqlx::Error> {
	sqlx::query!("DELETE FROM sessions WHERE token_hash = $1", digest(token))
		.execute(db)
		.await?;
	Ok(())
}

/// Ends every session and every half-done sign-in of `user`: what a changed password, a
/// suspension or a reset of second factors does.
pub async fn revoke_logins(tx: &mut sqlx::PgConnection, user: UserId) -> Result<(), sqlx::Error> {
	for sql in [
		"DELETE FROM sessions WHERE user_id = $1",
		"DELETE FROM auth_flows WHERE user_id = $1",
	] {
		sqlx::query(sql).bind(user).execute(&mut *tx).await?;
	}
	Ok(())
}

/// Deletes expired sessions and returns how many were removed.
pub async fn purge_expired(db: impl PgExecutor<'_>) -> Result<u64, sqlx::Error> {
	Ok(
		sqlx::query!("DELETE FROM sessions WHERE expires_at <= NOW()")
			.execute(db)
			.await?
			.rows_affected(),
	)
}

#[cfg(test)]
mod tests {
	use super::*;
	use sqlx::PgPool;

	async fn user(pool: &PgPool, id: i64) -> UserId {
		sqlx::query("INSERT INTO users (id, name, email, password_hash) VALUES ($1, 'U', $2, 'x')")
			.bind(id)
			.bind(format!("u{id}@test.dev"))
			.execute(pool)
			.await
			.unwrap();
		UserId(id)
	}

	#[sqlx::test(migrator = "crate::db::MIGRATOR")]
	async fn create_resolve_revoke(pool: PgPool) {
		let uid = user(&pool, 1).await;
		let token = create(&pool, uid).await.unwrap();
		assert_eq!(token.len(), 64);
		assert_eq!(resolve(&pool, &token).await.unwrap(), Some(uid));
		assert_eq!(resolve(&pool, "nope").await.unwrap(), None);

		revoke(&pool, &token).await.unwrap();
		assert_eq!(resolve(&pool, &token).await.unwrap(), None);
	}

	#[sqlx::test(migrator = "crate::db::MIGRATOR")]
	async fn expired_sessions_do_not_resolve_and_are_purged(pool: PgPool) {
		let uid = user(&pool, 1).await;
		let token = create(&pool, uid).await.unwrap();
		sqlx::query("UPDATE sessions SET expires_at = NOW() - INTERVAL '1 second'")
			.execute(&pool)
			.await
			.unwrap();

		assert_eq!(resolve(&pool, &token).await.unwrap(), None);
		assert_eq!(purge_expired(&pool).await.unwrap(), 1);
		assert_eq!(purge_expired(&pool).await.unwrap(), 0);
	}
}
