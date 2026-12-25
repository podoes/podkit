//! Once a minute, for each database with point-in-time recovery: have its agent ship the
//! WAL that waits in the spool, say so when the spool grows instead of draining, and queue a
//! base backup when one is due.
//!
//! The agent only ever sees presigned urls. It lists the complete segments, the server signs a
//! PUT for each, and the agent compresses, uploads and removes the ones that arrive.

use std::time::Duration;

use futures_util::future::join_all;
use proto::{WalShip, WalShipRequest};
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::{base_active, base_due, insert_base, list_bases, wal_key};
use crate::backups::{self, s3};
use crate::databases::{self, Database};
use crate::ids::DatabaseId;
use crate::jobs::{self, JobKind, LockKey};
use crate::state::AppState;

const INTERVAL: Duration = Duration::from_mins(1);
/// Segments one call ships. A server that fell behind catches up over several ticks.
const BATCH: usize = 32;
/// Segments waiting past which the database says its archive is behind.
pub const BEHIND_AT: usize = 200;
const BEHIND: &str = "WAL archive is behind: ";

fn behind_message(waiting: usize) -> String {
	format!("{BEHIND}{waiting} segments waiting")
}

/// Ships and queues base backups once a minute until `shutdown`. Runs beside the backup
/// scheduler, so a slow upload never holds a scheduled backup back.
pub async fn run(state: AppState, shutdown: CancellationToken) {
	loop {
		sweep(&state).await;
		tokio::select! {
			() = shutdown.cancelled() => return,
			() = tokio::time::sleep(INTERVAL) => {}
		}
	}
}

/// The databases whose spool can be read. One that is being upgraded serves until its copy
/// starts, and its WAL goes on being shipped until then.
pub(crate) async fn shippable(db: &sqlx::PgPool) -> Result<Vec<DatabaseId>, sqlx::Error> {
	sqlx::query_scalar(
		"SELECT id FROM databases d
		WHERE pitr_enabled AND container_id IS NOT NULL AND backup_target_id IS NOT NULL
			AND (status = 'running' OR (status = 'upgrading' AND EXISTS (
				SELECT 1 FROM database_upgrades u
				WHERE u.database_id = d.id AND u.phase IN ('queued', 'preparing'))))
		ORDER BY id",
	)
	.fetch_all(db)
	.await
}

pub(super) async fn sweep(state: &AppState) {
	let ids = match shippable(&state.db).await {
		Ok(ids) => ids,
		Err(e) => {
			warn!("point-in-time scheduler could not list databases: {e}");
			return;
		}
	};
	join_all(ids.into_iter().map(|id| tick(state, id))).await;
}

async fn tick(state: &AppState, id: DatabaseId) {
	let database = match databases::find_by_id(&state.db, id).await {
		Ok(Some(database)) => database,
		Ok(None) => return,
		Err(e) => {
			warn!(
				database = id.0,
				"cannot load database for WAL shipping: {e}"
			);
			return;
		}
	};
	if let Err(e) = ship(state, &database).await {
		warn!(database = id.0, "WAL shipping failed: {e}");
	}
	// A base backup of a database about to be upgraded would be of the old version.
	if database.status == databases::DatabaseStatus::Running
		&& let Err(e) = queue_base(state, &database).await
	{
		warn!(database = id.0, "cannot queue a base backup: {e}");
	}
}

/// The part of a listing that can be shipped now, oldest first: complete segments only.
fn batch(segments: &[proto::WalSegment]) -> &[proto::WalSegment] {
	&segments[..segments.len().min(BATCH)]
}

/// When the archive reaches after `shipped` went, given what was listed: the completion time
/// of the last plain segment of the shipped prefix. A segment that failed stops it, so the
/// time never passes a gap.
fn archived_until(
	segments: &[proto::WalSegment],
	results: &[proto::WalShipResult],
) -> Option<OffsetDateTime> {
	let mut until = None;
	for (segment, result) in segments.iter().zip(results) {
		if result.error.is_some() {
			break;
		}
		// `.backup` labels and timeline histories say nothing about how far the WAL reaches.
		if segment.name.len() == 24 {
			until = OffsetDateTime::from_unix_timestamp(segment.modified).ok();
		}
	}
	until
}

