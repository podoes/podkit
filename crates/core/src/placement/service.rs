//! Loads the candidates for [`super::decide`] and resolves what a create call asked for.

use sqlx::PgPool;

use super::{Candidate, DEFAULT_CPU, DEFAULT_MEMORY_MB, Policy, Requirements, Where, decide};
use crate::error::{AppResult, ServerError};
use crate::ids::{EnvironmentId, ServerId, TeamId};
use crate::scope;
use crate::servers::Server;
use crate::servers::health::State;

/// Where a new resource goes, and for `spread` and `binpack` why.
#[derive(Debug, Clone)]
pub struct Placed {
	pub server: Server,
	pub policy: Policy,
	pub why: Option<String>,
}

#[derive(sqlx::FromRow)]
struct Row {
	id: ServerId,
	name: String,
	health: Option<String>,
	draining: bool,
	memory_mb: Option<i64>,
	cpu_threads: Option<i64>,
	gpus: i64,
	reserved_memory_mb: i64,
	reserved_cpu: f64,
	mem_used: Option<i64>,
	mem_total: Option<i64>,
}

/// The environment's pool, limited to servers the team may use (its own and the granted ones),
/// with what is already reserved on each. A resource without limits counts as
/// [`DEFAULT_MEMORY_MB`] and [`DEFAULT_CPU`]; stacks have no limits and count that way too.
///
/// # Errors
/// The query fails.
pub async fn candidates(
	db: &PgPool,
	team: TeamId,
	environment: EnvironmentId,
) -> Result<Vec<Candidate>, sqlx::Error> {
	let rows = sqlx::query_as::<_, Row>(
		"SELECT s.id, s.name, s.health, s.draining_since IS NOT NULL AS draining,
			(s.hardware->'memory'->>'total_mb')::BIGINT AS memory_mb,
			(s.hardware->'cpu'->>'threads')::BIGINT AS cpu_threads,
			COALESCE(jsonb_array_length(s.hardware->'gpus'), 0)::BIGINT AS gpus,
			r.memory AS reserved_memory_mb, r.cpu AS reserved_cpu,
			m.mem_used, m.mem_total
		FROM servers s
		JOIN environment_servers p ON p.server_id = s.id AND p.environment_id = $2
		CROSS JOIN LATERAL (
			SELECT COALESCE(SUM(memory), 0)::BIGINT AS memory, COALESCE(SUM(cpu), 0)::FLOAT8 AS cpu
			FROM (
				SELECT COALESCE(memory_limit_mb, $3::INTEGER) AS memory, COALESCE(cpu_limit::FLOAT8, $4::FLOAT8) AS cpu
					FROM applications WHERE server_id = s.id
				UNION ALL
				SELECT COALESCE(memory_limit_mb, $3::INTEGER), COALESCE(cpu_limit::FLOAT8, $4::FLOAT8)
					FROM databases WHERE server_id = s.id
				UNION ALL
				SELECT COALESCE(memory_limit_mb, $3::INTEGER), $4::FLOAT8 FROM models WHERE server_id = s.id
				UNION ALL
				SELECT $3::INTEGER, $4::FLOAT8 FROM stacks WHERE server_id = s.id
			) x
		) r
		LEFT JOIN LATERAL (
			SELECT mem_used, mem_total FROM server_metrics
			WHERE server_id = s.id AND NOT rollup ORDER BY at DESC LIMIT 1
		) m ON TRUE
		WHERE s.team_id = $1
			OR EXISTS (SELECT 1 FROM server_grants g WHERE g.server_id = s.id AND g.team_id = $1)
		ORDER BY s.id",
	)
	.bind(team)
	.bind(environment)
	.bind(i32::try_from(DEFAULT_MEMORY_MB).unwrap_or(i32::MAX))
	.bind(DEFAULT_CPU)
	.fetch_all(db)
	.await?;
	Ok(rows.into_iter().map(Candidate::from).collect())
}

