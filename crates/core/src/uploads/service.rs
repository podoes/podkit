//! Taking an upload: checks, the bounded read, the deployment.

use std::fmt::Write as _;
use std::io;
use std::pin::pin;
use std::time::Duration;

use axum::body::Body;
use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tokio::io::AsyncWriteExt;

use super::store;
use super::{AT_ONCE, MAX_MAX_MB, PER_HOUR};
use crate::applications::{Application, SourceKind};
use crate::audit::{self, Diff, Target};
use crate::auth::permission::{Action, Resource, authorize};
use crate::deployments::{self, Deployment};
use crate::error::{AppResult, ServerError};
use crate::ids::{ApplicationId, ProjectId, TeamId, UserId};
use crate::quotas::service::{Need, is_instance_admin};
use crate::quotas::{QuotaKind, service as quotas};
use crate::state::AppState;

/// An upload that sends nothing for this long is given up.
const STALL: Duration = Duration::from_secs(60);
/// And one that is not done after this long, however it trickles in.
const DEADLINE: Duration = Duration::from_mins(30);

pub(super) fn hex(bytes: &[u8]) -> String {
	bytes.iter().fold(String::new(), |mut out, b| {
		let _ = write!(out, "{b:02x}");
		out
	})
}

/// An archive read to the end, in a temporary file.
struct Received {
	file: tempfile::NamedTempFile,
	sha256: String,
	size: i64,
}

/// A started upload, for the rate limit. Dropping it ends it.
struct Attempt {
	db: PgPool,
	id: i64,
}

impl Attempt {
	async fn begin(db: &PgPool, team: TeamId) -> AppResult<Self> {
		let mut tx = db.begin().await?;
		sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('upload_attempts', $1))")
			.bind(team.0)
			.execute(&mut *tx)
			.await?;
		let (hour, now, oldest): (i64, i64, Option<i64>) = sqlx::query_as(
			"SELECT COUNT(*), COUNT(*) FILTER (WHERE expires_at > NOW()),
				EXTRACT(EPOCH FROM (MIN(started_at) + INTERVAL '1 hour' - NOW()))::BIGINT
			FROM upload_attempts WHERE team_id = $1 AND started_at > NOW() - INTERVAL '1 hour'",
		)
		.bind(team.0)
		.fetch_one(&mut *tx)
		.await?;
		if hour >= PER_HOUR {
			return Err(ServerError::TooManyAttempts {
				retry_after: oldest.and_then(|s| u64::try_from(s).ok()).unwrap_or(60),
			});
		}
		if now >= AT_ONCE {
			return Err(ServerError::Conflict(format!(
				"this team is uploading {now} directories already: try again when one is done"
			)));
		}
		let id = sqlx::query_scalar(
			"INSERT INTO upload_attempts (team_id, expires_at)
			VALUES ($1, NOW() + make_interval(secs => $2)) RETURNING id",
		)
		.bind(team.0)
		.bind((DEADLINE + STALL).as_secs_f64())
		.fetch_one(&mut *tx)
		.await?;
		tx.commit().await?;
		Ok(Self { db: db.clone(), id })
	}
}

impl Drop for Attempt {
	fn drop(&mut self) {
		let (db, id) = (self.db.clone(), self.id);
		if let Ok(runtime) = tokio::runtime::Handle::try_current() {
			runtime.spawn(async move {
				if let Err(e) =
					sqlx::query("UPDATE upload_attempts SET expires_at = NOW() WHERE id = $1")
						.bind(id)
						.execute(&db)
						.await
				{
					tracing::warn!("cannot end an upload attempt: {e}");
				}
			});
		}
	}
}

fn disk(e: &io::Error) -> ServerError {
	tracing::error!("cannot write an upload: {e}");
	ServerError::Internal
}

fn too_large(max_mb: i64) -> ServerError {
	ServerError::PayloadTooLarge(format!(
		"the archive is larger than {max_mb} MB, the largest this podkit takes"
	))
}

