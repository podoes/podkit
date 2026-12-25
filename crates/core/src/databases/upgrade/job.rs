//! The `DatabaseUpgrade` job: takes a database's open upgrade one phase further, from wherever
//! it stopped.
//!
//! The row of the database says which copy serves. Until [`swap`] commits, that is the old one,
//! and every way out of an earlier phase deploys it again; from then on it is the new one, and
//! the job repeats the deploy until it works. Each phase is written before the step it names.
//! No server is started on a volume before the agent has removed the two temporary ones.

use axum::http::Method;
use proto::{Event, Stream, UpgradeRunRequest};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::{Phase, RETENTION_DAYS, Upgrade, preflight};
use crate::agents::AgentClient;
use crate::backups::{self, drills};
use crate::databases::run::{data_volume, provision, wal_volume};
use crate::databases::{self, Database, engines};
use crate::error::ServerError;
use crate::jobs::{self, Job, JobFailure, JobKind, LockKey};
use crate::logs::JobLog;
use crate::notifications::event::EventKind;
use crate::state::AppState;

fn failed(message: impl Into<String>) -> JobFailure {
	JobFailure::Failed(message.into())
}

fn db_failure(e: &sqlx::Error) -> JobFailure {
	tracing::error!("upgrade job database error: {e}");
	failed("database error")
}

fn agent_failure(e: &ServerError) -> JobFailure {
	warn!("agent request failed: {e}");
	failed("server agent unavailable")
}

/// A message without what the server printed, which can quote rows: that stays in the job log.
fn public(message: &str) -> String {
	match ["ERROR:", "FATAL:", "error:"]
		.iter()
		.filter_map(|m| message.find(m))
		.min()
	{
		Some(at) => format!(
			"{} the server's error is in the job log",
			message[..at].trim_end()
		),
		None => message.to_owned(),
	}
}

/// Ends the upgrade's temporary containers. Nothing may start on either volume before this.
async fn clear(client: &AgentClient, database: &Database) -> Result<(), JobFailure> {
	client
		.send(
			Method::DELETE,
			&format!("/v1/database-upgrades/{}", database.id),
		)
		.await
		.map_err(|e| agent_failure(&e))
}

async fn set_phase(state: &AppState, upgrade: i64, phase: Phase) -> Result<(), JobFailure> {
	sqlx::query("UPDATE database_upgrades SET phase = $2, updated_at = NOW() WHERE id = $1")
		.bind(upgrade)
		.bind(phase)
		.execute(&state.db)
		.await
		.map_err(|e| db_failure(&e))?;
	Ok(())
}

async fn reload(state: &AppState, database: &Database) -> Result<Database, JobFailure> {
	databases::find_by_id(&state.db, database.id)
		.await
		.map_err(|e| db_failure(&e))?
		.ok_or_else(|| failed("database not found"))
}

/// Runs one `DatabaseUpgrade` job.
///
/// # Errors
/// [`JobFailure`]; the worker records it on the upgrade through [`super::job_failed`].
pub async fn run(
	state: &AppState,
	job: &Job,
	cancel: &CancellationToken,
	log: &mut JobLog,
	database: &Database,
	client: &AgentClient,
) -> Result<(), JobFailure> {
	let open = super::open(&state.db, database.id)
		.await
		.map_err(|e| db_failure(&e))?;
	if let Some(upgrade) = open
		&& !follow_server(state, job, cancel, log, database, client, &upgrade).await?
	{
		match upgrade.phase {
			Phase::Queued => start(state, job, cancel, log, database, client, &upgrade).await?,
			// The job that was preparing is gone; nothing was touched.
			Phase::Preparing => {
				return Err(failed("interrupted before the database was touched"));
			}
			Phase::Copying => {
				sqlx::query(
					"UPDATE database_upgrades SET phase = 'reverting',
						error = 'interrupted while the data was being copied' WHERE id = $1",
				)
				.bind(upgrade.id)
				.execute(&state.db)
				.await
				.map_err(|e| db_failure(&e))?;
				revert(state, job, cancel, log, database, client, &upgrade).await?;
			}
			Phase::Reverting => {
				revert(state, job, cancel, log, database, client, &upgrade).await?;
			}
			Phase::Swapped => finish(state, job, cancel, log, database, client, &upgrade).await?,
			Phase::RollingBack => {
				finish_rollback(state, job, cancel, log, database, client, &upgrade).await?;
			}
			Phase::Done | Phase::Failed | Phase::RolledBack => {}
		}
	}
	delete_expired(state, log, database, client).await
}