impl From<Row> for Candidate {
	fn from(r: Row) -> Self {
		let live = match (r.mem_used, r.mem_total) {
			#[allow(clippy::cast_precision_loss, reason = "a byte count far below 2^52")]
			(Some(used), Some(total)) if total > 0 => Some(used as f64 / total as f64),
			_ => None,
		};
		Self {
			id: r.id,
			name: r.name,
			health: r
				.health
				.as_deref()
				.and_then(State::parse)
				.unwrap_or(State::Down),
			draining: r.draining,
			memory_mb: r.memory_mb.and_then(|v| u64::try_from(v).ok()),
			cpu_threads: r.cpu_threads.and_then(|v| u32::try_from(v).ok()),
			gpus: u32::try_from(r.gpus).unwrap_or(0),
			reserved_memory_mb: u64::try_from(r.reserved_memory_mb).unwrap_or(0),
			reserved_cpu: r.reserved_cpu,
			live_memory: live,
		}
	}
}

/// Turns what a create call asked for into a server.
///
/// # Errors
/// `Validation` for `Auto(Pinned)`; `ServerNotFound` for a server the team neither owns nor
/// was granted; `Conflict` for a draining one, or with the constraint when nothing in the
/// pool fits.
pub async fn resolve(
	db: &PgPool,
	team: TeamId,
	environment: EnvironmentId,
	place: Where,
	need: Requirements,
) -> AppResult<Placed> {
	match place {
		Where::Server(id) => {
			let server = scope::placeable_server(db, team, id).await?;
			crate::moves::ensure_open(db, &server).await?;
			Ok(Placed {
				server,
				policy: Policy::Pinned,
				why: None,
			})
		}
		Where::Auto(Policy::Pinned) => Err(ServerError::Validation(
			"Pick a server, or let the pool choose with placement spread or binpack.".to_string(),
		)),
		Where::Auto(policy) => {
			let pool = candidates(db, team, environment).await?;
			let choice = decide(&pool, &need, policy).map_err(|e| ServerError::Conflict(e.0))?;
			let server = scope::placeable_server(db, team, choice.server).await?;
			Ok(Placed {
				server,
				policy,
				why: Some(choice.why),
			})
		}
	}
}

/// What the resource needs: its limits, or the defaults a resource without limits counts as.
#[must_use]
pub fn need(memory_limit_mb: Option<i32>, cpu_limit: Option<f64>) -> Requirements {
	Requirements {
		memory_mb: memory_limit_mb
			.and_then(|m| u64::try_from(m).ok())
			.unwrap_or(DEFAULT_MEMORY_MB),
		cpu: cpu_limit.unwrap_or(DEFAULT_CPU),
		gpu: false,
	}
}

/// The kinds of resource that keep how they were placed.
#[derive(Debug, Clone, Copy)]
pub enum Kind {
	Application,
	Database,
	Stack,
}

/// Keeps `placement` and the reasons on a new resource. A pinned one has nothing to keep.
///
/// # Errors
/// The query fails.
pub async fn remember(
	db: &PgPool,
	kind: Kind,
	id: i64,
	placed: &Placed,
) -> Result<(), sqlx::Error> {
	if placed.policy == Policy::Pinned {
		return Ok(());
	}
	let sql = match kind {
		Kind::Application => {
			"UPDATE applications SET placement = $2, placement_why = $3 WHERE id = $1"
		}
		Kind::Database => "UPDATE databases SET placement = $2, placement_why = $3 WHERE id = $1",
		Kind::Stack => "UPDATE stacks SET placement = $2, placement_why = $3 WHERE id = $1",
	};
	sqlx::query(sql)
		.bind(id)
		.bind(placed.policy.as_str())
		.bind(placed.why.as_deref())
		.execute(db)
		.await?;
	Ok(())
}

/// How a resource was placed, for its page: `None` for a pinned one.
///
/// # Errors
/// The query fails.
pub async fn why(
	db: &PgPool,
	kind: Kind,
	id: i64,
) -> Result<Option<(Policy, String)>, sqlx::Error> {
	let sql = match kind {
		Kind::Application => "SELECT placement, placement_why FROM applications WHERE id = $1",
		Kind::Database => "SELECT placement, placement_why FROM databases WHERE id = $1",
		Kind::Stack => "SELECT placement, placement_why FROM stacks WHERE id = $1",
	};
	let row: Option<(String, Option<String>)> =
		sqlx::query_as(sql).bind(id).fetch_optional(db).await?;
	Ok(row.and_then(|(policy, why)| Some((Policy::parse(&policy)?, why?))))
}
