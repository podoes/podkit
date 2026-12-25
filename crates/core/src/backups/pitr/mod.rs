//! Point-in-time recovery of Postgres databases.
//!
//! A database with `pitr_enabled` runs with WAL archiving into a spool volume. Once a minute
//! [`ship::run`] has its agent compress each completed segment, upload it through a presigned
//! url and drop it from the spool, so the agent never holds the target's credentials. Base
//! backups (`pg_basebackup`) run on the database's own schedule as `PitrBase` jobs. Together
//! they make `<prefix>/pitr/db-{id}/{base,wal}/…` in the backup target.
//!
//! A restore to a time builds a new database from the newest base backup before that time
//! and the WAL after it ([`restore`]); a restore drill does the same into a throwaway copy
//! ([`crate::backups::drills`]).
//!
//! This file is what the rest share: the object keys, the choice of what a restore reads and
//! retention reaches, and the rows of the base backups.

mod base;
mod restore;
mod routes;
pub mod service;
mod ship;

use std::collections::HashMap;

use sqlx::PgExecutor;
use time::{Duration, OffsetDateTime, UtcOffset};

use super::BackupTarget;
use crate::ids::DatabaseId;

pub use base::run as run_base;
pub(crate) use restore::drill_request;
pub use restore::{recovering, run as run_restore, set_recovered};
pub use routes::router;
pub use ship::run as run_shipping;
pub(crate) use ship::ship as ship_waiting;
#[cfg(test)]
pub(crate) use ship::shippable;

/// Postgres 17 and 18 name a segment by its timeline and position: 24 hex digits.
const SEGMENT_LEN: usize = 24;

// --- keys -------------------------------------------------------------------------------

fn root(target: &BackupTarget, database: DatabaseId) -> String {
	let prefix = target.prefix.as_str();
	let sep = if prefix.is_empty() || prefix.ends_with('/') {
		""
	} else {
		"/"
	};
	format!("{prefix}{sep}pitr/db-{database}/")
}

/// The archive of one copy of the data (see [`crate::databases::upgrade`]): a new cluster
/// names its segments like the old one did, so each has its own path.
fn copy_root(target: &BackupTarget, database: DatabaseId, generation: i64) -> String {
	match generation {
		0 => root(target, database),
		g => format!("{}g{g}/", root(target, database)),
	}
}

/// Where a database's WAL objects are: `<prefix>/pitr/db-{id}/wal/`, with `g{n}/` before
/// `wal/` after an upgrade.
#[must_use]
pub fn wal_prefix(target: &BackupTarget, database: DatabaseId, generation: i64) -> String {
	format!("{}wal/", copy_root(target, database, generation))
}

/// `<wal prefix><segment>.gz`.
#[must_use]
pub fn wal_key(
	target: &BackupTarget,
	database: DatabaseId,
	generation: i64,
	segment: &str,
) -> String {
	format!("{}{segment}.gz", wal_prefix(target, database, generation))
}

/// `<prefix>/pitr/db-{id}/base/<started_at>.tar.gz`, the start in UTC as `20261206T030000Z`.
#[must_use]
pub fn base_key(
	target: &BackupTarget,
	database: DatabaseId,
	generation: i64,
	started_at: OffsetDateTime,
) -> String {
	let t = started_at.to_offset(UtcOffset::UTC);
	format!(
		"{}base/{:04}{:02}{:02}T{:02}{:02}{:02}Z.tar.gz",
		copy_root(target, database, generation),
		t.year(),
		u8::from(t.month()),
		t.day(),
		t.hour(),
		t.minute(),
		t.second()
	)
}

/// A time as Postgres reads `recovery_target_time`: UTC, to the microsecond.
#[must_use]
pub fn target_time_setting(t: OffsetDateTime) -> String {
	let t = t.to_offset(UtcOffset::UTC);
	format!(
		"{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:06}+00",
		t.year(),
		u8::from(t.month()),
		t.day(),
		t.hour(),
		t.minute(),
		t.second(),
		t.microsecond()
	)
}

