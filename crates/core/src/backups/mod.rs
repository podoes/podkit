//! Database backups: per-team S3-compatible targets, the `backups` rows, and
//! the Backup and Restore jobs that move dumps between a server's agent and
//! the target bucket.

pub mod coverage;
pub mod drills;
pub mod pitr;
mod routes;
pub mod s3;
pub mod schedule;
pub mod service;
pub mod targets;

use axum::http::Method;
use crypto::age::{AgeError, SecretBox};
use futures_util::StreamExt;
use proto::{CountRequest, DumpRequest, Event, RestoreRequest, Stream as LogStream, UploadRequest};
use serde::Serialize;
use sqlx::{PgExecutor, PgPool};
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;
use tracing::warn;
use zeroize::Zeroizing;

use crate::agents::{AgentClient, EventStream, FleetError};
use crate::databases::{self, Database};
use crate::error::ServerError;
use crate::ids::{BackupId, BackupTargetId, DatabaseId, ProjectId, ServerId, TeamId, UserId};
use crate::jobs::{self, Job, JobFailure, JobKind, LockKey, define_db_failure, failed};
use crate::logs::JobLog;
use crate::scope;
use crate::state::AppState;

pub use routes::router;
pub use schedule::{next_run, parse_schedule};

const LOST_CONNECTION: &str = "lost connection to server agent";

/// An S3-compatible bucket a team's databases are backed up to.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct BackupTarget {
	pub id: BackupTargetId,
	pub team_id: TeamId,
	pub name: String,
	pub endpoint: String,
	pub region: String,
	pub bucket: String,
	pub path_style: bool,
	/// Key prefix inside the bucket; empty or any `a/b` form.
	pub prefix: String,
	pub access_key_id: String,
	/// age-encrypted secret access key.
	pub secret_access_key: Vec<u8>,
	pub created_at: OffsetDateTime,
}

/// Lifecycle state of one backup attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[sqlx(type_name = "varchar", rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
pub enum BackupStatus {
	Queued,
	Running,
	Succeeded,
	Failed,
}

/// Row from the `backups` table: one dump of one database.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Backup {
	pub id: BackupId,
	pub database_id: DatabaseId,
	/// `None` once the target was deleted; the object is then unreachable.
	pub target_id: Option<BackupTargetId>,
	pub status: BackupStatus,
	pub object_key: Option<String>,
	pub size_bytes: Option<i64>,
	pub sha256: Option<String>,
	pub error: Option<String>,
	/// `None` for scheduled backups.
	pub triggered_by: Option<UserId>,
	pub created_at: OffsetDateTime,
	pub finished_at: Option<OffsetDateTime>,
}

/// `{prefix}{team}/databases/{database}/{backup}.{ext}`, where a non-empty
/// prefix gets a trailing `/`.
fn object_key(
	prefix: &str,
	team: TeamId,
	database: DatabaseId,
	backup: BackupId,
	ext: &str,
) -> String {
	let sep = if prefix.is_empty() || prefix.ends_with('/') {
		""
	} else {
		"/"
	};
	format!("{prefix}{sep}{team}/databases/{database}/{backup}.{ext}")
}

/// Inserts a `queued` backup.
pub async fn insert(
	db: impl PgExecutor<'_>,
	database: DatabaseId,
	target: BackupTargetId,
	triggered_by: Option<UserId>,
) -> Result<Backup, sqlx::Error> {
	sqlx::query_as!(
		Backup,
		r#"
			INSERT INTO backups (id, database_id, target_id, triggered_by)
			VALUES ($1, $2, $3, $4)
			RETURNING
				id AS "id!: BackupId", database_id AS "database_id!: DatabaseId",
				target_id AS "target_id: BackupTargetId", status AS "status!: BackupStatus",
				object_key, size_bytes, sha256, error,
				triggered_by AS "triggered_by: UserId", created_at AS "created_at!", finished_at
		"#,
		BackupId::generate() as BackupId,
		database as DatabaseId,
		target as BackupTargetId,
		triggered_by as Option<UserId>,
	)
	.fetch_one(db)
	.await
}

