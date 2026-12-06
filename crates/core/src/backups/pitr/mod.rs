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

use sqlx::PgExecutor;
use time::{Duration, OffsetDateTime, UtcOffset};

use super::BackupTarget;
use crate::ids::DatabaseId;

pub use base::run as run_base;
pub(crate) use restore::drill_request;
pub use restore::{recovering, run as run_restore, set_recovered};
pub use routes::router;
pub use ship::run as run_shipping;

/// A segment is shipped and listed some time after Postgres completes it, and the listing
/// only knows when it was stored. A restore reads the segments stored up to this long after
/// the target, so the one the target falls in is among them.
pub const STORED_LATER: Duration = Duration::minutes(10);
/// A restore drill replays to this long before now, so the WAL it needs has been shipped.
pub const DRILL_BEHIND: Duration = Duration::minutes(5);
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

/// Where a database's WAL objects are: `<prefix>/pitr/db-{id}/wal/`.
#[must_use]
pub fn wal_prefix(target: &BackupTarget, database: DatabaseId) -> String {
	format!("{}wal/", root(target, database))
}

/// `<prefix>/pitr/db-{id}/wal/<segment>.gz`.
#[must_use]
pub fn wal_key(target: &BackupTarget, database: DatabaseId, segment: &str) -> String {
	format!("{}{segment}.gz", wal_prefix(target, database))
}

/// `<prefix>/pitr/db-{id}/base/<started_at>.tar.gz`, the start in UTC as `20261206T030000Z`.
#[must_use]
pub fn base_key(target: &BackupTarget, database: DatabaseId, started_at: OffsetDateTime) -> String {
	let t = started_at.to_offset(UtcOffset::UTC);
	format!(
		"{}base/{:04}{:02}{:02}T{:02}{:02}{:02}Z.tar.gz",
		root(target, database),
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
	/// When the target stored it.
	pub stored_at: OffsetDateTime,
}

/// The WAL objects among `listed`, which is everything under [`wal_prefix`].
#[must_use]
pub fn wal_objects(prefix: &str, listed: &[super::s3::Listed]) -> Vec<WalObjectInfo> {
	let mut wal: Vec<WalObjectInfo> = listed
		.iter()
		.filter_map(|o| {
			let name = o.key.strip_prefix(prefix)?.strip_suffix(".gz")?;
			segment_head(name)?;
			Some(WalObjectInfo {
				name: name.to_owned(),
				key: o.key.clone(),
				stored_at: o.last_modified,
			})
		})
		.collect();
	wal.sort_by(|a, b| a.name.cmp(&b.name));
	wal
}

/// Lifecycle state of one base backup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, serde::Serialize, serde::Deserialize)]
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
		"INSERT INTO pitr_base_backups (database_id) VALUES ($1) RETURNING ",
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
		" FROM pitr_base_backups WHERE database_id = $1 ORDER BY id DESC LIMIT $2"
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
		WHERE database_id = $1 AND status = 'succeeded' ORDER BY finished_at DESC"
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
	sqlx::query("UPDATE pitr_base_backups SET status = 'running' WHERE id = $1")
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

/// The newest base backup that finished by `target` and every WAL segment from its start on
/// that was stored up to [`STORED_LATER`] after `target`. `wal` is sorted by name, as
/// [`wal_objects`] gives it. Segments after the target are harmless: the server stops at the
/// time.
///
/// # Errors
/// [`PlanError`] when the target is outside the archive or the WAL after the base is gone.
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
	let wal: Vec<WalObjectInfo> = wal
		.iter()
		.filter(|w| {
			segment_head(&w.name).is_some_and(|head| w.name == head && head >= start)
				&& w.stored_at <= target + STORED_LATER
		})
		.cloned()
		.collect();
	if wal.first().is_none_or(|w| w.name != start) {
		return Err(PlanError::MissingWal(start.to_owned()));
	}
	Ok(Plan {
		base: base.clone(),
		wal,
	})
}

/// What retention removes from the target and the table.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Expired {
	pub bases: Vec<Base>,
	pub wal_keys: Vec<String>,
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
	}
}

/// When the base backups of a database are next due: it has none yet, or its schedule has come
/// round since the newest started. A database that never had one to show retries a failed first
/// attempt after [`FIRST_RETRY`].
#[must_use]
pub fn base_due(
	schedule: &str,
	newest_started: Option<OffsetDateTime>,
	any_succeeded: bool,
	now: OffsetDateTime,
) -> bool {
	let Some(started) = newest_started else {
		return true;
	};
	if !any_succeeded {
		return now - started >= FIRST_RETRY;
	}
	super::next_run(schedule, started).is_ok_and(|next| next <= now)
}

/// How long to wait before a database that has no base backup yet tries again.
pub const FIRST_RETRY: Duration = Duration::minutes(15);

/// The time a drill replays to: [`DRILL_BEHIND`] before `now`, and never after the WAL that
/// was archived.
///
/// # Errors
/// [`PlanError`] when no base backup finished by then yet, or no WAL was archived.
pub fn drill_target(
	bases: &[Base],
	archived_until: Option<OffsetDateTime>,
	now: OffsetDateTime,
) -> Result<OffsetDateTime, PlanError> {
	let oldest = bases
		.iter()
		.map(|b| b.finished_at)
		.min()
		.ok_or(PlanError::NoBase)?;
	let until = archived_until.ok_or(PlanError::NothingArchived)?;
	let target = (now - DRILL_BEHIND).min(until);
	if target < oldest {
		return Err(PlanError::NotYet(show(oldest)));
	}
	Ok(target)
}

#[cfg(test)]
mod live;
#[cfg(test)]
mod tests;
