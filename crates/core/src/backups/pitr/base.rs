//! The `PitrBase` job: `pg_basebackup` in the database's container, uploaded to the target
//! through a presigned PUT, then retention.

use std::collections::HashMap;

use proto::{CountRequest, Event, PitrBaseRequest, Stream as LogStream};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::{
	BaseBackup, base_key, expired, find_base, mark_base_running, mark_base_succeeded, usable_bases,
	wal_objects, wal_prefix,
};
use crate::backups::{call, db_failure, s3};
use crate::databases::{self, Database};
use crate::ids::DatabaseId;
use crate::jobs::{Job, JobFailure, failed};
use crate::logs::JobLog;
use crate::state::AppState;

/// Runs one `PitrBase` job.
///
/// # Errors
/// [`JobFailure::Cancelled`] when `cancel` fires, otherwise [`JobFailure::Failed`]; the
/// worker records it on the base backup row.
pub async fn run(
	state: &AppState,
	job: &Job,
	cancel: &CancellationToken,
	log: &mut JobLog,
) -> Result<(), JobFailure> {
	let base = find_base(&state.db, job.target_id)
		.await
		.map_err(|e| db_failure(&e))?
		.ok_or_else(|| failed("base backup not found"))?;
	let database = databases::find_by_id(&state.db, base.database_id)
		.await
		.map_err(|e| db_failure(&e))?
		.ok_or_else(|| failed("database not found"))?;
	let container = database
		.container_id
		.clone()
		.ok_or_else(|| failed("database has no container"))?;
	let access = super::service::access(state, &database)
		.await
		.map_err(failed)?;

	mark_base_running(&state.db, base.id)
		.await
		.map_err(|e| db_failure(&e))?;
	count_tables(
		state,
		&base,
		&database,
		&container,
		&access.client,
		cancel,
		log,
	)
	.await?;

	let generation = databases::generation(&state.db, database.id)
		.await
		.map_err(|e| db_failure(&e))?;
	let key = base_key(&access.target, database.id, generation, base.started_at);
	let url = s3::presign(&access.target, &access.secret, s3::Method::Put, &key)
		.map_err(|e| failed(e.to_string()))?;
	let Event::BaseBackedUp {
		size,
		sha256,
		start_segment,
	} = call(
		&access.client,
		&format!("/v1/pitr/{container}/base"),
		&PitrBaseRequest {
			url: url.to_string(),
		},
		cancel,
		log,
	)
	.await?
	else {
		return Err(failed(
			"server agent finished the base backup without a result",
		));
	};
	let size = i64::try_from(size).map_err(|_| failed("base backup size out of range"))?;
	mark_base_succeeded(&state.db, base.id, &key, size, &sha256, &start_segment)
		.await
		.map_err(|e| db_failure(&e))?;
	log.push(
		LogStream::System,
		&format!("base backup stored as {key}, starting at {start_segment}"),
	)
	.await;

	enforce_retention(state, &database, &access, log).await;
	Ok(())
}

/// What the database holds before the base backup, for a restore drill to compare with.
/// Best effort, as for a dump.
async fn count_tables(
	state: &AppState,
	base: &BaseBackup,
	database: &Database,
	container: &str,
	client: &crate::agents::AgentClient,
	cancel: &CancellationToken,
	log: &mut JobLog,
) -> Result<(), JobFailure> {
	let request = CountRequest {
		container: container.to_owned(),
		engine: database.engine(),
	};
	let tables = match call(client, "/v1/backups/count", &request, cancel, log).await {
		Ok(Event::TablesCounted { tables }) => i64::try_from(tables).ok(),
		Ok(_) => None,
		Err(JobFailure::Cancelled) => return Err(JobFailure::Cancelled),
		Err(JobFailure::Failed(message)) => {
			log.push(
				LogStream::System,
				&format!("could not count the tables before the base backup: {message}"),
			)
			.await;
			None
		}
	};
	if let Some(tables) = tables
		&& let Err(e) = sqlx::query("UPDATE pitr_base_backups SET source_tables = $2 WHERE id = $1")
			.bind(base.id)
			.bind(tables)
			.execute(&state.db)
			.await
	{
		warn!(
			base_backup = base.id,
			"cannot record the source table count: {e}"
		);
	}
	Ok(())
}

/// Best effort: the new base backup already succeeded, so a failure here is logged and
/// retried by the next one.
async fn enforce_retention(
	state: &AppState,
	database: &Database,
	access: &super::service::Access,
	log: &mut JobLog,
) {
	if let Err(e) = remove_expired(state, database.id, database.backup_keep, access, log).await {
		warn!(
			database = database.id.0,
			"cannot apply base backup retention: {e}"
		);
	}
}