/// Inserts a queued backup of `database` and enqueues its Backup job. The
/// single entry point for the manual route and the scheduler.
///
/// # Errors
/// A database error; a backup whose job could not be enqueued is marked
/// `failed` first.
pub async fn queue(
	state: &AppState,
	database: DatabaseId,
	server: ServerId,
	target: BackupTargetId,
	triggered_by: Option<UserId>,
) -> Result<Backup, ServerError> {
	let backup = insert(&state.db, database, target, triggered_by).await?;
	if let Err(e) = jobs::enqueue(
		state,
		JobKind::Backup,
		server,
		backup.id.0,
		LockKey::Database(database),
	)
	.await
	{
		if let Err(mark) = mark_failed(&state.db, backup.id, "failed to queue backup job").await {
			warn!(
				backup = backup.id.0,
				"failed to mark unqueued backup failed: {mark}"
			);
		}
		return Err(e.into());
	}
	Ok(backup)
}

/// Looks up a backup by id alone, with no team check. Only for jobs.
pub async fn find_by_id(
	db: impl PgExecutor<'_>,
	id: BackupId,
) -> Result<Option<Backup>, sqlx::Error> {
	sqlx::query_as!(
		Backup,
		r#"
			SELECT
				id AS "id!: BackupId", database_id AS "database_id!: DatabaseId",
				target_id AS "target_id: BackupTargetId", status AS "status!: BackupStatus",
				object_key, size_bytes, sha256, error,
				triggered_by AS "triggered_by: UserId", created_at, finished_at
			FROM backups WHERE id = $1
		"#,
		id as BackupId,
	)
	.fetch_optional(db)
	.await
}

/// Looks up a backup scoped to its database, so a backup id of another
/// database never resolves.
pub async fn find(
	db: impl PgExecutor<'_>,
	database: DatabaseId,
	id: BackupId,
) -> Result<Option<Backup>, sqlx::Error> {
	sqlx::query_as!(
		Backup,
		r#"
			SELECT
				id AS "id!: BackupId", database_id AS "database_id!: DatabaseId",
				target_id AS "target_id: BackupTargetId", status AS "status!: BackupStatus",
				object_key, size_bytes, sha256, error,
				triggered_by AS "triggered_by: UserId", created_at, finished_at
			FROM backups WHERE id = $2 AND database_id = $1
		"#,
		database as DatabaseId,
		id as BackupId,
	)
	.fetch_optional(db)
	.await
}

/// Lists a database's backups, newest first. `before` is the keyset cursor:
/// only ids strictly below it are returned.
pub async fn list(
	db: impl PgExecutor<'_>,
	database: DatabaseId,
	before: Option<BackupId>,
	limit: i64,
) -> Result<Vec<Backup>, sqlx::Error> {
	sqlx::query_as!(
		Backup,
		r#"
			SELECT
				id AS "id!: BackupId", database_id AS "database_id!: DatabaseId",
				target_id AS "target_id: BackupTargetId", status AS "status!: BackupStatus",
				object_key, size_bytes, sha256, error,
				triggered_by AS "triggered_by: UserId", created_at, finished_at
			FROM backups
			WHERE database_id = $1 AND ($2::BIGINT IS NULL OR id < $2)
			ORDER BY id DESC
			LIMIT $3
		"#,
		database as DatabaseId,
		before.map(|b| b.0),
		limit,
	)
	.fetch_all(db)
	.await
}

/// Succeeded backups beyond the newest `keep`, oldest last.
async fn beyond_retention(
	db: impl PgExecutor<'_>,
	database: DatabaseId,
	keep: i64,
) -> Result<Vec<Backup>, sqlx::Error> {
	sqlx::query_as!(
		Backup,
		r#"
			SELECT
				id AS "id!: BackupId", database_id AS "database_id!: DatabaseId",
				target_id AS "target_id: BackupTargetId", status AS "status!: BackupStatus",
				object_key, size_bytes, sha256, error,
				triggered_by AS "triggered_by: UserId", created_at, finished_at
			FROM backups
			WHERE database_id = $1 AND status = 'succeeded'
			ORDER BY id DESC
			OFFSET $2
		"#,
		database as DatabaseId,
		keep,
	)
	.fetch_all(db)
	.await
}

