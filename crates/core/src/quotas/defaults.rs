//! The instance's default limits: what a team that is not the administrator's starts with, and
//! the container limits a resource gets when its team has a CPU or memory limit and the
//! request names none (see [`super::required`]).
//!
//! They are rows of `instance_settings` (`quota_default.<kind>`: a number or `unlimited`;
//! `container_default.cpu_millis`, `container_default.memory_mb`). A key that was never saved
//! reads as the factory value, so a fresh install is protected without anyone visiting the
//! page. Changing a default changes nothing for a team that exists: [`apply`] copies the
//! limits once, when the team is made, and from then on they are the team's own rows.

use std::collections::BTreeMap;

use sqlx::{PgConnection, PgExecutor};

use super::guard;
use super::service::{Limits, is_instance_admin};
use super::{QuotaKind, Source};
use crate::audit::{self, Diff, Target};
use crate::error::{AppResult, ServerError};
use crate::ids::{TeamId, UserId};
use crate::state::AppState;

const LIMIT_PREFIX: &str = "quota_default.";
const CPU_KEY: &str = "container_default.cpu_millis";
const MEMORY_KEY: &str = "container_default.memory_mb";
const BUILD_CPU_KEY: &str = "container_default.build_cpu_millis";
const BUILD_MEMORY_KEY: &str = "container_default.build_memory_mb";
const UNLIMITED: &str = "unlimited";

/// What a fresh install gives a new team. `None` is no limit: stacks and previews start
/// unlimited.
pub const FACTORY: [(QuotaKind, Option<i64>); 11] = [
	(QuotaKind::Applications, Some(10)),
	(QuotaKind::Databases, Some(3)),
	(QuotaKind::Models, Some(0)),
	(QuotaKind::Stacks, None),
	(QuotaKind::Previews, None),
	(QuotaKind::CpuMillis, Some(2_000)),
	(QuotaKind::MemoryMb, Some(4_096)),
	(QuotaKind::DiskMb, Some(20_480)),
	(QuotaKind::Gpus, Some(0)),
	(QuotaKind::ModelTokens, Some(0)),
	(QuotaKind::BuildMinutes, Some(300)),
];

/// The most CPU a default container limit may name, in thousandths of a core.
const MAX_CPU_MILLIS: i64 = 256_000;
/// The least and most memory a default container limit may name, in MB.
const MEMORY_RANGE: std::ops::RangeInclusive<i64> = 64..=4_194_304;

/// The limits a container gets when it names none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Container {
	/// In thousandths of a core.
	pub cpu_millis: i64,
	/// In MB.
	pub memory_mb: i64,
	/// The most CPU a build of a limited team may use, in thousandths of a core.
	pub build_cpu_millis: i64,
	/// The most memory a build of a limited team may use, in MB.
	pub build_memory_mb: i64,
}

/// A container limit of half a core and 512 MB, and builds capped at 2 cores and 4 GB.
pub const FACTORY_CONTAINER: Container = Container {
	cpu_millis: 500,
	memory_mb: 512,
	build_cpu_millis: 2_000,
	build_memory_mb: 4_096,
};

/// Everything the administrator can set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Defaults {
	/// What a new team starts with; a kind that is not in it starts with no limit.
	pub limits: Limits,
	/// What a container is given when its team is limited and it names no limit.
	pub container: Container,
}

/// A change to the defaults: what is left out stays as it is.
#[derive(Debug, Clone, Default)]
pub struct Change {
	/// `Some(limit)` or `None` for no limit, per kind.
	pub limits: BTreeMap<QuotaKind, Option<i64>>,
	/// In thousandths of a core.
	pub cpu_millis: Option<i64>,
	/// In MB.
	pub memory_mb: Option<i64>,
	/// In thousandths of a core.
	pub build_cpu_millis: Option<i64>,
	/// In MB.
	pub build_memory_mb: Option<i64>,
}

/// The defaults now: the factory values with what the administrator saved on top.
///
/// # Errors
/// Database failures only.
pub async fn load(db: impl PgExecutor<'_>) -> Result<Defaults, sqlx::Error> {
	let rows: Vec<(String, String)> = sqlx::query_as(
		"SELECT key, value FROM instance_settings
		WHERE key LIKE 'quota\\_default.%' OR key LIKE 'container\\_default.%'",
	)
	.fetch_all(db)
	.await?;
	let mut limits: Limits = FACTORY
		.iter()
		.filter_map(|&(kind, limit)| limit.map(|l| (kind, l)))
		.collect();
	let mut container = FACTORY_CONTAINER;
	for (key, value) in rows {
		if let Some(kind) = key.strip_prefix(LIMIT_PREFIX).and_then(QuotaKind::parse) {
			if value == UNLIMITED {
				limits.remove(&kind);
			} else if let Ok(limit) = value.parse::<i64>() {
				limits.insert(kind, limit);
			}
		} else if let Ok(n) = value.parse::<i64>() {
			match key.as_str() {
				CPU_KEY => container.cpu_millis = n,
				MEMORY_KEY => container.memory_mb = n,
				BUILD_CPU_KEY => container.build_cpu_millis = n,
				BUILD_MEMORY_KEY => container.build_memory_mb = n,
				_ => {}
			}
		}
	}
	Ok(Defaults { limits, container })
}