pub(crate) async fn ship(state: &AppState, database: &Database) -> Result<(), String> {
	let access = backups::pitr::service::access(state, database).await?;
	let container = database
		.container_id
		.as_deref()
		.ok_or("the database has no container")?;
	// Read before the spool is listed: an upgrade that swaps meanwhile must not move these
	// segments to the new archive.
	let generation = databases::generation(&state.db, database.id)
		.await
		.map_err(|e| e.to_string())?;
	let listed = access
		.client
		.wal_list(container)
		.await
		.map_err(|e| format!("cannot list the WAL spool: {e}"))?;
	note_backlog(state, database, listed.segments.len()).await;

	let segments = batch(&listed.segments);
	if segments.is_empty() {
		return Ok(());
	}
	let ships = segments
		.iter()
		.map(|segment| {
			let key = wal_key(&access.target, database.id, generation, &segment.name);
			s3::presign(&access.target, &access.secret, s3::Method::Put, &key)
				.map(|url| WalShip {
					name: segment.name.clone(),
					url: url.to_string(),
				})
				.map_err(|e| e.to_string())
		})
		.collect::<Result<Vec<_>, _>>()?;
	let shipped = access
		.client
		.wal_ship(container, &WalShipRequest { segments: ships })
		.await
		.map_err(|e| format!("the agent could not ship WAL: {e}"))?;

	for (segment, result) in segments.iter().zip(&shipped.results) {
		if result.error.is_some() {
			continue;
		}
		let Ok(completed) = OffsetDateTime::from_unix_timestamp(segment.modified) else {
			continue;
		};
		sqlx::query(
			"INSERT INTO pitr_wal_segments (database_id, name, completed_at, generation)
			VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING",
		)
		.bind(database.id)
		.bind(&segment.name)
		.bind(completed)
		.bind(generation)
		.execute(&state.db)
		.await
		.map_err(|e| format!("cannot record a shipped segment: {e}"))?;
	}
	if let Some(until) = archived_until(segments, &shipped.results) {
		sqlx::query(
			"UPDATE databases SET pitr_archived_until = GREATEST(pitr_archived_until, $2)
			WHERE id = $1 AND generation = $3",
		)
		.bind(database.id)
		.bind(until)
		.bind(generation)
		.execute(&state.db)
		.await
		.map_err(|e| format!("cannot record how far the archive reaches: {e}"))?;
	}
	if let Some(failed) = shipped.results.iter().find(|r| r.error.is_some()) {
		return Err(format!(
			"{} was not shipped: {}",
			failed.name,
			failed.error.as_deref().unwrap_or_default()
		));
	}
	Ok(())
}

/// Puts the backlog on the database, once when it crosses [`BEHIND_AT`] and with a
/// notification, and takes it off when the spool has drained below.
async fn note_backlog(state: &AppState, database: &Database, waiting: usize) {
	let was_behind = database
		.status_message
		.as_deref()
		.is_some_and(|m| m.starts_with(BEHIND));
	if waiting >= BEHIND_AT {
		let message = behind_message(waiting);
		let result = sqlx::query(
			"UPDATE databases SET status_message = $2 WHERE id = $1 AND status = 'running'",
		)
		.bind(database.id)
		.bind(&message)
		.execute(&state.db)
		.await;
		if let Err(e) = result {
			warn!(
				database = database.id.0,
				"cannot record the WAL backlog: {e}"
			);
		}
		if !was_behind {
			crate::notifications::hooks::pitr_archive_behind(state, database.id.0, waiting).await;
		}
	} else if was_behind
		&& let Err(e) = sqlx::query(
			"UPDATE databases SET status_message = NULL WHERE id = $1 AND status = 'running'",
		)
		.bind(database.id)
		.execute(&state.db)
		.await
	{
		warn!(
			database = database.id.0,
			"cannot clear the WAL backlog: {e}"
		);
	}
}