/// Failed rows kept for each database (and for the control plane's own backups): enough to
/// show why the last runs failed. A schedule that fails every slot adds one a slot otherwise.
const KEEP_FAILED: i64 = 10;

/// How long a backup may be queued or running with no job of its own before it is taken for
/// lost (podkit stopped between the row and its job). The longest job a backup can be, a dump of
/// 5 GiB to a slow destination, is well inside it. The scheduler ignores such a row, and the
/// hourly prune marks it failed.
pub const LOST_AFTER: &str = "6 hours";

/// The SQL that is true of a backup row `b` that is queued or running and not lost: young, or
/// with a job that is still queued or running.
pub(crate) const BACKUP_PENDING: &str = "b.status IN ('queued', 'running') AND (
	b.created_at > NOW() - INTERVAL '6 hours'
	OR EXISTS (SELECT 1 FROM jobs j WHERE j.kind = 'backup' AND j.target_id = b.id
		AND j.status IN ('queued', 'running')))";

/// Marks failed the backups of databases that were queued or running for [`LOST_AFTER`] with no
/// live job, then deletes failed rows of database backups, base backups and control plane
/// backups beyond the newest [`KEEP_FAILED`] of each database. A failed row has no object behind
/// it. Run hourly.
///
/// # Errors
/// A database error.
pub async fn prune_failed(db: &PgPool) -> Result<u64, sqlx::Error> {
	sqlx::query(sqlx::AssertSqlSafe(format!(
		"UPDATE backups b SET status = 'failed', finished_at = NOW(),
			error = 'lost: no job ran this backup for {LOST_AFTER}'
		WHERE b.status IN ('queued', 'running') AND NOT ({BACKUP_PENDING})"
	)))
	.execute(db)
	.await?;
	let mut removed = 0;
	for sql in [
		"DELETE FROM backups WHERE id IN (
			SELECT id FROM (SELECT id, ROW_NUMBER() OVER (PARTITION BY database_id ORDER BY id DESC) AS rank
				FROM backups WHERE status = 'failed') f WHERE rank > $1)",
		"DELETE FROM pitr_base_backups WHERE id IN (
			SELECT id FROM (SELECT id, ROW_NUMBER() OVER (PARTITION BY database_id ORDER BY id DESC) AS rank
				FROM pitr_base_backups WHERE status = 'failed') f WHERE rank > $1)",
		"DELETE FROM control_plane_backups WHERE id IN (
			SELECT id FROM (SELECT id, ROW_NUMBER() OVER (ORDER BY id DESC) AS rank
				FROM control_plane_backups WHERE status = 'failed') f WHERE rank > $1)",
	] {
		removed += sqlx::query(sql)
			.bind(KEEP_FAILED)
			.execute(db)
			.await?
			.rows_affected();
	}
	Ok(removed)
}

async fn mark_running(db: impl PgExecutor<'_>, id: BackupId) -> Result<(), sqlx::Error> {
	sqlx::query!(
		"UPDATE backups SET status = 'running' WHERE id = $1",
		id as BackupId,
	)
	.execute(db)
	.await?;
	Ok(())
}

async fn mark_succeeded(
	db: impl PgExecutor<'_>,
	id: BackupId,
	object_key: &str,
	size_bytes: i64,
	sha256: &str,
) -> Result<(), sqlx::Error> {
	sqlx::query!(
		"UPDATE backups
		SET status = 'succeeded', object_key = $2, size_bytes = $3, sha256 = $4, finished_at = NOW()
		WHERE id = $1",
		id as BackupId,
		object_key,
		size_bytes,
		sha256,
	)
	.execute(db)
	.await?;
	Ok(())
}

async fn mark_failed(
	db: impl PgExecutor<'_>,
	id: BackupId,
	error: &str,
) -> Result<(), sqlx::Error> {
	sqlx::query!(
		"UPDATE backups SET status = 'failed', error = $2, finished_at = NOW() WHERE id = $1",
		id as BackupId,
		error,
	)
	.execute(db)
	.await?;
	Ok(())
}

