//! The archive files and their rows.

use std::path::PathBuf;
use std::time::Duration;

use sqlx::{PgConnection, PgPool};
use time::OffsetDateTime;

use super::KEPT;
use crate::error::{AppResult, ServerError};
use crate::ids::{ApplicationId, DeploymentId, UserId};
use crate::state::AppState;

/// Files younger than this are never swept: an upload may be between its file and its row.
const SWEEP_AGE: Duration = Duration::from_secs(3600);

/// An uploaded archive.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Upload {
	pub id: i64,
	pub sha256: String,
	pub size_bytes: i64,
	/// The name of who uploaded it, while that account exists.
	pub uploaded_by: Option<String>,
	pub created_at: OffsetDateTime,
}

macro_rules! upload_query {
	($tail:literal) => {
		concat!(
			"SELECT u.id, u.sha256, u.size_bytes, p.name AS uploaded_by, u.created_at
			FROM app_uploads u LEFT JOIN users p ON p.id = u.uploaded_by ",
			$tail
		)
	};
}

/// The newest upload of `app`.
pub async fn latest(
	db: impl sqlx::PgExecutor<'_>,
	app: ApplicationId,
) -> Result<Option<Upload>, sqlx::Error> {
	sqlx::query_as(upload_query!(
		"WHERE u.application_id = $1 ORDER BY u.id DESC LIMIT 1"
	))
	.bind(app.0)
	.fetch_optional(db)
	.await
}

/// The archive `deployment` builds, if it is still kept.
pub async fn of_deployment(
	db: impl sqlx::PgExecutor<'_>,
	deployment: DeploymentId,
) -> Result<Option<Upload>, sqlx::Error> {
	sqlx::query_as(upload_query!(
		"JOIN deployments d ON d.upload_id = u.id WHERE d.id = $1"
	))
	.bind(deployment.0)
	.fetch_optional(db)
	.await
}

/// Whether `app` is deployed by `podkit up` and nothing was uploaded for it yet.
pub(crate) async fn awaits_upload(
	db: impl sqlx::PgExecutor<'_>,
	app: ApplicationId,
) -> Result<bool, sqlx::Error> {
	sqlx::query_scalar(
		"SELECT EXISTS (SELECT 1 FROM applications a WHERE a.id = $1 AND a.source_kind = 'upload'
			AND NOT EXISTS (SELECT 1 FROM app_uploads u WHERE u.application_id = a.id))",
	)
	.bind(app.0)
	.fetch_one(db)
	.await
}

/// Which archive a new deployment of an upload application is about.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Archive {
	/// The newest one.
	Newest,
	/// The one an earlier deployment of the application built.
	Of(DeploymentId),
	/// The one just uploaded.
	Uploaded(i64),
}

/// Names the archive on the new deployment `id`, in its transaction. With `builds`, there must
/// be one.
///
/// # Errors
/// [`ServerError::Validation`] when there is nothing to build.
pub(crate) async fn attach(
	db: &mut PgConnection,
	app: ApplicationId,
	id: DeploymentId,
	archive: Archive,
	builds: bool,
) -> AppResult<()> {
	let mut upload = match archive {
		Archive::Uploaded(upload) => Some(upload),
		Archive::Newest => None,
		Archive::Of(from) => sqlx::query_scalar::<_, Option<i64>>(
			"SELECT upload_id FROM deployments WHERE id = $1 AND application_id = $2",
		)
		.bind(from.0)
		.bind(app.0)
		.fetch_optional(&mut *db)
		.await?
		.flatten(),
	};
	if upload.is_none() && (builds || matches!(archive, Archive::Newest)) {
		upload = latest(&mut *db, app).await?.map(|u| u.id);
	}
	if upload.is_none() && builds {
		return Err(ServerError::Validation(
			"Nothing is uploaded for this application yet: run `podkit up` in its directory."
				.to_owned(),
		));
	}
	sqlx::query("UPDATE deployments SET upload_id = $2 WHERE id = $1")
		.bind(id.0)
		.bind(upload)
		.execute(db)
		.await?;
	Ok(())
}

/// Gives a clone of an application the newest archive of the original.
pub(crate) async fn copy_latest(
	db: &mut PgConnection,
	from: ApplicationId,
	to: ApplicationId,
) -> Result<(), sqlx::Error> {
	sqlx::query(
		"INSERT INTO app_uploads (application_id, sha256, size_bytes, uploaded_by, created_at)
		SELECT $2, sha256, size_bytes, uploaded_by, created_at FROM app_uploads
		WHERE application_id = $1 ORDER BY id DESC LIMIT 1",
	)
	.bind(from.0)
	.bind(to.0)
	.execute(db)
	.await?;
	Ok(())
}

pub(crate) fn dir(state: &AppState) -> PathBuf {
	state.config.data_dir.join("uploads")
}

