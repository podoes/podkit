//! Changing a password, and resetting a forgotten one by email.
//!
//! **Change.** A signed-in person sends the current password and a new one (and a code from
//! their authenticator app or a recovery code when the account has a second factor). The
//! current password is counted by the sign-in throttle like a wrong sign-in, so a stolen
//! session cannot be used to guess it. A change ends every other session of the account and
//! keeps the one that made it.
//!
//! **Reset.** Somebody who has lost the password asks for a link by email. The request answers
//! the same for an address that has an account and one that has not (and does its work after
//! the answer, so the timing says nothing either); only the inbox of the address learns the
//! difference. The link carries 32 random bytes; only their SHA-256 is stored
//! (`password_resets`, migration 0117). It works once, lasts [`RESET_TTL`], at most
//! [`RESETS_PER_HOUR`] are sent per account per hour and the requests from one address are
//! throttled ([`crate::throttle::Who::reset`]). It is built from `PUBLIC_URL`, never from the
//! request's `Host`.
//!
//! What a reset does, because an emailed link proves only that somebody reads the inbox:
//!
//! - It sets the password. It signs nobody in.
//! - It ends **every session** of the account, the one that asked included, and any
//!   half-finished sign-in step.
//! - It leaves **second factors** (authenticator app, passkeys, recovery codes) exactly as
//!   they are, so the next sign-in still asks for one: whoever holds only the inbox cannot get
//!   in. A person who lost the factor too uses a recovery code or an administrator.
//! - It leaves **API tokens** alone. They are not made from the password, scripts depend on
//!   them, and the owner revokes them one by one under Account, Tokens.
//! - It lifts a sign-in lockout of the account, since the owner of the inbox has shown who
//!   they are.
//!
//! An account made by an identity provider has no password a person knows (`has_password` is
//! false): it cannot change or reset one, and a reset request for it sends nothing. Giving it
//! a password would add a way in that the provider's administrator cannot switch off.
//!
//! The mail goes through the instance's relay (`SMTP_*`), not a team's: a team's administrator
//! chooses where a team's mail goes, and must not be able to read a member's reset link.

use sha2::{Digest, Sha256};
use time::{Duration, OffsetDateTime};
use zeroize::Zeroizing;

use super::{record_everywhere, service, session};
use crate::audit::{Diff, Target};
use crate::error::{AppResult, ServerError};
use crate::ids::UserId;
use crate::state::AppState;
use crate::throttle::{self, Who};
use crate::two_factor::service as tf;

/// How long a reset link works.
pub const RESET_TTL: Duration = Duration::minutes(30);
/// Reset emails one account is sent per hour; a request past it sends nothing, and says
/// nothing.
pub const RESETS_PER_HOUR: i64 = 3;
/// Random bytes in a reset token.
const TOKEN_BYTES: usize = 32;

const NO_PASSWORD: &str = "This account signs in through an identity provider and has no podkit password. Change it there.";
const BAD_LINK: &str = "This reset link is not valid any more. Ask for a new one.";

fn digest(token: &str) -> Vec<u8> {
	Sha256::digest(token.as_bytes()).to_vec()
}

fn hashing_failed(e: &anyhow::Error) -> ServerError {
	tracing::error!(error = %format!("{e:#}"), "password hashing failed");
	ServerError::Internal
}

/// The path a reset link opens, on this site.
pub fn path(token: &str) -> String {
	format!("/login/reset/{token}")
}

/// Whether this instance can email a reset link at all: it has a relay and knows its own
/// address. The sign-in page offers "Forgot password?" only then.
pub fn reset_available(s: &AppState) -> bool {
	s.config.smtp.is_some() && s.config.public_url.is_some()
}

/// What a person types to change their password.
#[derive(Debug, Clone, Copy)]
pub struct Change<'a> {
	pub current: &'a str,
	pub new: &'a str,
	/// An authenticator app code or a recovery code; needed when the account has a second
	/// factor.
	pub code: Option<&'a str>,
}