async fn delete_row(db: impl PgExecutor<'_>, id: BackupId) -> Result<(), sqlx::Error> {
	sqlx::query!("DELETE FROM backups WHERE id = $1", id as BackupId)
		.execute(db)
		.await?;
	Ok(())
}

/// Looks up a target by id alone, with no team check. Only for jobs and for
/// backups, whose target belongs to the database's team by construction.
pub(crate) async fn find_target(
	db: impl PgExecutor<'_>,
	id: BackupTargetId,
) -> Result<Option<BackupTarget>, sqlx::Error> {
	sqlx::query_as!(
		BackupTarget,
		r#"
			SELECT id AS "id: BackupTargetId", team_id AS "team_id: TeamId", name, endpoint,
				region, bucket, path_style, prefix, access_key_id, secret_access_key, created_at
			FROM backup_targets WHERE id = $1
		"#,
		id as BackupTargetId,
	)
	.fetch_optional(db)
	.await
}

pub(crate) fn decrypt_secret(
	secrets: &SecretBox,
	target: &BackupTarget,
) -> Result<Zeroizing<String>, AgeError> {
	secrets
		.decrypt(&target.secret_access_key)
		.map(Zeroizing::new)
}

/// Removes the backup's object from its target, then the row. A failed
/// backup has no object and is only deleted.
///
/// # Errors
/// [`ServerError::Validation`] with the storage error when the object cannot
/// be deleted; the row is kept so the delete can be retried.
pub async fn purge(state: &AppState, backup: &Backup) -> Result<(), ServerError> {
	if let (Some(key), Some(target_id)) = (&backup.object_key, backup.target_id)
		&& let Some(target) = find_target(&state.db, target_id).await?
	{
		let secret = decrypt_secret(&state.secrets, &target).map_err(|e| {
			tracing::error!(
				backup_target = target.id.0,
				"cannot decrypt backup target secret: {e}"
			);
			ServerError::Internal
		})?;
		s3::delete(&state.outbound, &target, &secret, key)
			.await
			.map_err(|e| {
				ServerError::Validation(format!("could not delete the backup from storage: {e}"))
			})?;
	}
	delete_row(&state.db, backup.id).await?;
	Ok(())
}

define_db_failure!(pub(crate) db_failure, "backup job database error");

/// Everything a Backup or Restore job needs, resolved up front so a missing
/// piece fails the job before it touches the agent.
struct Prepared {
	backup: Backup,
	database: Database,
	target: BackupTarget,
	secret: Zeroizing<String>,
	team: TeamId,
	container: String,
	client: AgentClient,
}

pub(crate) async fn team_of(db: &PgPool, project: ProjectId) -> Result<TeamId, JobFailure> {
	crate::projects::team_of(db, project)
		.await
		.map_err(|e| db_failure(&e))?
		.ok_or_else(|| failed("project not found"))
}

/// A backup with everything needed to reach its dump and its database's server: what a
/// Backup, Restore or restore drill job resolves before it touches the agent.
pub(crate) struct Resolved {
	pub backup: Backup,
	pub database: Database,
	pub target: BackupTarget,
	pub secret: Zeroizing<String>,
	pub team: TeamId,
	pub client: AgentClient,
}

/// The job runs without a team context, so the server is resolved through
/// the database's project.
async fn prepare(state: &AppState, job: &Job) -> Result<Prepared, JobFailure> {
	let Resolved {
		backup,
		database,
		target,
		secret,
		team,
		client,
	} = resolve(state, BackupId(job.target_id)).await?;
	let container = database
		.container_id
		.clone()
		.ok_or_else(|| failed("database has no container"))?;
	Ok(Prepared {
		backup,
		database,
		target,
		secret,
		team,
		container,
		client,
	})
}