/// The position part of an archived file's name, which orders it: a segment's own name, or
/// the segment a `.backup` label belongs to. History files and anything else have none.
fn segment_head(name: &str) -> Option<&str> {
	let head = name.get(..SEGMENT_LEN)?;
	let hex = head.bytes().all(|b| matches!(b, b'0'..=b'9' | b'A'..=b'F'));
	(hex && (name.len() == SEGMENT_LEN || name[SEGMENT_LEN..].starts_with('.'))).then_some(head)
}

// --- what is stored ---------------------------------------------------------------------

/// A WAL object in the target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalObjectInfo {
	/// The file name Postgres archived it as.
	pub name: String,
	pub key: String,
	/// When Postgres completed the segment, as the shipper recorded it. `None` for an object
	/// that was not recorded, such as a label or one shipped by a restored control plane.
	pub completed_at: Option<OffsetDateTime>,
}

/// The WAL objects among `listed`, which is everything under [`wal_prefix`], with the
/// completion time of each that `completed` knows.
#[must_use]
pub fn wal_objects(
	prefix: &str,
	listed: &[super::s3::Listed],
	completed: &HashMap<String, OffsetDateTime>,
) -> Vec<WalObjectInfo> {
	let mut wal: Vec<WalObjectInfo> = listed
		.iter()
		.filter_map(|o| {
			let name = o.key.strip_prefix(prefix)?.strip_suffix(".gz")?;
			segment_head(name)?;
			Some(WalObjectInfo {
				name: name.to_owned(),
				key: o.key.clone(),
				completed_at: completed.get(name).copied(),
			})
		})
		.collect();
	wal.sort_by(|a, b| a.name.cmp(&b.name));
	wal
}

/// Lifecycle state of one base backup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[sqlx(type_name = "varchar", rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
pub enum BaseStatus {
	Queued,
	Running,
	Succeeded,
	Failed,
}

/// Row from `pitr_base_backups`.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct BaseBackup {
	pub id: i64,
	pub database_id: DatabaseId,
	pub status: BaseStatus,
	pub key: Option<String>,
	pub size: Option<i64>,
	pub sha256: Option<String>,
	/// The first WAL segment a restore from this base needs.
	pub start_segment: Option<String>,
	/// Tables the database had when the base backup started.
	pub source_tables: Option<i64>,
	pub error: Option<String>,
	pub started_at: OffsetDateTime,
	pub finished_at: Option<OffsetDateTime>,
}

macro_rules! columns {
	() => {
		"id, database_id, status, key, size, sha256, start_segment, source_tables, error,
		started_at, finished_at"
	};
}

/// A base backup a restore can start from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Base {
	pub id: i64,
	pub key: String,
	pub start_segment: String,
	pub finished_at: OffsetDateTime,
	/// Tables the database had when it started.
	pub source_tables: Option<i64>,
}

impl BaseBackup {
	/// The row as a [`Base`], when it succeeded and says where it starts.
	#[must_use]
	pub fn usable(&self) -> Option<Base> {
		if self.status != BaseStatus::Succeeded {
			return None;
		}
		Some(Base {
			id: self.id,
			key: self.key.clone()?,
			start_segment: self.start_segment.clone()?,
			finished_at: self.finished_at?,
			source_tables: self.source_tables,
		})
	}
}

pub async fn insert_base(
	db: impl PgExecutor<'_>,
	database: DatabaseId,
) -> Result<BaseBackup, sqlx::Error> {
	sqlx::query_as(concat!(
		"INSERT INTO pitr_base_backups (database_id, generation)
		SELECT id, generation FROM databases WHERE id = $1 RETURNING ",
		columns!()
	))
	.bind(database)
	.fetch_one(db)
	.await
}

pub async fn find_base(
	db: impl PgExecutor<'_>,
	id: i64,
) -> Result<Option<BaseBackup>, sqlx::Error> {
	sqlx::query_as(concat!(
		"SELECT ",
		columns!(),
		" FROM pitr_base_backups WHERE id = $1"
	))
	.bind(id)
	.fetch_optional(db)
	.await
}