/// Sets a new password for `user`, who proved the current one (and the second factor, when
/// they have one), and ends every session except `keep`, the token of the request. Returns how
/// many sessions it ended.
///
/// # Errors
/// `Validation` for a wrong current password or code, a short new password, or an account
/// with no podkit password; `TwoFactorCodeRequired` when a code is needed and none came;
/// `TooManyAttempts` while the account is waiting.
pub async fn change(s: &AppState, user: UserId, keep: &str, form: Change<'_>) -> AppResult<u64> {
	if !tf::has_password(&s.db, user).await? {
		return Err(ServerError::Validation(NO_PASSWORD.to_owned()));
	}
	service::check_password(form.new)?;
	tf::confirm_password(&s.db, user, form.current).await?;
	if tf::enrolled(&s.db, user).await? {
		let code = form
			.code
			.map(str::trim)
			.filter(|c| !c.is_empty())
			.ok_or(ServerError::TwoFactorCodeRequired)?;
		let attempt = throttle::begin(&s.db, Who::User(user)).await?;
		let right = tf::check_code(s, user, code).await?;
		attempt.finish(right).await;
		if !right {
			return Err(ServerError::Validation(
				"That code is not right.".to_owned(),
			));
		}
	}
	let hash = crypto::hash(Zeroizing::new(form.new.to_owned()))
		.await
		.map_err(|e| hashing_failed(&e))?;
	let mut tx = s.db.begin().await?;
	sqlx::query("UPDATE users SET password_hash = $2 WHERE id = $1")
		.bind(user.0)
		.bind(&hash)
		.execute(&mut *tx)
		.await?;
	let ended = session::revoke_others(&mut *tx, user, keep).await?;
	tx.commit().await?;
	record_everywhere(
		&s.db,
		user,
		"password.change",
		Target::none("user").named("password"),
		Diff::new().set("sessions_ended", ended),
	)
	.await;
	Ok(ended)
}

/// Starts a reset for whoever uses `email`: books the request against the caller's address
/// and hands the rest to a background task, so the answer (and its timing) is the same
/// whether or not an account exists.
///
/// # Errors
/// `Validation` when the instance cannot send email (a fact about the instance, not about
/// the address), `TooManyAttempts` past the per-address limit.
pub async fn request_reset(s: &AppState, email: &str) -> AppResult<()> {
	if !reset_available(s) {
		return Err(ServerError::Validation(
			"This instance cannot send email, so a password cannot be reset here. Whoever runs it turns that on with SMTP_HOST."
				.to_owned(),
		));
	}
	// Booked and never given back, like a registration.
	let _booked = throttle::begin(&s.db, Who::reset()).await?;
	let (s, email) = (s.clone(), email.to_owned());
	tokio::spawn(async move {
		if let Err(e) = issue(&s, &email).await {
			tracing::warn!(error = %e, "a password reset request failed");
		}
	});
	Ok(())
}

/// The relay in the form [`crate::notifications::send::send_mail`] takes.
fn relay(s: &AppState) -> AppResult<Option<crate::notifications::settings::Smtp>> {
	let Some(smtp) = &s.config.smtp else {
		return Ok(None);
	};
	let password = smtp
		.password
		.as_deref()
		.map(|p| s.secrets.encrypt(p))
		.transpose()
		.map_err(|e| {
			tracing::error!(error = %e, "cannot seal the SMTP password");
			ServerError::Internal
		})?;
	Ok(Some(crate::notifications::settings::Smtp {
		host: smtp.host.clone(),
		port: i32::from(smtp.port),
		security: smtp.security.as_str().to_owned(),
		username: smtp.username.clone(),
		password,
		from_addr: smtp.from.clone(),
	}))
}

/// The subject and body of a reset email.
pub fn email_text(link: &str, expires: OffsetDateTime) -> (String, String) {
	let subject = "Reset your podkit password".to_owned();
	let body = format!(
		"Somebody asked to reset the password of the podkit account for this address.\n\n\
		To choose a new password, open this link:\n\n{link}\n\n\
		It works once and expires on {} {:02}:{:02} UTC. If you did not ask for this, ignore \
		this email: your password stays as it is.\n",
		expires.date(),
		expires.hour(),
		expires.minute(),
	);
	(subject, body)
}