/// Resolves a backup, its database, target, secret, team and server agent. Missing pieces
/// fail the job with a message safe to show.
pub(crate) async fn resolve(state: &AppState, id: BackupId) -> Result<Resolved, JobFailure> {
	let backup = find_by_id(&state.db, id)
		.await
		.map_err(|e| db_failure(&e))?
		.ok_or_else(|| failed("backup not found"))?;
	let database = databases::find_by_id(&state.db, backup.database_id)
		.await
		.map_err(|e| db_failure(&e))?
		.ok_or_else(|| failed("database not found"))?;
	let target_id = backup
		.target_id
		.ok_or_else(|| failed("the backup target was deleted"))?;
	let target = find_target(&state.db, target_id)
		.await
		.map_err(|e| db_failure(&e))?
		.ok_or_else(|| failed("backup target not found"))?;
	let secret = decrypt_secret(&state.secrets, &target).map_err(|e| {
		warn!(
			backup_target = target.id.0,
			"cannot decrypt backup target secret: {e}"
		);
		failed("cannot decrypt the backup target secret")
	})?;

	let team = team_of(&state.db, database.project_id).await?;
	if target.team_id != team {
		return Err(failed("backup target belongs to another team"));
	}
	let server = scope::resource_server(&state.db, team, database.server_id)
		.await
		.map_err(|e| match e {
			ServerError::ServerNotFound => failed("target server not found"),
			ServerError::Sqlx(e) => db_failure(&e),
			_ => failed("failed to look up target server"),
		})?;
	let client = state.agents.client(state, &server).await.map_err(|e| {
		warn!(server = %server.id, "cannot reach server agent: {e}");
		match e {
			ServerError::ServerNotReady => failed(e.to_string()),
			_ => failed("server agent unavailable"),
		}
	})?;

	Ok(Resolved {
		backup,
		database,
		target,
		secret,
		team,
		client,
	})
}

/// Posts `body` to a streaming agent endpoint and [`follow`]s it.
pub(crate) async fn call(
	client: &AgentClient,
	path: &str,
	body: &(impl Serialize + Sync),
	cancel: &CancellationToken,
	log: &mut JobLog,
) -> Result<Event, JobFailure> {
	let opened = client.stream(Method::POST, path, Some(body)).await;
	follow(path, opened, cancel, log).await
}

/// Returns the terminal event of the agent's work, mirroring log lines onto the job log on the
/// way. Dropping the stream on cancel closes the connection, which stops the agent's work.
/// `work` names it in podkit's own log.
pub(crate) async fn follow(
	work: &str,
	opened: Result<EventStream, FleetError>,
	cancel: &CancellationToken,
	log: &mut JobLog,
) -> Result<Event, JobFailure> {
	let mut events = opened.map_err(|e| match e {
		FleetError::Invalid(message) | FleetError::Conflict(message) => failed(message),
		e => {
			warn!(work, "failed to start agent stream: {e}");
			failed("server agent unavailable")
		}
	})?;

	loop {
		let event = tokio::select! {
			() = cancel.cancelled() => return Err(JobFailure::Cancelled),
			event = events.next() => event,
		};
		match event {
			Some(Ok(Event::Log { stream, line })) => log.push(stream, &line).await,
			Some(Ok(Event::Phase { .. } | Event::Progress { .. } | Event::Unknown)) => {}
			Some(Ok(Event::Failed { message })) => return Err(JobFailure::Failed(message)),
			Some(Ok(terminal)) => return Ok(terminal),
			Some(Err(e)) => {
				warn!(work, "agent stream failed: {e}");
				return Err(failed(LOST_CONNECTION));
			}
			None => return Err(failed(LOST_CONNECTION)),
		}
	}
}