/// A database's base backups, newest first.
pub async fn list_bases(
	db: impl PgExecutor<'_>,
	database: DatabaseId,
	limit: i64,
) -> Result<Vec<BaseBackup>, sqlx::Error> {
	sqlx::query_as(concat!(
		"SELECT ",
		columns!(),
		" FROM pitr_base_backups WHERE database_id = $1
			AND generation = (SELECT generation FROM databases WHERE id = $1)
		ORDER BY id DESC LIMIT $2"
	))
	.bind(database)
	.bind(limit)
	.fetch_all(db)
	.await
}

/// The succeeded base backups with their start, newest first.
pub async fn usable_bases(
	db: impl PgExecutor<'_>,
	database: DatabaseId,
) -> Result<Vec<Base>, sqlx::Error> {
	let rows: Vec<BaseBackup> = sqlx::query_as(concat!(
		"SELECT ",
		columns!(),
		" FROM pitr_base_backups
		WHERE database_id = $1 AND status = 'succeeded'
			AND generation = (SELECT generation FROM databases WHERE id = $1)
		ORDER BY finished_at DESC"
	))
	.bind(database)
	.fetch_all(db)
	.await?;
	Ok(rows.iter().filter_map(BaseBackup::usable).collect())
}

/// Whether a base backup of the database is queued or running. One that started long ago
/// belongs to a job that was lost, and does not hold the next one back.
pub async fn base_active(
	db: impl PgExecutor<'_>,
	database: DatabaseId,
) -> Result<bool, sqlx::Error> {
	sqlx::query_scalar(
		"SELECT EXISTS (SELECT 1 FROM pitr_base_backups
			WHERE database_id = $1 AND status IN ('queued', 'running')
				AND started_at > NOW() - INTERVAL '12 hours')",
	)
	.bind(database)
	.fetch_one(db)
	.await
}

pub(crate) async fn mark_base_running(db: impl PgExecutor<'_>, id: i64) -> Result<(), sqlx::Error> {
	// Queued before an upgrade, taken after it: it is of the copy that serves now.
	sqlx::query(
		"UPDATE pitr_base_backups b SET status = 'running', generation = d.generation
		FROM databases d WHERE b.id = $1 AND d.id = b.database_id",
	)
	.bind(id)
	.execute(db)
	.await?;
	Ok(())
}

pub(crate) async fn mark_base_succeeded(
	db: impl PgExecutor<'_>,
	id: i64,
	key: &str,
	size: i64,
	sha256: &str,
	start_segment: &str,
) -> Result<(), sqlx::Error> {
	sqlx::query(
		"UPDATE pitr_base_backups SET status = 'succeeded', key = $2, size = $3, sha256 = $4,
			start_segment = $5, finished_at = NOW() WHERE id = $1",
	)
	.bind(id)
	.bind(key)
	.bind(size)
	.bind(sha256)
	.bind(start_segment)
	.execute(db)
	.await?;
	Ok(())
}

/// Reflects a failed or cancelled `PitrBase` job on its row; a finished one is left alone.
pub async fn fail_base(
	db: impl PgExecutor<'_>,
	id: i64,
	message: &str,
) -> Result<sqlx::postgres::PgQueryResult, sqlx::Error> {
	sqlx::query(
		"UPDATE pitr_base_backups SET status = 'failed', error = $2, finished_at = NOW()
		WHERE id = $1 AND status IN ('queued', 'running')",
	)
	.bind(id)
	.bind(message)
	.execute(db)
	.await
}

// --- planning ---------------------------------------------------------------------------

/// Why a restore to a time cannot be made, in words for the database owner.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PlanError {
	#[error("there is no base backup to restore from yet")]
	NoBase,
	#[error("that time is before the oldest base backup that is kept ({0})")]
	BeforeFirstBase(String),
	#[error("that time is after the newest WAL that was archived ({0})")]
	AfterArchive(String),
	#[error("no WAL has been archived yet")]
	NothingArchived,
	#[error("the archive does not yet reach past the base backup ({0})")]
	NotYet(String),
	#[error("the WAL archive is missing {0}, which the base backup starts at")]
	MissingWal(String),
	#[error("the WAL archive has a gap after {0}")]
	Gap(String),
}

fn show(t: OffsetDateTime) -> String {
	t.format(&time::format_description::well_known::Rfc3339)
		.unwrap_or_default()
}