/// Makes a link for the account that uses `email` and mails it. Quietly does nothing for an
/// address with no account, an account with no podkit password, a suspended one, or one that
/// has had [`RESETS_PER_HOUR`] mails in the last hour. Returns whether a mail went out.
pub(crate) async fn issue(s: &AppState, email: &str) -> AppResult<bool> {
	let Some(smtp) = relay(s)? else {
		return Ok(false);
	};
	let Some(base) = s.config.public_url.as_deref() else {
		return Ok(false);
	};
	let email = super::normalize_email_lenient(email.trim());
	let Some((user, address)) = sqlx::query_as::<_, (i64, String)>(
		"SELECT id, email FROM users WHERE email = $1 AND has_password AND suspended_at IS NULL",
	)
	.bind(&email)
	.fetch_optional(&s.db)
	.await?
	else {
		return Ok(false);
	};
	let recent = sqlx::query_scalar::<_, i64>(
		"SELECT COUNT(*) FROM password_resets
		WHERE user_id = $1 AND created_at > NOW() - INTERVAL '1 hour'",
	)
	.bind(user)
	.fetch_one(&s.db)
	.await?;
	if recent >= RESETS_PER_HOUR {
		return Ok(false);
	}
	let token = crypto::generate_token(TOKEN_BYTES);
	let expires = OffsetDateTime::now_utc() + RESET_TTL;
	sqlx::query(
		"INSERT INTO password_resets (token_hash, user_id, expires_at) VALUES ($1, $2, $3)",
	)
	.bind(digest(&token))
	.bind(user)
	.bind(expires)
	.execute(&s.db)
	.await?;
	let (subject, body) = email_text(&format!("{base}{}", path(&token)), expires);
	match crate::notifications::send::send_mail(s, &smtp, &address, &subject, body).await {
		Ok(()) => Ok(true),
		Err(reason) => {
			// The reason can name the relay's answer; it goes to the log, not to the person.
			tracing::warn!(%reason, "a password reset email could not be sent");
			Ok(false)
		}
	}
}

/// Whether `token` is a reset link that still works. Nothing is used up.
pub async fn link_works(s: &AppState, token: &str) -> AppResult<bool> {
	if !crate::members::invites::well_formed(token) {
		return Ok(false);
	}
	Ok(sqlx::query_scalar::<_, bool>(
		"SELECT EXISTS (
			SELECT 1 FROM password_resets r JOIN users u ON u.id = r.user_id
			WHERE r.token_hash = $1 AND r.expires_at > NOW()
				AND u.has_password AND u.suspended_at IS NULL
		)",
	)
	.bind(digest(token))
	.fetch_one(&s.db)
	.await?)
}

/// Sets the password of the account a reset link was made for, ends all its sessions and
/// uses the link up (and every other link of the account). See the module docs for what it
/// leaves alone.
///
/// # Errors
/// `Validation` for a link that is unknown, used, expired or whose account can no longer
/// reset, and for a short password (the link is not used up then).
pub async fn reset(s: &AppState, token: &str, new: &str) -> AppResult<()> {
	service::check_password(new)?;
	// A guess at a token must not cost a password hash.
	if !link_works(s, token).await? {
		return Err(ServerError::Validation(BAD_LINK.to_owned()));
	}
	let hash = service::hash_signup_password(new).await?;
	let mut tx = s.db.begin().await?;
	let Some(user) = sqlx::query_scalar::<_, i64>(
		"DELETE FROM password_resets WHERE token_hash = $1 AND expires_at > NOW() RETURNING user_id",
	)
	.bind(digest(token))
	.fetch_optional(&mut *tx)
	.await?
	else {
		return Err(ServerError::Validation(BAD_LINK.to_owned()));
	};
	let set = sqlx::query(
		"UPDATE users SET password_hash = $2 WHERE id = $1 AND has_password AND suspended_at IS NULL",
	)
	.bind(user)
	.bind(&hash)
	.execute(&mut *tx)
	.await?
	.rows_affected();
	if set == 0 {
		return Err(ServerError::Validation(BAD_LINK.to_owned()));
	}
	sqlx::query("DELETE FROM password_resets WHERE user_id = $1")
		.bind(user)
		.execute(&mut *tx)
		.await?;
	sqlx::query("DELETE FROM sessions WHERE user_id = $1")
		.bind(user)
		.execute(&mut *tx)
		.await?;
	sqlx::query("DELETE FROM auth_flows WHERE user_id = $1")
		.bind(user)
		.execute(&mut *tx)
		.await?;
	tx.commit().await?;
	let user = UserId(user);
	throttle::clear_account(&s.db, user).await;
	record_everywhere(
		&s.db,
		user,
		"password.reset",
		Target::none("user").named("password"),
		Diff::new(),
	)
	.await;
	Ok(())
}

/// Deletes reset links that expired and returns how many.
pub async fn purge_expired(db: &sqlx::PgPool) -> Result<u64, sqlx::Error> {
	Ok(
		sqlx::query("DELETE FROM password_resets WHERE expires_at <= NOW()")
			.execute(db)
			.await?
			.rows_affected(),
	)
}

#[cfg(test)]
mod tests;
