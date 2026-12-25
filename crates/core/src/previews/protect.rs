//! Who may reach a preview: whoever may reach its source. A fork's preview runs code nobody
//! here wrote, which would read a reviewer's password from the `Authorization` header, so it
//! gets one user and password of its own in place of the application's.

use sqlx::PgConnection;

use crate::access_rules::{self, ForDeploy, Rules};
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
	if !fork || access_rules::user_count(&mut *conn, source).await? == 0 {
		// No login of its own: none is offered.
		sqlx::query("UPDATE previews SET password = NULL WHERE id = $1")
			.bind(preview)
			.execute(conn)
			.await?;
		return Ok(());
	}
	let password = password(s, conn, preview).await?;
	let hash = access_rules::service::hash_password(&password).await?;
	access_rules::upsert_user(&mut *conn, copy, PREVIEW_USER, &hash).await?;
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

/// The access rules a deploy of `app` is sent with: its own, or for a preview the ones
/// [`protect`] would write, read from the source and written nowhere until the deploy is
/// admitted.
///
/// # Errors
/// As [`protect`].
pub async fn access_of(s: &AppState, app: ApplicationId) -> AppResult<ForDeploy> {
	let Some((id, source, fork)) = preview_of(s, app).await? else {
		return Ok(access_rules::for_deploy(&s.db, app).await?);
	};
	// The columns `copy_protection` copies; redirects and headers name the source's hosts.
	let from = access_rules::rules(&s.db, source)
		.await?
		.unwrap_or_default();
	let rules = Rules {
		allow_cidrs: from.allow_cidrs,
		deny_cidrs: from.deny_cidrs,
		rate_average: from.rate_average,
		rate_burst: from.rate_burst,
		max_body_mb: from.max_body_mb,
		security_headers: from.security_headers,
		internal_only: from.internal_only,
		redirect_https: from.redirect_https,
		..Rules::default()
	};
	let users = if !fork {
		access_rules::user_entries(&s.db, source).await?
	} else if access_rules::user_count(&s.db, source).await? == 0 {
		Vec::new()
	} else {
		let password = password(s, &mut *s.db.acquire().await?, id).await?;
		let hash = access_rules::service::hash_password(&password).await?;
		vec![format!("{PREVIEW_USER}:{hash}")]
	};
	let raw = access_rules::raw_labels(&s.db, app).await?;
	Ok(ForDeploy {
		internal_only: rules.internal_only,
		rules: rules.to_wire(users, raw),
	})
}

/// The preview `app` is the application of: its id, its source and whether it is a fork's.
async fn preview_of(
	s: &AppState,
	app: ApplicationId,
) -> AppResult<Option<(PreviewId, ApplicationId, bool)>> {
	Ok(sqlx::query_as(
		"SELECT id, application_id, from_fork FROM previews WHERE preview_application_id = $1",
	)
	.bind(app)
	.fetch_optional(&s.db)
	.await?)
}

/// [`protect`] for an admitted deploy of `app`, when it is a preview's: a user removed from the
/// source is removed from the preview too.
///
/// # Errors
/// As [`protect`].
pub async fn protect_again(s: &AppState, app: ApplicationId) -> AppResult<()> {
	let Some((id, source, fork)) = preview_of(s, app).await? else {
		return Ok(());
	};
	let mut tx = s.db.begin().await?;
	protect(s, &mut tx, id, (source, app), fork).await?;
	tx.commit().await?;
	Ok(())
}