/// What a restore to a time reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
	pub base: Base,
	pub wal: Vec<WalObjectInfo>,
	/// The target is at or past the end of the archive: the server replays all of it and
	/// promotes, with no target time to reach.
	pub to_end: bool,
}

/// The segment after `name` with 16 MiB segments: the last digits count up to `FF`, then the
/// middle ones do. `None` for a name that is not a plain segment.
fn next_segment(name: &str) -> Option<String> {
	if name.len() != SEGMENT_LEN {
		return None;
	}
	let part = |range: std::ops::Range<usize>| u32::from_str_radix(name.get(range)?, 16).ok();
	let (timeline, high, low) = (part(0..8)?, part(8..16)?, part(16..24)?);
	let (high, low) = if low >= 0xFF {
		(high.checked_add(1)?, 0)
	} else {
		(high, low + 1)
	};
	Some(format!("{timeline:08X}{high:08X}{low:08X}"))
}

/// Checks that `target` lies in the window the archive covers: not before the oldest base
/// backup (newest first in `bases`), not after the newest WAL.
///
/// # Errors
/// [`PlanError`] saying which side it falls off.
pub fn check_window(
	bases: &[Base],
	archived_until: Option<OffsetDateTime>,
	target: OffsetDateTime,
) -> Result<(), PlanError> {
	let oldest = bases
		.iter()
		.map(|b| b.finished_at)
		.min()
		.ok_or(PlanError::NoBase)?;
	if target < oldest {
		return Err(PlanError::BeforeFirstBase(show(oldest)));
	}
	match archived_until {
		None => Err(PlanError::NothingArchived),
		Some(until) if target > until => Err(PlanError::AfterArchive(show(until))),
		Some(_) => Ok(()),
	}
}

/// The newest base backup that finished by `target`, and the WAL from its start segment up to
/// the segment the target falls in: through the first one completed after `target`, and the
/// next, which holds the commit that tells the server it got there. `wal` is sorted by name, as
/// [`wal_objects`] gives it. Segments are chosen by sequence and completion time, never by
/// when they reached the target, which an outage can put long after.
///
/// # Errors
/// [`PlanError`] when the target is outside the archive, the WAL after the base is gone or
/// has a gap.
pub fn plan(
	bases: &[Base],
	wal: &[WalObjectInfo],
	archived_until: Option<OffsetDateTime>,
	target: OffsetDateTime,
) -> Result<Plan, PlanError> {
	check_window(bases, archived_until, target)?;
	let base = bases
		.iter()
		.filter(|b| b.finished_at <= target)
		.max_by_key(|b| b.finished_at)
		.ok_or(PlanError::NoBase)?;
	let start = base.start_segment.as_str();
	let mut chosen: Vec<WalObjectInfo> = Vec::new();
	let mut past = false;
	for w in wal
		.iter()
		.filter(|w| w.name.len() == SEGMENT_LEN && w.name.as_str() >= start)
	{
		match chosen.last() {
			None if w.name != start => return Err(PlanError::MissingWal(start.to_owned())),
			Some(last) if next_segment(&last.name).as_deref() != Some(w.name.as_str()) => {
				return Err(PlanError::Gap(last.name.clone()));
			}
			_ => {}
		}
		chosen.push(w.clone());
		if past {
			break;
		}
		past = w.completed_at.is_some_and(|c| c > target);
	}
	if chosen.is_empty() {
		return Err(PlanError::MissingWal(start.to_owned()));
	}
	Ok(Plan {
		base: base.clone(),
		wal: chosen,
		to_end: archived_until.is_some_and(|until| target >= until),
	})
}

impl Plan {
	/// The WAL after the last chosen segment, up to the first gap in the archive. A restore
	/// that stopped for want of WAL before its target reads these on: the choice above goes by
	/// the completion times recorded for the segments, and a spool that stalled records them
	/// later than the segments completed, so the target can lie in WAL the choice left out.
	#[must_use]
	pub fn further_wal(&self, wal: &[WalObjectInfo]) -> Vec<WalObjectInfo> {
		let mut last = self.wal.last().map(|w| w.name.as_str());
		let mut more = Vec::new();
		for w in wal.iter().filter(|w| w.name.len() == SEGMENT_LEN) {
			let Some(prev) = last else { break };
			if w.name.as_str() <= prev {
				continue;
			}
			if next_segment(prev).as_deref() != Some(w.name.as_str()) {
				break;
			}
			more.push(w.clone());
			last = Some(w.name.as_str());
		}
		more
	}
}