/// Gives a team that was just made the default limits, as rows marked `default`.
///
/// # Errors
/// Database failures only.
pub async fn apply(conn: &mut PgConnection, team: TeamId) -> Result<(), sqlx::Error> {
	let defaults = load(&mut *conn).await?;
	for (kind, limit) in defaults.limits {
		sqlx::query(
			"INSERT INTO team_quotas (team_id, kind, hard_limit, source) VALUES ($1, $2, $3, $4)
			ON CONFLICT (team_id, kind) DO NOTHING",
		)
		.bind(team.0)
		.bind(kind.key())
		.bind(limit)
		.bind(Source::Default.key())
		.execute(&mut *conn)
		.await?;
	}
	Ok(())
}

/// Saves a change of the defaults, for the instance administrator, and returns them as they
/// are now.
///
/// # Errors
/// `Forbidden` for anyone but the instance administrator; `Validation` for a negative limit
/// or a container limit out of range.
pub async fn save(s: &AppState, user: UserId, change: Change) -> AppResult<Defaults> {
	if !is_instance_admin(&s.db, user).await? {
		return Err(ServerError::Forbidden);
	}
	if let Some((kind, _)) = change.limits.iter().find(|(_, l)| l.is_some_and(|l| l < 0)) {
		return Err(ServerError::Validation(format!(
			"The default for {} cannot be negative.",
			kind.noun()
		)));
	}
	let min_cpu_millis = guard::cpu_millis_of("a default", proto::MIN_CPU_CORES)?;
	for cpu in [change.cpu_millis, change.build_cpu_millis]
		.into_iter()
		.flatten()
	{
		if !(min_cpu_millis..=MAX_CPU_MILLIS).contains(&cpu) {
			return Err(ServerError::Validation(format!(
				"A default CPU limit must be between {} and 256 cores.",
				proto::MIN_CPU_CORES
			)));
		}
	}
	for memory in [change.memory_mb, change.build_memory_mb]
		.into_iter()
		.flatten()
	{
		if !MEMORY_RANGE.contains(&memory) {
			return Err(ServerError::Validation(
				"A default memory limit must be between 64 MB and 4 TB.".to_owned(),
			));
		}
	}
	let before = load(&s.db).await?;
	let mut tx = s.db.begin().await?;
	let mut diff = Diff::new();
	for (&kind, &limit) in &change.limits {
		put(
			&mut tx,
			&format!("{LIMIT_PREFIX}{}", kind.key()),
			&limit.map_or_else(|| UNLIMITED.to_owned(), |l| l.to_string()),
		)
		.await?;
		diff = diff.changed(kind.key(), before.limits.get(&kind).copied(), limit);
	}
	if let Some(cpu) = change.cpu_millis {
		put(&mut tx, CPU_KEY, &cpu.to_string()).await?;
		diff = diff.changed("container_cpu_millis", before.container.cpu_millis, cpu);
	}
	if let Some(memory) = change.memory_mb {
		put(&mut tx, MEMORY_KEY, &memory.to_string()).await?;
		diff = diff.changed("container_memory_mb", before.container.memory_mb, memory);
	}
	if let Some(cpu) = change.build_cpu_millis {
		put(&mut tx, BUILD_CPU_KEY, &cpu.to_string()).await?;
		diff = diff.changed("build_cpu_millis", before.container.build_cpu_millis, cpu);
	}
	if let Some(memory) = change.build_memory_mb {
		put(&mut tx, BUILD_MEMORY_KEY, &memory.to_string()).await?;
		diff = diff.changed("build_memory_mb", before.container.build_memory_mb, memory);
	}
	tx.commit().await?;
	if let Some(team) = crate::teams::list_for_user(&s.db, user).await?.first() {
		audit::log(
			&s.db,
			user,
			team.id,
			"quota.defaults",
			Target::none("instance"),
			diff,
		)
		.await;
	}
	Ok(load(&s.db).await?)
}

async fn put(tx: &mut PgConnection, key: &str, value: &str) -> Result<(), sqlx::Error> {
	sqlx::query(
		"INSERT INTO instance_settings (key, value) VALUES ($1, $2)
		ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = NOW()",
	)
	.bind(key)
	.bind(value)
	.execute(tx)
	.await?;
	Ok(())
}