async fn queue_base(state: &AppState, database: &Database) -> Result<(), String> {
	if base_active(&state.db, database.id)
		.await
		.map_err(|e| e.to_string())?
	{
		return Ok(());
	}
	let newest = list_bases(&state.db, database.id, 1)
		.await
		.map_err(|e| e.to_string())?;
	let enabled_at: Option<OffsetDateTime> =
		sqlx::query_scalar("SELECT pitr_enabled_at FROM databases WHERE id = $1")
			.bind(database.id)
			.fetch_one(&state.db)
			.await
			.map_err(|e| e.to_string())?;
	let any_succeeded = super::usable_bases(&state.db, database.id)
		.await
		.map_err(|e| e.to_string())?
		.iter()
		.any(|b| enabled_at.is_none_or(|enabled| b.finished_at >= enabled));
	if !base_due(
		&database.pitr_base_schedule,
		newest.first().map(|b| b.started_at),
		enabled_at,
		any_succeeded,
		OffsetDateTime::now_utc(),
	) {
		return Ok(());
	}
	let base = insert_base(&state.db, database.id)
		.await
		.map_err(|e| e.to_string())?;
	if let Err(e) = jobs::enqueue(
		state,
		JobKind::PitrBase,
		database.server_id,
		base.id,
		LockKey::Database(database.id),
	)
	.await
	{
		super::fail_base(&state.db, base.id, "failed to queue the base backup")
			.await
			.map_err(|e| e.to_string())?;
		return Err(e.to_string());
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use proto::{WalSegment, WalShipResult};

	use super::*;

	fn seg(name: &str, modified: i64) -> WalSegment {
		WalSegment {
			name: name.to_owned(),
			modified,
		}
	}

	fn ok(name: &str) -> WalShipResult {
		WalShipResult {
			name: name.to_owned(),
			error: None,
		}
	}

	fn bad(name: &str) -> WalShipResult {
		WalShipResult {
			name: name.to_owned(),
			error: Some("S3 upload failed: 500".to_owned()),
		}
	}

	#[test]
	fn the_archive_reaches_the_last_segment_before_a_failed_one() {
		let segments = [
			seg("000000010000000000000003", 1_000),
			seg("000000010000000000000003.00000028.backup", 1_001),
			seg("000000010000000000000004", 2_000),
			seg("000000010000000000000005", 3_000),
		];
		let results = [
			ok("000000010000000000000003"),
			ok("000000010000000000000003.00000028.backup"),
			bad("000000010000000000000004"),
			ok("000000010000000000000005"),
		];
		assert_eq!(
			archived_until(&segments, &results),
			OffsetDateTime::from_unix_timestamp(1_000).ok(),
			"the time never passes a segment that is still in the spool"
		);
		assert_eq!(archived_until(&segments, &results[..0]), None);
	}

	#[test]
	fn the_archive_reaches_the_newest_segment_when_all_shipped() {
		let segments = [
			seg("000000010000000000000003", 1_000),
			seg("000000010000000000000004", 2_000),
		];
		let results = [
			ok("000000010000000000000003"),
			ok("000000010000000000000004"),
		];
		assert_eq!(
			archived_until(&segments, &results),
			OffsetDateTime::from_unix_timestamp(2_000).ok()
		);
	}

	#[test]
	fn one_call_ships_at_most_a_batch_oldest_first() {
		let segments: Vec<WalSegment> = (0..40)
			.map(|n| seg(&format!("0000000100000000000000{n:02X}"), n))
			.collect();
		let shipped = batch(&segments);
		assert_eq!(shipped.len(), BATCH);
		assert_eq!(shipped[0].name, "000000010000000000000000");
		assert_eq!(batch(&segments[..3]).len(), 3);
	}

	#[test]
	fn the_backlog_message_names_the_count() {
		assert_eq!(
			behind_message(212),
			"WAL archive is behind: 212 segments waiting"
		);
	}
}