/// Puts records that are behind the server right: podkit's own database can be restored from a
/// backup taken before an upgrade ended. Whichever of the two versions the server ran last
/// serves and the other is kept. Returns whether it ended the upgrade that way.
async fn follow_server(
	state: &AppState,
	job: &Job,
	cancel: &CancellationToken,
	log: &mut JobLog,
	database: &Database,
	client: &AgentClient,
	upgrade: &Upgrade,
) -> Result<bool, JobFailure> {
	if upgrade.phase == Phase::RollingBack {
		return Ok(false);
	}
	let old = data_volume(database.id, upgrade.from_generation);
	let new = data_volume(database.id, upgrade.id);
	let served = super::volumes(client, database.id, &new)
		.await
		.map_err(|e| agent_failure(&e))?
		.served;
	if !served.contains(&new) {
		return Ok(false);
	}
	if served.iter().rev().find(|v| **v == old || **v == new) == Some(&old) {
		log.push(
			Stream::System,
			"the server is ahead of podkit's records: this upgrade ran and was rolled back",
		)
		.await;
		set_phase(state, upgrade.id, Phase::RollingBack).await?;
		finish_rollback(state, job, cancel, log, database, client, upgrade).await?;
	} else if upgrade.phase == Phase::Swapped {
		return Ok(false);
	} else {
		log.push(
			Stream::System,
			"the server is ahead of podkit's records: this upgrade had finished",
		)
		.await;
		clear(client, database).await?;
		swap(state, upgrade).await?;
		finish(state, job, cancel, log, database, client, upgrade).await?;
	}
	Ok(true)
}

/// From the request to the swap: checks again, backs up, stops the old server and copies.
async fn start(
	state: &AppState,
	job: &Job,
	cancel: &CancellationToken,
	log: &mut JobLog,
	database: &Database,
	client: &AgentClient,
	upgrade: &Upgrade,
) -> Result<(), JobFailure> {
	set_phase(state, upgrade.id, Phase::Preparing).await?;
	log.push(Stream::System, "running the preflight again")
		.await;
	let checked = super::check(state, database, client, &upgrade.to_version)
		.await
		.map_err(|e| failed(e.to_string()))?;
	if let Some(block) = checked
		.findings
		.iter()
		.find(|f| f.level == preflight::Level::Block)
	{
		return Err(failed(format!(
			"the preflight blocks: {}: {}",
			block.title, block.detail
		)));
	}
	if database.backup_target_id.is_some() {
		back_up(state, job, cancel, log, database, upgrade).await?;
	}
	sqlx::query("UPDATE database_upgrades SET bytes = $2 WHERE id = $1")
		.bind(upgrade.id)
		.bind(i64::try_from(checked.bytes).unwrap_or(i64::MAX))
		.execute(&state.db)
		.await
		.map_err(|e| db_failure(&e))?;

	// The quota may have changed since the request.
	let team = crate::quotas::service::team_of_project(&state.db, database.project_id)
		.await
		.map_err(|e| db_failure(&e))?
		.ok_or_else(|| failed("the database's project no longer exists"))?;
	super::check_limits(state, team, database)
		.await
		.map_err(|e| failed(e.to_string()))?;
	set_phase(state, upgrade.id, Phase::Copying).await?;
	match copy(state, cancel, log, database, client, upgrade).await {
		Ok(()) => {}
		Err(failure) => {
			let why = match &failure {
				JobFailure::Failed(m) => {
					log.push(Stream::System, m).await;
					public(m)
				}
				JobFailure::Cancelled => "cancelled".to_owned(),
			};
			sqlx::query(
				"UPDATE database_upgrades SET phase = 'reverting', error = $2, updated_at = NOW()
				WHERE id = $1",
			)
			.bind(upgrade.id)
			.bind(&why)
			.execute(&state.db)
			.await
			.map_err(|e| db_failure(&e))?;
			log.push(Stream::System, "starting the old version again")
				.await;
			// Not the job's token: a cancelled job still puts the database back.
			let back = CancellationToken::new();
			revert(state, job, &back, log, database, client, upgrade).await?;
			// The partial copy goes now; a failure here is retried by the status sync.
			if let Err(e) = delete_expired(state, log, database, client).await {
				warn!(database = database.id.0, "partial copy not removed: {e:?}");
			}
			return Err(failed(why));
		}
	}
	swap(state, upgrade).await?;
	finish(state, job, cancel, log, database, client, upgrade).await
}