/// Runs one Backup job: dump on the agent, upload through a presigned PUT,
/// record the result, then prune backups beyond the database's retention.
///
/// # Errors
/// [`JobFailure::Cancelled`] when `cancel` fires, otherwise
/// [`JobFailure::Failed`]; the worker mirrors it onto the backup row.
pub async fn run_backup(
	state: &AppState,
	job: &Job,
	cancel: &CancellationToken,
	log: &mut JobLog,
) -> Result<(), JobFailure> {
	let p = prepare(state, job).await?;
	let engine = p.database.engine();
	let ext = engine
		.dump_ext()
		.ok_or_else(|| failed("redis backups are not supported"))?;

	mark_running(&state.db, p.backup.id)
		.await
		.map_err(|e| db_failure(&e))?;
	count_source_tables(state, &p, cancel, log).await?;

	let dump = DumpRequest {
		bundle: false,
		backup_id: p.backup.id.0,
		container: p.container.clone(),
		engine,
		access: None,
		age_recipient: None,
	};
	let Event::DumpWritten {
		path, size, sha256, ..
	} = call(&p.client, "/v1/backups/dump", &dump, cancel, log).await?
	else {
		return Err(failed("server agent finished the dump without a file"));
	};
	let size_bytes = i64::try_from(size).map_err(|_| failed("dump size out of range"))?;

	let key = object_key(&p.target.prefix, p.team, p.database.id, p.backup.id, ext);
	let url = s3::presign(&p.target, &p.secret, s3::Method::Put, &key)
		.map_err(|e| failed(e.to_string()))?;
	let upload = UploadRequest {
		path,
		url: url.to_string(),
	};
	let Event::Done = call(&p.client, "/v1/backups/upload", &upload, cancel, log).await? else {
		return Err(failed(
			"server agent finished the upload without confirming it",
		));
	};

	mark_succeeded(&state.db, p.backup.id, &key, size_bytes, &sha256)
		.await
		.map_err(|e| db_failure(&e))?;
	log.push(LogStream::System, &format!("backup stored as {key}"))
		.await;

	enforce_retention(state, &p, log).await;
	Ok(())
}

/// Records how many tables the database has as it is dumped, so a restore drill can compare
/// the copy against it. Best effort: a count that fails (an older agent, an engine that
/// cannot answer) is logged and the backup goes on without it.
async fn count_source_tables(
	state: &AppState,
	p: &Prepared,
	cancel: &CancellationToken,
	log: &mut JobLog,
) -> Result<(), JobFailure> {
	let request = CountRequest {
		container: p.container.clone(),
		engine: p.database.engine(),
	};
	let tables = match call(&p.client, "/v1/backups/count", &request, cancel, log).await {
		Ok(Event::TablesCounted { tables }) => i64::try_from(tables).ok(),
		Ok(_) => None,
		Err(JobFailure::Cancelled) => return Err(JobFailure::Cancelled),
		Err(JobFailure::Failed(message)) => {
			log.push(
				LogStream::System,
				&format!("could not count the tables before the dump: {message}"),
			)
			.await;
			None
		}
	};
	let Some(tables) = tables else {
		return Ok(());
	};
	if let Err(e) = sqlx::query!(
		"UPDATE backups SET source_tables = $2 WHERE id = $1",
		p.backup.id as BackupId,
		tables,
	)
	.execute(&state.db)
	.await
	{
		warn!(
			backup = p.backup.id.0,
			"cannot record the source table count: {e}"
		);
	}
	log.push(
		LogStream::System,
		&format!("the database has {tables} tables"),
	)
	.await;
	Ok(())
}

/// Best effort: the new backup already succeeded, so a failure here is
/// logged and retried by the next backup.
async fn enforce_retention(state: &AppState, p: &Prepared, log: &mut JobLog) {
	let old =
		match beyond_retention(&state.db, p.database.id, i64::from(p.database.backup_keep)).await {
			Ok(old) => old,
			Err(e) => {
				warn!(
					database = p.database.id.0,
					"cannot list backups beyond retention: {e}"
				);
				return;
			}
		};
	for backup in old {
		match purge(state, &backup).await {
			Ok(()) => {
				log.push(
					LogStream::System,
					&format!("removed old backup {}", backup.id),
				)
				.await;
			}
			Err(e) => warn!(
				backup = backup.id.0,
				"cannot remove backup beyond retention: {e}"
			),
		}
	}
}