/// Streams `body` to a temporary file, refusing it as soon as it is past `max_mb`. No database
/// connection is held meanwhile.
async fn receive(state: &AppState, body: Body, max_mb: i64) -> AppResult<Received> {
	let dir = store::dir(state);
	tokio::fs::create_dir_all(&dir)
		.await
		.map_err(|e| disk(&e))?;
	let file = tempfile::Builder::new()
		.prefix(".tmp-")
		.tempfile_in(&dir)
		.map_err(|e| disk(&e))?;
	let mut out = tokio::fs::File::from_std(file.reopen().map_err(|e| disk(&e))?);
	let max = u64::try_from(max_mb).unwrap_or(0).saturating_mul(1 << 20);
	let mut size = 0u64;
	let mut hash = Sha256::new();
	let mut magic: Vec<u8> = Vec::with_capacity(2);
	let mut chunks = pin!(crate::bundle::import::bounded(body, STALL, DEADLINE));
	while let Some(chunk) = chunks.next().await {
		let chunk =
			chunk.map_err(|e| ServerError::Validation(format!("the upload broke off: {e}")))?;
		size += chunk.len() as u64;
		if size > max {
			return Err(too_large(max_mb));
		}
		magic.extend(chunk.iter().take(2 - magic.len()));
		hash.update(&chunk);
		out.write_all(&chunk).await.map_err(|e| disk(&e))?;
	}
	if magic != [0x1f, 0x8b] {
		return Err(ServerError::Validation(
			"the upload is not a gzipped tar archive".to_owned(),
		));
	}
	out.sync_all().await.map_err(|e| disk(&e))?;
	Ok(Received {
		file,
		sha256: hex(&hash.finalize()),
		size: i64::try_from(size).unwrap_or(i64::MAX),
	})
}

/// What is checked before a byte of the body is read.
async fn ready(
	state: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
) -> AppResult<Application> {
	authorize(&state.db, user, team, Action::Create, Resource::Deployment).await?;
	let app = crate::scope::application(&state.db, team, project, app).await?;
	if app.source_kind != SourceKind::Upload {
		return Err(ServerError::Validation(format!(
			"{} deploys from {}: `podkit up` only deploys applications made by `podkit up`",
			app.slug,
			match app.source_kind {
				SourceKind::Git => "a git repository",
				_ => "an image",
			}
		)));
	}
	crate::moves::ensure_not_moving(&state.db, &app).await?;
	crate::policies::service::check_application(&state.db, team, app.id).await?;
	quotas::check_deploy_app(state, &app, "application", true).await?;
	quotas::check_builds(state, &app).await?;
	Ok(app)
}

/// Takes the archive in `body` for `app`, keeps it and queues its deploy. `declared` is the
/// request's `Content-Length`. Needs `create deployment`.
///
/// # Errors
/// The application takes no upload, the team is at its rate or a quota, the archive is too
/// large or not gzip, or the deploy cannot be queued.
pub async fn upload(
	state: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
	(body, declared): (Body, Option<u64>),
) -> AppResult<Deployment> {
	let app = ready(state, user, team, project, app).await?;
	let max_mb = store::max_mb(&state.db).await?;
	if declared.is_some_and(|n| n > u64::try_from(max_mb).unwrap_or(0).saturating_mul(1 << 20)) {
		return Err(too_large(max_mb));
	}
	let attempt = Attempt::begin(&state.db, team).await?;
	let received = receive(state, body, max_mb).await?;
	drop(attempt);
	let mb = received.size.div_euclid(1 << 20) + 1;
	quotas::check_reserved(state, team, &[Need::of(QuotaKind::DiskMb, mb)]).await?;
	let (sha256, size) = (received.sha256, received.size);
	let id = store::keep(state, app.id, user, received.file, (&sha256, size)).await?;
	let deployment = deployments::queue_upload(state, &app, user, id).await?;
	store::prune(state, app.id).await?;
	audit::log(
		&state.db,
		user,
		team,
		"deploy.upload",
		Target::new("application", app.id)
			.named(&app.slug)
			.in_project(project),
		Diff::new()
			.set("deployment_id", deployment.id.0)
			.set("size_bytes", size)
			.set("digest", sha256),
	)
	.await;
	Ok(deployment)
}

/// Sets the largest archive this podkit takes. The instance administrator's.
///
/// # Errors
/// Anyone else, or a size outside 1 to [`MAX_MAX_MB`].
pub async fn set_max_mb(state: &AppState, user: UserId, mb: i64) -> AppResult<()> {
	if !is_instance_admin(&state.db, user).await? {
		return Err(ServerError::Forbidden);
	}
	if !(1..=MAX_MAX_MB).contains(&mb) {
		return Err(ServerError::Validation(format!(
			"the upload limit is from 1 to {MAX_MAX_MB} MB"
		)));
	}
	sqlx::query(
		"INSERT INTO instance_settings (key, value) VALUES ('upload.max_mb', $1)
		ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = NOW()",
	)
	.bind(mb.to_string())
	.execute(&state.db)
	.await?;
	Ok(())
}