/// What retention removes from the target and the table.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Expired {
	pub bases: Vec<Base>,
	pub wal_keys: Vec<String>,
	/// The start segment of the oldest kept base: what orders before it is expired.
	pub before: Option<String>,
}

/// Keeps the newest `keep` base backups of `bases` and the WAL they need: the objects that
/// order before the oldest kept base's start are expired with the bases beyond `keep`.
/// History files are tiny and never expire.
#[must_use]
pub fn expired(bases: &[Base], keep: usize, wal: &[WalObjectInfo]) -> Expired {
	let mut newest_first: Vec<&Base> = bases.iter().collect();
	newest_first.sort_by_key(|b| std::cmp::Reverse(b.finished_at));
	let keep = keep.max(1);
	let Some(oldest_kept) = newest_first.get(keep.min(newest_first.len()).saturating_sub(1)) else {
		return Expired::default();
	};
	let start = oldest_kept.start_segment.as_str();
	Expired {
		bases: newest_first
			.iter()
			.skip(keep)
			.map(|b| (*b).clone())
			.collect(),
		wal_keys: wal
			.iter()
			.filter(|w| segment_head(&w.name).is_some_and(|head| head < start))
			.map(|w| w.key.clone())
			.collect(),
		before: Some(start.to_owned()),
	}
}

/// When a base backup of a database is due: it has none yet, it was turned on after the newest
/// started (the WAL in between is missing, so the old ones do not reach it), or its schedule
/// has come round since the newest started. A database whose base backups since it was turned
/// on all failed retries after [`FIRST_RETRY`].
#[must_use]
pub fn base_due(
	schedule: &str,
	newest_started: Option<OffsetDateTime>,
	enabled_at: Option<OffsetDateTime>,
	any_succeeded_since: bool,
	now: OffsetDateTime,
) -> bool {
	let Some(started) = newest_started else {
		return true;
	};
	if enabled_at.is_some_and(|enabled| started < enabled) {
		return true;
	}
	if !any_succeeded_since {
		return now - started >= FIRST_RETRY;
	}
	super::next_run(schedule, started).is_ok_and(|next| next <= now)
}

/// How long to wait before a database that has no base backup yet tries again.
pub const FIRST_RETRY: Duration = Duration::minutes(15);

/// The time a drill replays to: the end of the archive, so that it does not stop short of what
/// was committed and cannot ask for a time after the last commit.
///
/// # Errors
/// [`PlanError`] when no WAL was archived, or none since the oldest base backup finished.
pub fn drill_target(
	bases: &[Base],
	archived_until: Option<OffsetDateTime>,
) -> Result<OffsetDateTime, PlanError> {
	let oldest = bases
		.iter()
		.map(|b| b.finished_at)
		.min()
		.ok_or(PlanError::NoBase)?;
	let until = archived_until.ok_or(PlanError::NothingArchived)?;
	if until < oldest {
		return Err(PlanError::NotYet(show(oldest)));
	}
	Ok(until)
}

/// What a drill reads: the newest base backup and all the WAL after it, up to the end of the
/// archive as it is now. The drill row's own target was the end when it was queued, and the
/// archive may have moved on since, which would make a time that is no longer the end.
///
/// # Errors
/// [`PlanError`] as for [`drill_target`] and [`plan`].
pub fn drill_plan(
	bases: &[Base],
	wal: &[WalObjectInfo],
	archived_until: Option<OffsetDateTime>,
) -> Result<Plan, PlanError> {
	let end = drill_target(bases, archived_until)?;
	plan(bases, wal, archived_until, end)
}

#[cfg(test)]
mod archive_tests;
#[cfg(test)]
mod live;
#[cfg(test)]
mod tests;