pub(crate) fn file(state: &AppState, sha256: &str) -> PathBuf {
	dir(state).join(format!("{sha256}.tar.gz"))
}

/// Held by whoever adds or removes an archive file, to the end of its transaction, so a file
/// is never removed between another upload of the same bytes and its row.
async fn lock(db: &mut PgConnection) -> Result<(), sqlx::Error> {
	sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('app_uploads', 0))")
		.execute(db)
		.await
		.map(drop)
}

/// Moves the received file into place and records it.
pub(crate) async fn keep(
	state: &AppState,
	app: ApplicationId,
	by: UserId,
	received: tempfile::NamedTempFile,
	(sha256, size): (&str, i64),
) -> AppResult<i64> {
	let mut tx = state.db.begin().await?;
	lock(&mut tx).await?;
	received.persist(file(state, sha256)).map_err(|e| {
		tracing::error!("cannot keep an uploaded archive: {e}");
		ServerError::Internal
	})?;
	let id = sqlx::query_scalar(
		"INSERT INTO app_uploads (application_id, sha256, size_bytes, uploaded_by)
		VALUES ($1, $2, $3, $4) RETURNING id",
	)
	.bind(app.0)
	.bind(sha256)
	.bind(size)
	.bind(by.0)
	.fetch_one(&mut *tx)
	.await?;
	tx.commit().await?;
	Ok(id)
}

/// Removes the files of `digests` that no row names any more.
async fn remove_unused(state: &AppState, digests: &[String]) -> Result<(), sqlx::Error> {
	let mut tx = state.db.begin().await?;
	lock(&mut tx).await?;
	for sha256 in digests {
		let used: bool =
			sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM app_uploads WHERE sha256 = $1)")
				.bind(sha256)
				.fetch_one(&mut *tx)
				.await?;
		if !used
			&& let Err(e) = tokio::fs::remove_file(file(state, sha256)).await
			&& e.kind() != std::io::ErrorKind::NotFound
		{
			tracing::warn!("cannot remove an old upload: {e}");
		}
	}
	tx.commit().await
}

/// Forgets the archives of `app` that none of its last [`KEPT`] deployments, its running one or
/// the next deploy needs, and removes their files.
pub(crate) async fn prune(state: &AppState, app: ApplicationId) -> Result<(), sqlx::Error> {
	let gone: Vec<String> = sqlx::query_scalar(
		"DELETE FROM app_uploads WHERE application_id = $1
		AND id <> (SELECT MAX(id) FROM app_uploads WHERE application_id = $1)
		AND id NOT IN (
			SELECT upload_id FROM deployments WHERE application_id = $1 AND upload_id IS NOT NULL
			ORDER BY id DESC LIMIT $2
		)
		AND id NOT IN (
			SELECT upload_id FROM deployments
			WHERE application_id = $1 AND upload_id IS NOT NULL AND status = 'running'
		)
		RETURNING sha256",
	)
	.bind(app.0)
	.bind(KEPT)
	.fetch_all(&state.db)
	.await?;
	if gone.is_empty() {
		return Ok(());
	}
	remove_unused(state, &gone).await
}

/// Removes what deleted applications and interrupted uploads left, and old rate-limit rows.
pub async fn sweep(state: &AppState) {
	if let Err(e) = sqlx::query(
		"DELETE FROM upload_attempts
		WHERE started_at < NOW() - INTERVAL '1 hour' AND expires_at < NOW()",
	)
	.execute(&state.db)
	.await
	{
		tracing::warn!("cannot forget old uploads attempts: {e}");
	}
	let Ok(mut entries) = tokio::fs::read_dir(dir(state)).await else {
		return;
	};
	let mut digests = Vec::new();
	while let Ok(Some(entry)) = entries.next_entry().await {
		let old = entry
			.metadata()
			.await
			.and_then(|m| m.modified())
			.is_ok_and(|t| t.elapsed().is_ok_and(|age| age > SWEEP_AGE));
		if !old {
			continue;
		}
		let name = entry.file_name();
		match name.to_string_lossy().strip_suffix(".tar.gz") {
			Some(sha256) => digests.push(sha256.to_owned()),
			// A half-received file of a process that died.
			None => {
				if let Err(e) = tokio::fs::remove_file(entry.path()).await {
					tracing::warn!("cannot remove a partial upload: {e}");
				}
			}
		}
	}
	if let Err(e) = remove_unused(state, &digests).await {
		tracing::warn!("cannot sweep the uploads: {e}");
	}
}

/// The largest archive accepted, in MB.
pub async fn max_mb(db: &PgPool) -> Result<i64, sqlx::Error> {
	Ok(sqlx::query_scalar::<_, String>(
		"SELECT value FROM instance_settings WHERE key = 'upload.max_mb'",
	)
	.fetch_optional(db)
	.await?
	.and_then(|v| v.parse().ok())
	.unwrap_or(super::DEFAULT_MAX_MB))
}