/// A backup with the existing machinery, proven by a restore drill into a throwaway copy.
async fn back_up(
	state: &AppState,
	job: &Job,
	cancel: &CancellationToken,
	log: &mut JobLog,
	database: &Database,
	upgrade: &Upgrade,
) -> Result<(), JobFailure> {
	let target = database
		.backup_target_id
		.ok_or_else(|| failed("no backup target"))?;
	log.push(Stream::System, "taking a backup first").await;
	let backup = backups::insert(&state.db, database.id, target, upgrade.requested_by)
		.await
		.map_err(|e| db_failure(&e))?;
	let as_backup = Job {
		kind: JobKind::Backup,
		target_id: backup.id.0,
		..job.clone()
	};
	if let Err(failure) = backups::run_backup(state, &as_backup, cancel, log).await {
		jobs::fail_target(state, JobKind::Backup, backup.id.0, &failure).await;
		return Err(match failure {
			JobFailure::Failed(m) => failed(format!("the backup failed: {m}")),
			JobFailure::Cancelled => JobFailure::Cancelled,
		});
	}
	log.push(Stream::System, "restoring the backup into a throwaway copy")
		.await;
	let candidate = drills::candidate(&state.db, database.id)
		.await
		.map_err(|e| db_failure(&e))?
		.filter(|c| c.id == backup.id)
		.ok_or_else(|| failed("the backup is not there to verify"))?;
	let drill = drills::insert(
		&state.db,
		database.id,
		Some(&candidate),
		None,
		drills::DrillStatus::Queued,
		None,
		upgrade.requested_by,
	)
	.await
	.map_err(|e| db_failure(&e))?;
	let as_drill = Job {
		kind: JobKind::RestoreDrill,
		target_id: drill.id.0,
		..job.clone()
	};
	if let Err(failure) = drills::run(state, &as_drill, cancel, log).await {
		jobs::fail_target(state, JobKind::RestoreDrill, drill.id.0, &failure).await;
		return Err(match failure {
			JobFailure::Failed(m) => failed(format!("the backup could not be restored: {m}")),
			JobFailure::Cancelled => JobFailure::Cancelled,
		});
	}
	Ok(())
}

