//! Point-in-time use cases shared by the JSON API and the web UI: what the archive covers
//! and restoring a database to a time. Authorize, then scope, then validate, then touch the
//! database or the queue.

use sqlx::PgPool;
use time::OffsetDateTime;
use zeroize::Zeroizing;

use super::{BaseBackup, check_window, list_bases, usable_bases};
use crate::agents::AgentClient;
use crate::audit::{self, Diff, Target};
use crate::auth::permission::{Action, Resource, authorize};
use crate::backups::{self, BackupTarget};
use crate::databases::{self, Database, DatabaseStatus, NewDatabase, engines};
use crate::error::{AppResult, ServerError};
use crate::ids::{DatabaseId, ProjectId, TeamId, UserId};
use crate::jobs::{self, JobFailure, JobKind, LockKey};
use crate::scope;
use crate::state::AppState;

/// Base backups the Backups tab lists.
const LISTED_BASES: i64 = 20;

/// The backup target, its secret and the agent of a database's server: what shipping, a base
/// backup and a restore need before they touch anything.
pub(crate) struct Access {
	pub target: BackupTarget,
	pub secret: Zeroizing<String>,
	pub client: AgentClient,
}

fn message(failure: JobFailure) -> String {
	match failure {
		JobFailure::Cancelled => "cancelled".to_owned(),
		JobFailure::Failed(m) => m,
	}
}

/// The backup target of `database` and its secret, and the team they belong to.
async fn target_of(
	state: &AppState,
	database: &Database,
) -> Result<(BackupTarget, Zeroizing<String>, TeamId), String> {
	let target_id = database
		.backup_target_id
		.ok_or("the database has no backup target")?;
	let target = backups::find_target(&state.db, target_id)
		.await
		.map_err(|e| backups::db_failure(&e))
		.map_err(message)?
		.ok_or("backup target not found")?;
	let secret = backups::decrypt_secret(&state.secrets, &target).map_err(|e| {
		tracing::warn!(
			backup_target = target.id.0,
			"cannot decrypt backup target secret: {e}"
		);
		"cannot decrypt the backup target secret".to_owned()
	})?;
	let team = backups::team_of(&state.db, database.project_id)
		.await
		.map_err(message)?;
	if target.team_id != team {
		return Err("backup target belongs to another team".to_owned());
	}
	Ok((target, secret, team))
}

/// # Errors
/// A message safe to show the database owner.
pub(crate) async fn access(state: &AppState, database: &Database) -> Result<Access, String> {
	let (target, secret, team) = target_of(state, database).await?;
	let server = scope::resource_server(&state.db, team, database.server_id)
		.await
		.map_err(|e| match e {
			ServerError::ServerNotFound => "target server not found".to_owned(),
			e => {
				tracing::warn!("failed to look up target server: {e}");
				"failed to look up target server".to_owned()
			}
		})?;
	let client = state.agents.client(state, &server).await.map_err(|e| {
		tracing::warn!(server = %server.id, "cannot reach server agent: {e}");
		match e {
			ServerError::ServerNotReady => e.to_string(),
			_ => "server agent unavailable".to_owned(),
		}
	})?;
	Ok(Access {
		target,
		secret,
		client,
	})
}

/// Deletes every object of the database's archive, `<prefix>/pitr/db-<id>/`, from its backup
/// target: the base backups and the WAL. That path is podkit's own and holds nothing else.
/// Returns how many objects went, and what is left when one could not be removed. A database
/// that never archived has no target to ask.
///
/// # Errors
/// Why the target could not be listed or an object not deleted.
pub(crate) async fn remove_archive(state: &AppState, database: &Database) -> Result<usize, String> {
	let archived: bool = sqlx::query_scalar(
		"SELECT $2 OR EXISTS (SELECT 1 FROM pitr_base_backups WHERE database_id = $1)
			OR EXISTS (SELECT 1 FROM pitr_wal_segments WHERE database_id = $1)",
	)
	.bind(database.id)
	.bind(database.pitr_enabled)
	.fetch_one(&state.db)
	.await
	.map_err(|e| e.to_string())?;
	if !archived || database.backup_target_id.is_none() {
		return Ok(0);
	}
	let (target, secret, _) = target_of(state, database).await?;
	let prefix = super::root(&target, database.id);
	let objects = backups::s3::list(&state.outbound, &target, &secret, &prefix)
		.await
		.map_err(|e| format!("cannot list the archive under {prefix}: {e}"))?;
	let total = objects.len();
	for (done, object) in objects.iter().enumerate() {
		backups::s3::delete(&state.outbound, &target, &secret, &object.key)
			.await
			.map_err(|e| {
				format!(
					"cannot delete {}: {e}; {} of {total} objects under {prefix} are left",
					object.key,
					total - done
				)
			})?;
	}
	Ok(total)
}

/// What the Backups tab shows of the archive of a point-in-time database.
#[derive(Debug, Clone)]
pub struct Overview {
	pub enabled: bool,
	pub base_schedule: String,
	/// The times a restore can pick: from when the oldest kept base backup finished to when
	/// the newest shipped WAL was completed. `None` while there is no base backup or WAL.
	pub window: Option<(OffsetDateTime, OffsetDateTime)>,
	pub bases: Vec<BaseBackup>,
	/// Why a restore to a time cannot start now, if it cannot.
	pub can_restore: Result<(), String>,
}