/// Runs one Restore job: the agent streams the dump from a presigned GET
/// into the database's restore command.
///
/// # Errors
/// [`JobFailure::Cancelled`] when `cancel` fires, otherwise
/// [`JobFailure::Failed`]; the worker reports it on the database row.
pub async fn run_restore(
	state: &AppState,
	job: &Job,
	cancel: &CancellationToken,
	log: &mut JobLog,
) -> Result<(), JobFailure> {
	let p = prepare(state, job).await?;
	if p.backup.status != BackupStatus::Succeeded {
		return Err(failed("only a succeeded backup can be restored"));
	}
	let key = p
		.backup
		.object_key
		.as_deref()
		.ok_or_else(|| failed("backup has no stored dump"))?;

	let url = s3::presign(&p.target, &p.secret, s3::Method::Get, key)
		.map_err(|e| failed(e.to_string()))?;
	let restore = RestoreRequest {
		container: p.container.clone(),
		engine: p.database.engine(),
		url: url.to_string(),
	};
	let Event::Done = call(&p.client, "/v1/backups/restore", &restore, cancel, log).await? else {
		return Err(failed(
			"server agent finished the restore without confirming it",
		));
	};
	Ok(())
}

/// Ends the backup of a failed or cancelled job.
pub(crate) async fn job_failed(
	state: &AppState,
	id: i64,
	failure: &JobFailure,
) -> Result<(), sqlx::Error> {
	// The status guard keeps a finished backup from being rewritten.
	sqlx::query(
		"UPDATE backups SET status = 'failed', error = $2, finished_at = NOW()
				WHERE id = $1 AND status IN ('queued', 'running')",
	)
	.bind(id)
	.bind(failure.message("cancelled"))
	.execute(&state.db)
	.await?;
	Ok(())
}

/// A failed restore leaves the dump intact and restorable, so it is reported on the database
/// instead of the backup.
pub(crate) async fn restore_failed(
	state: &AppState,
	id: i64,
	failure: &JobFailure,
) -> Result<(), sqlx::Error> {
	let message = match failure {
		JobFailure::Cancelled => "restore cancelled".to_owned(),
		JobFailure::Failed(m) => format!("restore failed: {m}"),
	};
	sqlx::query(
		"UPDATE databases SET status_message = $2, updated_at = NOW()
				WHERE id = (SELECT database_id FROM backups WHERE id = $1)",
	)
	.bind(id)
	.bind(message)
	.execute(&state.db)
	.await?;
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	const TEAM: TeamId = TeamId(1);
	const DATABASE: DatabaseId = DatabaseId(2);
	const BACKUP: BackupId = BackupId(3);

	#[test]
	fn object_key_without_prefix() {
		assert_eq!(
			object_key("", TEAM, DATABASE, BACKUP, "sql.gz"),
			"1/databases/2/3.sql.gz"
		);
	}

	#[test]
	fn object_key_adds_the_missing_slash_after_a_prefix() {
		assert_eq!(
			object_key("podkit", TEAM, DATABASE, BACKUP, "archive.gz"),
			"podkit/1/databases/2/3.archive.gz"
		);
		assert_eq!(
			object_key("a/b", TEAM, DATABASE, BACKUP, "sql.gz"),
			"a/b/1/databases/2/3.sql.gz"
		);
	}

	#[test]
	fn object_key_keeps_an_existing_trailing_slash() {
		assert_eq!(
			object_key("podkit/", TEAM, DATABASE, BACKUP, "sql.gz"),
			"podkit/1/databases/2/3.sql.gz"
		);
	}

	#[tokio::test]
	async fn an_event_this_build_does_not_know_does_not_end_the_stream() {
		outbound::install_ring_provider();
		let dir = tempfile::tempdir().unwrap();
		let socket = dir.path().join("agent.sock");
		let app = axum::Router::new().route(
			"/v1/pitr/relax",
			axum::routing::post(|| async {
				"{\"type\":\"added_later\",\"detail\":1}\n{\"type\":\"done\"}\n"
			}),
		);
		let listener = tokio::net::UnixListener::bind(&socket).unwrap();
		tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
		let hub = crate::logs::LogHub::new(dir.path().to_owned());
		let mut log = hub.open(crate::ids::JobId(1)).await.unwrap();
		let ended = call(
			&AgentClient::local(socket),
			"/v1/pitr/relax",
			&(),
			&CancellationToken::new(),
			&mut log,
		)
		.await;
		assert!(matches!(ended, Ok(Event::Done)), "{ended:?}");
	}
}