/// The archive of the cluster before an upgrade stays until the new one holds as many base
/// backups as are kept, and no roll back to the old cluster is possible any more.
async fn remove_older_copies(
	state: &AppState,
	database: DatabaseId,
	generation: i64,
	access: &super::service::Access,
	log: &mut JobLog,
) -> Result<(), String> {
	let due: bool = sqlx::query_scalar(
		"SELECT EXISTS (SELECT 1 FROM pitr_base_backups WHERE database_id = $1 AND generation <> $2
			UNION ALL SELECT 1 FROM pitr_wal_segments WHERE database_id = $1 AND generation <> $2)
		AND NOT EXISTS (SELECT 1 FROM database_upgrades WHERE database_id = $1
			AND (kept_until IS NOT NULL OR phase NOT IN ('done', 'failed', 'rolled_back')))",
	)
	.bind(database)
	.bind(generation)
	.fetch_one(&state.db)
	.await
	.map_err(|e| e.to_string())?;
	if !due {
		return Ok(());
	}
	let root = super::root(&access.target, database);
	let own = super::copy_root(&access.target, database, generation);
	let (wal, base) = (format!("{own}wal/"), format!("{own}base/"));
	let listed = s3::list(&state.outbound, &access.target, &access.secret, &root)
		.await
		.map_err(|e| format!("cannot list the archive: {e}"))?;
	for object in listed
		.iter()
		.filter(|o| !o.key.starts_with(&wal) && !o.key.starts_with(&base))
	{
		s3::delete(&state.outbound, &access.target, &access.secret, &object.key)
			.await
			.map_err(|e| format!("cannot delete {}: {e}", object.key))?;
	}
	for sql in [
		"DELETE FROM pitr_base_backups WHERE database_id = $1 AND generation <> $2",
		"DELETE FROM pitr_wal_segments WHERE database_id = $1 AND generation <> $2",
	] {
		sqlx::query(sql)
			.bind(database)
			.bind(generation)
			.execute(&state.db)
			.await
			.map_err(|e| e.to_string())?;
	}
	log.push(
		LogStream::System,
		"removed the archive from before the upgrade",
	)
	.await;
	Ok(())
}

async fn remove_expired(
	state: &AppState,
	database: DatabaseId,
	keep: i32,
	access: &super::service::Access,
	log: &mut JobLog,
) -> Result<(), String> {
	let bases = usable_bases(&state.db, database)
		.await
		.map_err(|e| e.to_string())?;
	let keep = usize::try_from(keep).unwrap_or(1);
	let generation = databases::generation(&state.db, database)
		.await
		.map_err(|e| e.to_string())?;
	if bases.len() >= keep {
		remove_older_copies(state, database, generation, access, log).await?;
	}
	let prefix = wal_prefix(&access.target, database, generation);
	let listed = s3::list(&state.outbound, &access.target, &access.secret, &prefix)
		.await
		.map_err(|e| format!("cannot list the WAL archive: {e}"))?;
	let gone = expired(
		&bases,
		keep,
		&wal_objects(&prefix, &listed, &HashMap::new()),
	);

	for old in &gone.bases {
		s3::delete(&state.outbound, &access.target, &access.secret, &old.key)
			.await
			.map_err(|e| format!("cannot delete {}: {e}", old.key))?;
		sqlx::query("DELETE FROM pitr_base_backups WHERE id = $1")
			.bind(old.id)
			.execute(&state.db)
			.await
			.map_err(|e| e.to_string())?;
		log.push(
			LogStream::System,
			&format!("removed old base backup {}", old.key),
		)
		.await;
	}
	for key in &gone.wal_keys {
		s3::delete(&state.outbound, &access.target, &access.secret, key)
			.await
			.map_err(|e| format!("cannot delete {key}: {e}"))?;
	}
	if let Some(before) = &gone.before {
		sqlx::query(
			"DELETE FROM pitr_wal_segments
			WHERE database_id = $1 AND left(name, 24) < $2 AND generation = $3",
		)
		.bind(database)
		.bind(before)
		.bind(generation)
		.execute(&state.db)
		.await
		.map_err(|e| e.to_string())?;
	}
	if !gone.wal_keys.is_empty() {
		log.push(
			LogStream::System,
			&format!(
				"removed {} WAL files before the oldest kept base",
				gone.wal_keys.len()
			),
		)
		.await;
	}
	Ok(())
}