/// Takes the database offline and has its agent copy it. Every client is refused from here on:
/// the containers that listen are removed and the temporary ones have no network.
async fn copy(
	state: &AppState,
	cancel: &CancellationToken,
	log: &mut JobLog,
	database: &Database,
	client: &AgentClient,
	upgrade: &Upgrade,
) -> Result<(), JobFailure> {
	if databases::pooler::find(&state.db, database.id)
		.await
		.map_err(|e| db_failure(&e))?
		.is_some()
	{
		log.push(Stream::System, "stopping the connection pooler")
			.await;
		databases::pooler::remove_containers(client, database.id)
			.await
			.map_err(|e| agent_failure(&e))?;
		sqlx::query("UPDATE database_poolers SET container_id = NULL WHERE database_id = $1")
			.bind(database.id)
			.execute(&state.db)
			.await
			.map_err(|e| db_failure(&e))?;
	}
	// What the spool holds now; after the stop nothing reads it.
	if database.pitr_enabled
		&& let Err(e) = backups::pitr::ship_waiting(state, database).await
	{
		log.push(Stream::System, &format!("shipping the last WAL: {e}"))
			.await;
	}
	sqlx::query("UPDATE databases SET container_id = NULL WHERE id = $1")
		.bind(database.id)
		.execute(&state.db)
		.await
		.map_err(|e| db_failure(&e))?;

	let credentials = databases::decrypt_credentials(&state.secrets, database).map_err(|e| {
		tracing::error!(database = database.id.0, "{e}");
		failed("failed to read database credentials")
	})?;
	let engine = engines::spec(database.engine());
	let request = UpgradeRunRequest {
		database_id: database.id.0,
		from_major: upgrade
			.from_version
			.parse()
			.map_err(|_| failed("the version is not a number"))?,
		old_image: engine.image(&upgrade.from_version),
		old_volume: data_volume(database.id, upgrade.from_generation),
		old_data_path: engine.data_path(&upgrade.from_version).to_owned(),
		new_image: engine.image(&upgrade.to_version),
		new_volume: data_volume(database.id, upgrade.id),
		new_data_path: engine.data_path(&upgrade.to_version).to_owned(),
		user: credentials.username,
		password: credentials.password,
		memory_bytes: database
			.memory_limit_mb
			.map(|mb| i64::from(mb) * 1024 * 1024),
	};
	let Event::Done = backups::call(client, "/v1/database-upgrades", &request, cancel, log).await?
	else {
		return Err(failed(
			"server agent finished the copy without confirming it",
		));
	};
	Ok(())
}

/// Makes the new copy the database's: the one statement after which the old one no longer
/// serves. The archive of the new cluster starts empty, under its own path.
async fn swap(state: &AppState, upgrade: &Upgrade) -> Result<(), JobFailure> {
	let mut tx = state.db.begin().await.map_err(|e| db_failure(&e))?;
	sqlx::query(
		"UPDATE database_upgrades SET phase = 'swapped', updated_at = NOW(),
			pitr_archived_until = (SELECT pitr_archived_until FROM databases WHERE id = database_id)
		WHERE id = $1",
	)
	.bind(upgrade.id)
	.execute(&mut *tx)
	.await
	.map_err(|e| db_failure(&e))?;
	let moved = sqlx::query(
		"UPDATE databases SET version = $3, generation = $4, pitr_archived_until = NULL,
			pitr_enabled_at = CASE WHEN pitr_enabled THEN NOW() END, updated_at = NOW()
		WHERE id = $1 AND generation = $2",
	)
	.bind(upgrade.database_id)
	.bind(upgrade.from_generation)
	.bind(&upgrade.to_version)
	.bind(upgrade.id)
	.execute(&mut *tx)
	.await
	.map_err(|e| db_failure(&e))?;
	if moved.rows_affected() != 1 {
		return Err(failed("the database changed during the upgrade"));
	}
	tx.commit().await.map_err(|e| db_failure(&e))
}

/// Ends the upgrade and puts the database back to `running`, unless a roll back was asked for
/// meanwhile. `kept_days` is how long the copy that does not serve stays.
async fn settle(
	state: &AppState,
	upgrade: &Upgrade,
	from: Phase,
	to: Phase,
	kept_days: i32,
) -> Result<bool, JobFailure> {
	let mut tx = state.db.begin().await.map_err(|e| db_failure(&e))?;
	let moved = sqlx::query(
		"UPDATE database_upgrades SET phase = $3, finished_at = NOW(), updated_at = NOW(),
			-- A volume the agent refused to write over is not this upgrade's to delete.
			kept_until = CASE WHEN error = $5 THEN NULL
				ELSE NOW() + make_interval(days => $4) END,
			error = CASE WHEN $3 = 'failed' THEN error END
		WHERE id = $1 AND phase = $2",
	)
	.bind(upgrade.id)
	.bind(from)
	.bind(to)
	.bind(kept_days)
	.bind(proto::UPGRADE_TARGET_EXISTS)
	.execute(&mut *tx)
	.await
	.map_err(|e| db_failure(&e))?
	.rows_affected()
		== 1;
	if moved {
		sqlx::query(
			"UPDATE databases SET status = 'running', status_message = NULL, updated_at = NOW()
			WHERE id = $1 AND status = 'upgrading'",
		)
		.bind(upgrade.database_id)
		.execute(&mut *tx)
		.await
		.map_err(|e| db_failure(&e))?;
	}
	tx.commit().await.map_err(|e| db_failure(&e))?;
	Ok(moved)
}