/// Whether the engine and state of `database` allow a restore of it to a time.
fn restorable(database: &Database) -> Result<(), ServerError> {
	if !engines::supports_pitr(database.engine()) {
		return Err(ServerError::Validation(
			"point-in-time recovery is for Postgres only".to_owned(),
		));
	}
	if database.status == DatabaseStatus::Deleting {
		return Err(ServerError::Validation(
			"the database is being deleted".to_owned(),
		));
	}
	Ok(())
}

/// The archive of a database. Caller must hold `read backup` on the team.
pub async fn overview(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	database: DatabaseId,
) -> AppResult<Overview> {
	authorize(db, user, team, Action::Read, Resource::Backup).await?;
	let database = scope::database(db, team, project, database).await?;
	let usable = usable_bases(db, database.id).await?;
	let window = usable
		.iter()
		.map(|b| b.finished_at)
		.min()
		.zip(database.pitr_archived_until)
		.filter(|(from, until)| from <= until);
	let can_restore = restorable(&database)
		.map_err(|e| e.to_string())
		.and_then(|()| {
			window
				.map(|_| ())
				.ok_or_else(|| "there is no archived time to restore to yet".to_owned())
		});
	Ok(Overview {
		enabled: database.pitr_enabled,
		base_schedule: database.pitr_base_schedule.clone(),
		window,
		bases: list_bases(db, database.id, LISTED_BASES).await?,
		can_restore,
	})
}

/// A restore to a time.
pub struct RestoreInput {
	/// Where recovery stops.
	pub target_time: OffsetDateTime,
	/// Name of the new database.
	pub name: String,
}

/// Queues a new database on the same server, built from the newest base backup before
/// `target_time` and the WAL after it. The source is not touched. Caller must hold `create
/// database` and `update database` on the team: the copy has the source's credentials.
#[allow(
	clippy::too_many_lines,
	reason = "one sequence of checks, then the copy and its job"
)]
pub async fn restore(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	source: DatabaseId,
	input: RestoreInput,
) -> AppResult<Database> {
	authorize(&s.db, user, team, Action::Create, Resource::Database).await?;
	authorize(&s.db, user, team, Action::Update, Resource::Database).await?;
	let source = scope::database(&s.db, team, project, source).await?;
	restorable(&source)?;
	if input.name.trim().is_empty() || input.name.len() > 60 {
		return Err(ServerError::Validation(
			"name must be 1 to 60 characters".to_owned(),
		));
	}
	if input.target_time > OffsetDateTime::now_utc() {
		return Err(ServerError::Validation(
			"target_time is in the future".to_owned(),
		));
	}
	let home = scope::resource_server(&s.db, team, source.server_id).await?;
	crate::moves::ensure_open(&s.db, &home).await?;
	let bases = usable_bases(&s.db, source.id).await?;
	check_window(&bases, source.pitr_archived_until, input.target_time)
		.map_err(|e| ServerError::Validation(format!("target_time: {e}")))?;
	let required = crate::quotas::required::required(&s.db, team).await?;
	let (memory_limit_mb, cpu_limit) = required.inherit(source.memory_limit_mb, source.cpu_limit);
	let quota_needs = crate::quotas::service::reserved(
		crate::quotas::QuotaKind::Databases,
		memory_limit_mb,
		cpu_limit.map(f64::from),
		false,
	);
	crate::quotas::service::check_create(s, team, "database", &quota_needs).await?;

	// Nothing of a copy is published.
	let cleared = crate::policies::check(&s.db, team, None, &[]).await?;
	let mut tx = s.db.begin().await?;
	crate::teams::hold(&mut tx, team).await?;
	crate::quotas::service::lock_and_check(s, &mut tx, team, &quota_needs).await?;
	let copy = databases::insert(
		&mut *tx,
		NewDatabase {
			cleared,
			id: DatabaseId::generate(),
			project_id: source.project_id,
			environment_id: source.environment_id,
			server_id: source.server_id,
			name: input.name,
			engine: source.engine,
			version: source.version.clone(),
			// The same password, sealed the same way: the copy answers to what the source did.
			credentials: source.credentials.clone(),
			public_port: None,
			memory_limit_mb,
			cpu_limit,
		},
	)
	.await
	.map_err(databases::service::unique_conflict)?;
	sqlx::query(
		"INSERT INTO pitr_restores (database_id, source_database_id, target_time)
		VALUES ($1, $2, $3)",
	)
	.bind(copy.id)
	.bind(source.id)
	.bind(input.target_time)
	.execute(&mut *tx)
	.await?;
	tx.commit().await?;

	if let Err(e) = jobs::enqueue(
		s,
		JobKind::PitrRestore,
		copy.server_id,
		copy.id.0,
		LockKey::Database(copy.id),
	)
	.await
	{
		if let Err(mark) = databases::set_status(
			&s.db,
			copy.id,
			DatabaseStatus::Failed,
			Some("failed to queue the restore job"),
		)
		.await
		{
			tracing::warn!(
				database = copy.id.0,
				"failed to mark unqueued restore failed: {mark}"
			);
		}
		return Err(e.into());
	}
	audit::log(
		&s.db,
		user,
		team,
		"database.pitr_restore",
		Target::new("database", copy.id)
			.named(&copy.name)
			.in_project(project),
		Diff::new()
			.set("source_database_id", source.id.0)
			.set("target_time", super::target_time_setting(input.target_time))
			.secret("password"),
	)
	.await;
	Ok(copy)
}
