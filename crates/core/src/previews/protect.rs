//! Who may reach a preview: whoever may reach its source. A fork's preview runs code nobody
//! here wrote, which would read a reviewer's password from the `Authorization` header, so it
//! gets one user and password of its own in place of the application's.

use sqlx::PgConnection;

use crate::environments::clone::copy::copy_protection;
use crate::error::{AppResult, ServerError};
use crate::ids::{ApplicationId, PreviewId};
use crate::state::AppState;

/// The username of a fork preview's own login.
pub const PREVIEW_USER: &str = "preview";

/// Sets the access rules of `copy` to those `source` has now. `fork` replaces its users.
///
/// # Errors
/// Database, hashing or encryption failures.
pub async fn protect(
	s: &AppState,
	conn: &mut PgConnection,
	preview: PreviewId,
	(source, copy): (ApplicationId, ApplicationId),
	fork: bool,
) -> AppResult<()> {
	sqlx::query("DELETE FROM access_rules WHERE application_id = $1")
		.bind(copy)
		.execute(&mut *conn)
		.await?;
	sqlx::query("DELETE FROM access_users WHERE application_id = $1")
		.bind(copy)
		.execute(&mut *conn)
		.await?;
	copy_protection(&mut *conn, source, copy, !fork).await?;
	if !fork || crate::access_rules::user_count(&mut *conn, source).await? == 0 {
		return Ok(());
	}
	let password = password(s, conn, preview).await?;
	let hash = crate::access_rules::service::hash_password(&password).await?;
	crate::access_rules::upsert_user(&mut *conn, copy, PREVIEW_USER, &hash).await?;
	Ok(())
}

/// The preview's password, made the first time one is needed.
async fn password(s: &AppState, conn: &mut PgConnection, id: PreviewId) -> AppResult<String> {
	let failed = |what: &str| {
		tracing::error!(preview = id.0, "preview password: {what}");
		ServerError::Internal
	};
	let sealed: Option<Vec<u8>> = sqlx::query_scalar("SELECT password FROM previews WHERE id = $1")
		.bind(id)
		.fetch_one(&mut *conn)
		.await?;
	if let Some(sealed) = sealed {
		return s
			.secrets
			.decrypt(&sealed)
			.map_err(|_| failed("cannot be read"));
	}
	let password = crypto::generate_token(24);
	let sealed = s
		.secrets
		.encrypt(&password)
		.map_err(|_| failed("cannot be sealed"))?;
	sqlx::query("UPDATE previews SET password = $2 WHERE id = $1")
		.bind(id)
		.bind(sealed)
		.execute(conn)
		.await?;
	Ok(password)
}

/// [`protect`] before a deploy of `app`, when it is a preview's: a user removed from the
/// source is removed from the preview too.
///
/// # Errors
/// As [`protect`].
pub async fn protect_again(s: &AppState, app: ApplicationId) -> AppResult<()> {
	let preview: Option<(PreviewId, ApplicationId, bool)> = sqlx::query_as(
		"SELECT id, application_id, from_fork FROM previews WHERE preview_application_id = $1",
	)
	.bind(app)
	.fetch_optional(&s.db)
	.await?;
	let Some((id, source, fork)) = preview else {
		return Ok(());
	};
	let mut tx = s.db.begin().await?;
	protect(s, &mut tx, id, (source, app), fork).await?;
	tx.commit().await?;
	Ok(())
}