/// Brings the pooler back beside whichever version now serves. Its failure is its own.
async fn follow_pooler(
	state: &AppState,
	job: &Job,
	log: &mut JobLog,
	database: &Database,
	client: &AgentClient,
) {
	if let Err(e) = databases::pooler::converge(state, job.id.0, database.id, client).await {
		log.push(Stream::System, &format!("connection pooler: {e}"))
			.await;
	}
}

/// Deploys the new version until it runs.
async fn finish(
	state: &AppState,
	job: &Job,
	cancel: &CancellationToken,
	log: &mut JobLog,
	database: &Database,
	client: &AgentClient,
	upgrade: &Upgrade,
) -> Result<(), JobFailure> {
	clear(client, database).await?;
	let database = reload(state, database).await?;
	log.push(
		Stream::System,
		&format!("starting Postgres {}", upgrade.to_version),
	)
	.await;
	provision(state, job, cancel, log, &database, client, false).await?;
	if !settle(state, upgrade, Phase::Swapped, Phase::Done, RETENTION_DAYS).await? {
		return Ok(());
	}
	let database = reload(state, &database).await?;
	follow_pooler(state, job, log, &database, client).await;
	if database.pitr_enabled {
		base_backup(state, &database).await;
	}
	log.push(
		Stream::System,
		&format!(
			"upgraded to Postgres {}; the old data is kept for {RETENTION_DAYS} days",
			upgrade.to_version
		),
	)
	.await;
	super::notify(
		state,
		upgrade,
		EventKind::DatabaseUpgradeSucceeded,
		"now runs the new version",
	)
	.await;
	Ok(())
}

/// The first base backup of the new archive, at once rather than at the next tick. The
/// scheduler queues one if this cannot.
async fn base_backup(state: &AppState, database: &Database) {
	let queued = async {
		let base = backups::pitr::insert_base(&state.db, database.id).await?;
		jobs::enqueue(
			state,
			JobKind::PitrBase,
			database.server_id,
			base.id,
			LockKey::Database(database.id),
		)
		.await
	};
	if let Err(e) = queued.await {
		warn!(database = database.id.0, "cannot queue a base backup: {e}");
	}
}

/// Starts the old version again after a copy that failed or was cut off. The partial new volume
/// is due for deletion at once.
async fn revert(
	state: &AppState,
	job: &Job,
	cancel: &CancellationToken,
	log: &mut JobLog,
	database: &Database,
	client: &AgentClient,
	upgrade: &Upgrade,
) -> Result<(), JobFailure> {
	clear(client, database).await?;
	// The temporary old server archived nothing, so the WAL may have a hole here: a new base
	// backup is due.
	sqlx::query("UPDATE databases SET pitr_enabled_at = NOW() WHERE id = $1 AND pitr_enabled")
		.bind(database.id)
		.execute(&state.db)
		.await
		.map_err(|e| db_failure(&e))?;
	let database = reload(state, database).await?;
	provision(state, job, cancel, log, &database, client, false).await?;
	if settle(state, upgrade, Phase::Reverting, Phase::Failed, 0).await? {
		follow_pooler(state, job, log, &database, client).await;
		if database.pitr_enabled {
			base_backup(state, &database).await;
		}
		super::notify(
			state,
			upgrade,
			EventKind::DatabaseUpgradeFailed,
			"still runs the old version",
		)
		.await;
	}
	Ok(())
}

