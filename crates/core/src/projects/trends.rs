//! The last day of an environment, for the charts on its page: requests to its applications,
//! the memory of each resource, when its databases were last backed up and which servers it is
//! on. Read only. What the caller may not read is left out.

use std::collections::HashMap;

use sqlx::PgPool;
use time::{Duration, OffsetDateTime};

use super::overview::{Readable, ResourceKind};
use crate::auth::permission::{Action, Resource, authorize};
use crate::error::AppResult;
use crate::ids::{DatabaseId, EnvironmentId, TeamId, UserId};

/// How far back the series go. Raw samples are kept this long.
pub const WINDOW: Duration = Duration::hours(24);
/// The width of one point of a series.
pub const BUCKET_SECS: i64 = 1800;

#[derive(Debug, Clone, Default)]
pub struct Trends {
	/// `(bucket start, requests per second)` over all the applications, oldest first; empty
	/// when no proxy reported any.
	pub requests: Vec<(i64, f64)>,
	/// `(bucket start, bytes)` of each resource that was sampled, oldest first.
	pub memory: HashMap<(ResourceKind, i64), Vec<(i64, f64)>>,
	/// The last successful backup of each database that has one; `None` without `read backup`.
	pub backups: Option<HashMap<DatabaseId, OffsetDateTime>>,
	/// Names of the servers the resources are on; empty without `read server`.
	pub servers: Vec<String>,
}

/// The resources of environment `$1` of team `$2`, the kinds chosen by `$3` to `$6`.
const RESOURCES: &str = "WITH res AS (
	SELECT r.kind, r.id, r.server_id FROM (
		SELECT 'application' AS kind, id, server_id, project_id, environment_id FROM applications WHERE $3
		UNION ALL
		SELECT 'database', id, server_id, project_id, environment_id FROM databases WHERE $4
		UNION ALL
		SELECT 'model', id, server_id, project_id, environment_id FROM models WHERE $5
		UNION ALL
		SELECT 'stack', id, server_id, project_id, environment_id FROM stacks WHERE $6
	) r
	JOIN projects p ON p.id = r.project_id
	WHERE r.environment_id = $1 AND p.team_id = $2
)";

/// The trends of one environment; needs `read project`. An environment of another team is
/// empty.
///
/// # Errors
/// `Forbidden` without `read project`; the database rejects a read.
pub async fn load(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	environment: EnvironmentId,
) -> AppResult<Trends> {
	authorize(db, user, team, Action::Read, Resource::Project).await?;
	let can = async |resource| {
		authorize(db, user, team, Action::Read, resource)
			.await
			.is_ok()
	};
	let may = Readable::by(db, user, team).await;
	let since = OffsetDateTime::now_utc() - WINDOW;
	let memory = memory(db, team, environment, may, since).await?;
	let requests = if may.applications {
		requests(db, team, environment, since).await?
	} else {
		Vec::new()
	};

	let backups = if may.databases && can(Resource::Backup).await {
		let rows = sqlx::query_as::<_, (DatabaseId, OffsetDateTime)>(
			"SELECT b.database_id, MAX(b.finished_at)
			FROM backups b
			JOIN databases d ON d.id = b.database_id
			JOIN projects p ON p.id = d.project_id
			WHERE d.environment_id = $1 AND p.team_id = $2
				AND b.status = 'succeeded' AND b.finished_at IS NOT NULL
			GROUP BY b.database_id",
		)
		.bind(environment)
		.bind(team)
		.fetch_all(db)
		.await?;
		Some(rows.into_iter().collect())
	} else {
		None
	};

	let servers = if can(Resource::Server).await {
		let sql = format!(
			"{RESOURCES}
			SELECT s.name::TEXT FROM servers s WHERE s.id IN (SELECT server_id FROM res) ORDER BY 1"
		);
		sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql))
			.bind(environment)
			.bind(team)
			.bind(may.applications)
			.bind(may.databases)
			.bind(may.models)
			.bind(may.stacks)
			.fetch_all(db)
			.await?
	} else {
		Vec::new()
	};

	Ok(Trends {
		requests,
		memory,
		backups,
		servers,
	})
}

/// The memory of each resource of the environment, per bucket.
async fn memory(
	db: &PgPool,
	team: TeamId,
	environment: EnvironmentId,
	may: Readable,
	since: OffsetDateTime,
) -> Result<HashMap<(ResourceKind, i64), Vec<(i64, f64)>>, sqlx::Error> {
	let sql = format!(
		"{RESOURCES}
		SELECT r.kind, r.id,
			EXTRACT(EPOCH FROM date_bin(make_interval(secs => $8), m.at, TIMESTAMPTZ '2000-01-01'))::BIGINT,
			AVG(m.mem)::FLOAT8
		FROM res r JOIN resource_metrics m ON m.kind = r.kind AND m.resource_id = r.id
		WHERE NOT m.rollup AND m.at > $7
		GROUP BY 1, 2, 3 ORDER BY 1, 2, 3"
	);
	let rows = sqlx::query_as::<_, (String, i64, i64, f64)>(sqlx::AssertSqlSafe(sql))
		.bind(environment)
		.bind(team)
		.bind(may.applications)
		.bind(may.databases)
		.bind(may.models)
		.bind(may.stacks)
		.bind(since)
		.bind(BUCKET_SECS as f64)
		.fetch_all(db)
		.await?;
	let mut memory: HashMap<(ResourceKind, i64), Vec<(i64, f64)>> = HashMap::new();
	for (kind, id, at, mem) in rows {
		if let Some(kind) = ResourceKind::from_slug(&kind) {
			memory.entry((kind, id)).or_default().push((at, mem));
		}
	}
	Ok(memory)
}

/// Requests per second to all the environment's applications together, per bucket.
async fn requests(
	db: &PgPool,
	team: TeamId,
	environment: EnvironmentId,
	since: OffsetDateTime,
) -> Result<Vec<(i64, f64)>, sqlx::Error> {
	sqlx::query_as::<_, (i64, f64)>(
		"SELECT at, SUM(rate)::FLOAT8 FROM (
			SELECT EXTRACT(EPOCH FROM date_bin(make_interval(secs => $4), m.at, TIMESTAMPTZ '2000-01-01'))::BIGINT AS at,
				m.resource_id, AVG(m.req_rate) AS rate
			FROM applications a
			JOIN projects p ON p.id = a.project_id
			JOIN resource_extra_metrics m ON m.kind = 'application' AND m.resource_id = a.id
			WHERE a.environment_id = $1 AND p.team_id = $2
				AND NOT m.rollup AND m.at > $3 AND m.req_rate IS NOT NULL
			GROUP BY 1, 2
		) per_app
		GROUP BY at ORDER BY at",
	)
	.bind(environment)
	.bind(team)
	.bind(since)
	.bind(BUCKET_SECS as f64)
	.fetch_all(db)
	.await
}

/// About how many requests the series stands for: each point's rate over the part of its
/// bucket that has happened.
#[must_use]
pub fn request_total(requests: &[(i64, f64)], now: OffsetDateTime) -> f64 {
	let (from, to) = ((now - WINDOW).unix_timestamp(), now.unix_timestamp());
	requests
		.iter()
		.map(|&(at, rate)| {
			let covered = (at + BUCKET_SECS).min(to) - at.max(from);
			#[allow(clippy::cast_precision_loss, reason = "a figure to read")]
			let covered = covered.max(0) as f64;
			rate * covered
		})
		.sum()
}