/// Stops the new version, points the database at the old copy again and starts it.
async fn finish_rollback(
	state: &AppState,
	job: &Job,
	cancel: &CancellationToken,
	log: &mut JobLog,
	database: &Database,
	client: &AgentClient,
	upgrade: &Upgrade,
) -> Result<(), JobFailure> {
	clear(client, database).await?;
	let generation = databases::generation(&state.db, database.id)
		.await
		.map_err(|e| db_failure(&e))?;
	if generation == upgrade.id {
		log.push(
			Stream::System,
			&format!("stopping Postgres {}", upgrade.to_version),
		)
		.await;
		databases::pooler::remove_containers(client, database.id)
			.await
			.map_err(|e| agent_failure(&e))?;
		client
			.send(Method::DELETE, &format!("/v1/services/db-{}", database.id))
			.await
			.map_err(|e| agent_failure(&e))?;
		sqlx::query(
			"UPDATE databases SET version = $3, generation = $4, pitr_archived_until = $5,
				pitr_enabled_at = CASE WHEN pitr_enabled THEN NOW() END, container_id = NULL,
				updated_at = NOW()
			WHERE id = $1 AND generation = $2",
		)
		.bind(database.id)
		.bind(upgrade.id)
		.bind(&upgrade.from_version)
		.bind(upgrade.from_generation)
		.bind(upgrade.pitr_archived_until)
		.execute(&state.db)
		.await
		.map_err(|e| db_failure(&e))?;
	}
	let database = reload(state, database).await?;
	log.push(
		Stream::System,
		&format!("starting Postgres {}", upgrade.from_version),
	)
	.await;
	provision(state, job, cancel, log, &database, client, false).await?;
	if settle(
		state,
		upgrade,
		Phase::RollingBack,
		Phase::RolledBack,
		RETENTION_DAYS,
	)
	.await?
	{
		follow_pooler(state, job, log, &database, client).await;
	}
	Ok(())
}

/// Removes the copies whose retention is over. Never the generation that serves.
async fn delete_expired(
	state: &AppState,
	log: &mut JobLog,
	database: &Database,
	client: &AgentClient,
) -> Result<(), JobFailure> {
	let due: Vec<Upgrade> = sqlx::query_as(
		"SELECT * FROM database_upgrades WHERE database_id = $1 AND kept_until <= NOW()
			AND phase IN ('done', 'failed', 'rolled_back') ORDER BY id",
	)
	.bind(database.id)
	.fetch_all(&state.db)
	.await
	.map_err(|e| db_failure(&e))?;
	for upgrade in due {
		let serving = databases::generation(&state.db, database.id)
			.await
			.map_err(|e| db_failure(&e))?;
		let Some(generation) = upgrade.kept_generation().filter(|g| *g != serving) else {
			warn!(
				database = database.id.0,
				upgrade = upgrade.id,
				"not deleting the data that serves"
			);
			continue;
		};
		clear(client, database).await?;
		// The agent refuses what these records wrongly call unused: a failed upgrade's copy
		// never served, and the other kept copies are not the one that served last.
		let unless = if upgrade.phase == Phase::Failed {
			"served"
		} else {
			"serving"
		};
		let data = data_volume(database.id, generation);
		let kept = match client
			.send(
				Method::DELETE,
				&format!("/v1/volumes/{data}?unless={unless}"),
			)
			.await
		{
			Ok(()) => false,
			Err(ServerError::Conflict(m)) if m == proto::VOLUME_KEPT => true,
			Err(e) => return Err(agent_failure(&e)),
		};
		if !kept {
			let wal = wal_volume(database.id, generation);
			client
				.send(Method::DELETE, &format!("/v1/volumes/{wal}"))
				.await
				.map_err(|e| agent_failure(&e))?;
		}
		sqlx::query(
			"UPDATE database_upgrades SET kept_until = NULL, error = COALESCE($2, error)
			WHERE id = $1",
		)
		.bind(upgrade.id)
		.bind(kept.then_some(proto::VOLUME_KEPT))
		.execute(&state.db)
		.await
		.map_err(|e| db_failure(&e))?;
		log.push(
			Stream::System,
			if kept {
				proto::VOLUME_KEPT
			} else {
				"removed the copy whose retention ended"
			},
		)
		.await;
	}
	Ok(())
}
