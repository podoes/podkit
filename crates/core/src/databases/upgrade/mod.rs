//! Postgres major version upgrades: a preflight, the upgrade itself (see [`job`]), a roll back
//! while the old data is kept, and the deletion of that copy.

mod job;
pub mod preflight;

use axum::http::Method;
use proto::{UpgradeProbe, UpgradeProbeRequest};
use serde::Serialize;
use sqlx::{PgExecutor, PgPool};
use std::time::Duration;
use time::OffsetDateTime;

pub(crate) use job::run;
use preflight::{Facts, Finding, Level};

use super::{Database, DatabaseStatus, EngineKind, engines};
use crate::agents::AgentClient;
use crate::audit::{self, Diff, Target};
use crate::auth::permission::{Action, Resource, authorize};
use crate::error::{AppResult, ServerError};
use crate::ids::{DatabaseId, ProjectId, ServerId, TeamId, UserId};
use crate::jobs::{self, JobFailure, JobKind, LockKey};
use crate::notifications::event::EventKind;
use crate::state::AppState;
use crate::{databases, scope};

/// How long the copy that no longer serves is kept.
pub const RETENTION_DAYS: i32 = 7;
/// A probe pulls the target image the first time.
const PROBE_TIMEOUT: Duration = Duration::from_mins(10);

/// Where an upgrade stands. Written before the step it names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[sqlx(type_name = "varchar", rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", schemars(rename = "DatabasesUpgradePhase"))]
pub enum Phase {
	/// Asked for; the old version serves.
	Queued,
	/// Checking and backing up; the old version serves.
	Preparing,
	/// The database is offline and being copied.
	Copying,
	/// The new copy is the database's and is being started.
	Swapped,
	/// The copy failed; the old version is being started again.
	Reverting,
	/// The old version is being made the database's again.
	RollingBack,
	/// The new version runs.
	Done,
	/// The old version runs, as before.
	Failed,
	/// Upgraded, then rolled back to the old version.
	RolledBack,
}

impl Phase {
	/// Whether something is still to be done to the database.
	#[must_use]
	pub fn open(self) -> bool {
		!matches!(self, Self::Done | Self::Failed | Self::RolledBack)
	}
}

/// A row of `database_upgrades`.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Upgrade {
	/// Also the generation of the copy it writes.
	pub id: i64,
	pub database_id: DatabaseId,
	pub from_version: String,
	pub to_version: String,
	pub from_generation: i64,
	pub phase: Phase,
	pub error: Option<String>,
	pub requested_by: Option<UserId>,
	pub pitr_archived_until: Option<OffsetDateTime>,
	pub bytes: i64,
	pub kept_until: Option<OffsetDateTime>,
	pub created_at: OffsetDateTime,
	pub finished_at: Option<OffsetDateTime>,
}

impl Upgrade {
	/// The generation of the second copy on the server, while there is one.
	#[must_use]
	pub fn kept_generation(&self) -> Option<i64> {
		self.kept_until?;
		match self.phase {
			Phase::Done => Some(self.from_generation),
			Phase::Failed | Phase::RolledBack => Some(self.id),
			_ => None,
		}
	}

	/// The version the second copy is of.
	#[must_use]
	pub fn kept_version(&self) -> Option<&str> {
		self.kept_generation().map(|g| {
			if g == self.id {
				self.to_version.as_str()
			} else {
				self.from_version.as_str()
			}
		})
	}

	/// Whether the old version can be made the database's again: it was upgraded and the old
	/// data is still there, or the new version has not started yet.
	#[must_use]
	pub fn can_roll_back(&self) -> bool {
		match self.phase {
			Phase::Swapped => true,
			Phase::Done => self
				.kept_until
				.is_some_and(|t| t > OffsetDateTime::now_utc()),
			_ => false,
		}
	}
}

/// The newest upgrade of a database.
///
/// # Errors
/// The database fails.
pub async fn latest(db: &PgPool, id: DatabaseId) -> Result<Option<Upgrade>, sqlx::Error> {
	sqlx::query_as(
		"SELECT * FROM database_upgrades WHERE database_id = $1 ORDER BY id DESC LIMIT 1",
	)
	.bind(id)
	.fetch_optional(db)
	.await
}

/// The upgrade of a database that still has steps to run.
pub(crate) async fn open(db: &PgPool, id: DatabaseId) -> Result<Option<Upgrade>, sqlx::Error> {
	Ok(latest(db, id).await?.filter(|u| u.phase.open()))
}

/// Refuses anything that would touch a database while it is being upgraded or rolled back.
///
/// # Errors
/// `Conflict` while an upgrade is open.
pub async fn refuse_during(db: &PgPool, id: DatabaseId) -> AppResult<()> {
	if open(db, id).await?.is_some() {
		return Err(ServerError::Conflict(
			"an upgrade of this database is in progress".to_owned(),
		));
	}
	Ok(())
}

/// The majors above the database's that podkit ships. Postgres only.
#[must_use]
pub fn targets(database: &Database) -> Vec<&'static str> {
	let current: u32 = database.version.parse().unwrap_or(u32::MAX);
	if database.engine != EngineKind::Postgres {
		return Vec::new();
	}
	engines::spec(database.engine())
		.versions
		.iter()
		.copied()
		.filter(|v| v.parse::<u32>().is_ok_and(|v| v > current))
		.collect()
}

/// What a preflight found.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "DatabasesUpgradeReport"))]
pub struct Report {
	pub from_version: String,
	pub to_version: String,
	pub findings: Vec<Finding>,
	/// The size of the data.
	pub bytes: u64,
	/// An estimate of how long the database will be unreachable.
	pub downtime_secs: u64,
}

impl Report {
	#[must_use]
	pub fn has(&self, level: Level) -> bool {
		self.findings.iter().any(|f| f.level == level)
	}
}

fn check_target(database: &Database, version: &str) -> AppResult<()> {
	if database.engine != EngineKind::Postgres {
		return Err(ServerError::Validation(
			"version upgrades are for Postgres only".to_owned(),
		));
	}
	if !targets(database).contains(&version) {
		return Err(ServerError::Validation(format!(
			"cannot upgrade Postgres {} to {version}: only to a newer major that podkit ships",
			database.version
		)));
	}
	Ok(())
}

/// Refuses a database without a limit its team's quota asks of it: the deploy that ends an
/// upgrade or a roll back would be refused, with the database stopped.
async fn check_limits(s: &AppState, team: TeamId, database: &Database) -> AppResult<()> {
	crate::quotas::required::required(&s.db, team)
		.await?
		.check_set("database", database.memory_limit_mb, database.cpu_limit)
}

/// Refuses a server whose agent cannot upgrade.
async fn check_agent(s: &AppState, database: &Database, client: &AgentClient) -> AppResult<()> {
	let health = client.health().await?;
	if health
		.features
		.iter()
		.any(|f| f == proto::FEATURE_DATABASE_UPGRADE)
	{
		return Ok(());
	}
	let server: String = sqlx::query_scalar("SELECT name FROM servers WHERE id = $1")
		.bind(database.server_id)
		.fetch_one(&s.db)
		.await?;
	Err(ServerError::Conflict(format!(
		"the agent on server {server} (version {}) is too old to upgrade databases: update podkit-agent",
		health.version
	)))
}

/// What the database's server knows of its data volumes.
async fn volumes(
	client: &AgentClient,
	database: DatabaseId,
	volume: &str,
) -> AppResult<proto::DatabaseVolumes> {
	Ok(client
		.json(
			Method::GET,
			&format!("/v1/database-upgrades/{database}?volume={volume}"),
			None::<&()>,
		)
		.await?)
}

/// Asks the database's server and runs every check. Changes nothing.
pub(crate) async fn check(
	s: &AppState,
	database: &Database,
	client: &AgentClient,
	version: &str,
) -> AppResult<Report> {
	check_target(database, version)?;
	check_agent(s, database, client).await?;
	let container = database
		.container_id
		.clone()
		.ok_or_else(|| ServerError::Conflict("the database must be running".to_owned()))?;
	let credentials = databases::decrypt_credentials(&s.secrets, database).map_err(|e| {
		tracing::error!(database = database.id.0, "{e}");
		ServerError::Internal
	})?;
	let backed_up_database = credentials.database;
	let probe: UpgradeProbe = client
		.json_within(
			PROBE_TIMEOUT,
			Method::POST,
			"/v1/database-upgrades/probe",
			Some(&UpgradeProbeRequest {
				container,
				user: credentials.username,
				password: credentials.password,
				target_image: engines::spec(database.engine()).image(version),
			}),
		)
		.await?;
	let last_backup: Option<OffsetDateTime> = sqlx::query_scalar(
		"SELECT MAX(finished_at) FROM backups WHERE database_id = $1 AND status = 'succeeded'",
	)
	.bind(database.id)
	.fetch_one(&s.db)
	.await?;
	let findings = preflight::preflight(
		&probe,
		&Facts {
			running: matches!(
				database.status,
				DatabaseStatus::Running | DatabaseStatus::Upgrading
			),
			pitr_enabled: database.pitr_enabled,
			has_backup_target: database.backup_target_id.is_some(),
			last_backup,
			now: OffsetDateTime::now_utc(),
			backed_up_database: &backed_up_database,
		},
	);
	Ok(Report {
		from_version: database.version.clone(),
		to_version: version.to_owned(),
		findings,
		bytes: preflight::data_bytes(&probe) + probe.wal_bytes,
		downtime_secs: preflight::downtime_secs(&probe),
	})
}

async fn scoped(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: DatabaseId,
	action: Action,
) -> AppResult<Database> {
	authorize(&s.db, user, team, action, Resource::DatabaseUpgrade).await?;
	scope::database(&s.db, team, project, id).await
}

async fn client_of(s: &AppState, team: TeamId, database: &Database) -> AppResult<AgentClient> {
	let server = scope::resource_server(&s.db, team, database.server_id).await?;
	s.agents.client(s, &server).await
}

/// The newest upgrade, if any; needs `read database_upgrade`.
///
/// # Errors
/// `Forbidden`, `DatabaseNotFound`, or the database failing.
pub async fn status(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: DatabaseId,
) -> AppResult<(Database, Option<Upgrade>)> {
	let database = scoped(s, user, team, project, id, Action::Read).await?;
	let upgrade = latest(&s.db, database.id).await?;
	Ok((database, upgrade))
}

/// Runs the preflight; needs `create database_upgrade`.
///
/// # Errors
/// `Validation` for a version that is not an upgrade; `Conflict` for an old agent or a
/// database that is not running.
pub async fn run_preflight(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: DatabaseId,
	version: &str,
) -> AppResult<Report> {
	let database = scoped(s, user, team, project, id, Action::Create).await?;
	check_target(&database, version)?;
	refuse_during(&s.db, database.id).await?;
	let client = client_of(s, team, &database).await?;
	check(s, &database, &client, version).await
}

/// Checks again and queues the upgrade; needs `create database_upgrade`. A warning needs
/// `acknowledged`; a block cannot be overridden.
///
/// # Errors
/// As [`run_preflight`]; `Conflict` for a block, an unacknowledged warning, a job already
/// waiting or a second copy still kept; `QuotaExceeded`.
#[allow(
	clippy::too_many_lines,
	reason = "the checks, the row and the audit of one request, in order"
)]
pub async fn start(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: DatabaseId,
	version: &str,
	acknowledged: bool,
) -> AppResult<Upgrade> {
	let database = scoped(s, user, team, project, id, Action::Create).await?;
	check_target(&database, version)?;
	refuse_during(&s.db, database.id).await?;
	if database.status != DatabaseStatus::Running {
		return Err(ServerError::Conflict(
			"the database must be running".to_owned(),
		));
	}
	crate::quotas::service::check_deploy(s, team, "database").await?;
	check_limits(s, team, &database).await?;
	let client = client_of(s, team, &database).await?;
	let report = check(s, &database, &client, version).await?;
	let listed = |level: Level| {
		report
			.findings
			.iter()
			.filter(|f| f.level == level)
			.map(|f| format!("{}: {}", f.title, f.detail))
			.collect::<Vec<_>>()
			.join("; ")
	};
	if report.has(Level::Block) {
		return Err(ServerError::Conflict(format!(
			"the preflight blocks the upgrade. {}",
			listed(Level::Block)
		)));
	}
	if report.has(Level::Warning) && !acknowledged {
		return Err(ServerError::Conflict(format!(
			"acknowledge the warnings to upgrade. {}",
			listed(Level::Warning)
		)));
	}

	let mut tx = s.db.begin().await?;
	// The row lock makes two requests take turns.
	sqlx::query("SELECT 1 FROM databases WHERE id = $1 FOR UPDATE")
		.bind(database.id)
		.execute(&mut *tx)
		.await?;
	let busy: bool = sqlx::query_scalar(
		"SELECT EXISTS (SELECT 1 FROM jobs
			WHERE lock_key = 'db:' || $1 AND status IN ('queued', 'running'))",
	)
	.bind(database.id)
	.fetch_one(&mut *tx)
	.await?;
	if busy {
		return Err(ServerError::Conflict(
			"another job of this database is queued or running: try again when it ends".to_owned(),
		));
	}
	let kept: bool = sqlx::query_scalar(
		"SELECT EXISTS (SELECT 1 FROM database_upgrades
			WHERE database_id = $1 AND kept_until > NOW())",
	)
	.bind(database.id)
	.fetch_one(&mut *tx)
	.await?;
	if kept {
		return Err(ServerError::Conflict(
			"a second copy from the last upgrade is still kept: delete it first".to_owned(),
		));
	}
	let moved = sqlx::query(
		"UPDATE databases SET status = 'upgrading', status_message = NULL, updated_at = NOW()
		WHERE id = $1 AND status = 'running' AND version = $2",
	)
	.bind(database.id)
	.bind(&database.version)
	.execute(&mut *tx)
	.await?;
	if moved.rows_affected() != 1 {
		return Err(ServerError::Conflict(
			"the database changed: try again".to_owned(),
		));
	}
	let upgrade: Upgrade = sqlx::query_as(
		"INSERT INTO database_upgrades
			(id, database_id, from_version, to_version, from_generation, requested_by)
		SELECT $4, id, version, $2, generation, $3 FROM databases WHERE id = $1
		RETURNING *",
	)
	.bind(database.id)
	.bind(version)
	.bind(user)
	.bind(crypto::generate_id())
	.fetch_one(&mut *tx)
	.await?;
	tx.commit().await?;
	databases::enqueue(s, JobKind::DatabaseUpgrade, &database).await?;
	audit::log(
		&s.db,
		user,
		team,
		"database.upgrade",
		Target::new("database", database.id)
			.named(&database.name)
			.in_project(project),
		Diff::new()
			.changed("version", database.version.clone(), version.to_owned())
			.set("warnings_acknowledged", report.has(Level::Warning)),
	)
	.await;
	Ok(upgrade)
}

/// Queues the return to the old version; needs `update database_upgrade`. What was written
/// since the upgrade is lost, so `confirm` must be the database's name.
///
/// # Errors
/// `Validation` for a wrong name; `Conflict` when there is nothing to roll back to.
pub async fn roll_back(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: DatabaseId,
	confirm: &str,
) -> AppResult<Upgrade> {
	let database = scoped(s, user, team, project, id, Action::Update).await?;
	let upgrade = latest(&s.db, database.id)
		.await?
		.filter(Upgrade::can_roll_back)
		.ok_or_else(|| ServerError::Conflict("there is nothing to roll back to".to_owned()))?;
	if confirm != database.name {
		return Err(ServerError::Validation(
			"everything written since the upgrade is lost: type the database's name to confirm"
				.to_owned(),
		));
	}
	if database.status == DatabaseStatus::Deleting {
		return Err(ServerError::Conflict(
			"the database is being deleted".to_owned(),
		));
	}
	check_limits(s, team, &database).await?;
	// Restored records can offer a copy the server deleted since; starting on a missing volume
	// would make an empty database.
	let client = client_of(s, team, &database).await?;
	let old = super::run::data_volume(database.id, upgrade.from_generation);
	if !volumes(&client, database.id, &old).await?.exists {
		return Err(ServerError::Conflict(format!(
			"the PostgreSQL {} data is no longer on the server",
			upgrade.from_version
		)));
	}
	let mut tx = s.db.begin().await?;
	let moved = sqlx::query(
		"UPDATE database_upgrades SET phase = 'rolling_back', kept_until = NULL, error = NULL,
			finished_at = NULL, updated_at = NOW()
		WHERE id = $1 AND (phase = 'swapped' OR (phase = 'done' AND kept_until > NOW()))",
	)
	.bind(upgrade.id)
	.execute(&mut *tx)
	.await?;
	if moved.rows_affected() != 1 {
		return Err(ServerError::Conflict(
			"there is nothing to roll back to".to_owned(),
		));
	}
	sqlx::query(
		"UPDATE databases SET status = 'upgrading', status_message = NULL, updated_at = NOW()
		WHERE id = $1",
	)
	.bind(database.id)
	.execute(&mut *tx)
	.await?;
	tx.commit().await?;
	databases::enqueue(s, JobKind::DatabaseUpgrade, &database).await?;
	audit::log(
		&s.db,
		user,
		team,
		"database.upgrade.rollback",
		Target::new("database", database.id)
			.named(&database.name)
			.in_project(project),
		Diff::new().changed(
			"version",
			upgrade.to_version.clone(),
			upgrade.from_version.clone(),
		),
	)
	.await;
	Ok(upgrade)
}

/// Ends the retention of the second copy now; needs `delete database_upgrade`.
///
/// # Errors
/// `Conflict` when there is none.
pub async fn delete_kept(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: DatabaseId,
) -> AppResult<()> {
	let database = scoped(s, user, team, project, id, Action::Delete).await?;
	refuse_during(&s.db, database.id).await?;
	let due = sqlx::query(
		"UPDATE database_upgrades SET kept_until = NOW(), updated_at = NOW()
		WHERE database_id = $1 AND kept_until IS NOT NULL
			AND phase IN ('done', 'failed', 'rolled_back')",
	)
	.bind(database.id)
	.execute(&s.db)
	.await?;
	if due.rows_affected() == 0 {
		return Err(ServerError::Conflict(
			"there is no second copy to delete".to_owned(),
		));
	}
	databases::enqueue(s, JobKind::DatabaseUpgrade, &database).await?;
	audit::log(
		&s.db,
		user,
		team,
		"database.upgrade.delete_copy",
		Target::new("database", database.id)
			.named(&database.name)
			.in_project(project),
		Diff::new(),
	)
	.await;
	Ok(())
}

/// Puts a job that did not finish on its upgrade. One that stopped before the copy changed
/// nothing and has failed; a later one stays open, and [`reconcile`] queues it again.
pub(crate) async fn job_failed(
	state: &AppState,
	database: DatabaseId,
	failure: &JobFailure,
) -> Result<(), sqlx::Error> {
	let message = failure.message("cancelled");
	let mut tx = state.db.begin().await?;
	let ended: Option<Upgrade> = sqlx::query_as(
		"UPDATE database_upgrades SET
			phase = CASE WHEN phase IN ('queued', 'preparing') THEN 'failed'
				WHEN phase = 'copying' THEN 'reverting' ELSE phase END,
			finished_at = CASE WHEN phase IN ('queued', 'preparing') THEN NOW() END,
			error = COALESCE(CASE WHEN phase = 'reverting' THEN error END, $2),
			updated_at = NOW()
		WHERE database_id = $1 AND phase NOT IN ('done', 'failed', 'rolled_back')
		RETURNING *",
	)
	.bind(database)
	.bind(message)
	.fetch_optional(&mut *tx)
	.await?;
	let failed = ended.as_ref().is_some_and(|u| u.phase == Phase::Failed);
	sqlx::query(
		"UPDATE databases SET status = CASE WHEN $2 THEN 'running' ELSE status END,
			status_message = $3, updated_at = NOW()
		WHERE id = $1 AND status = 'upgrading'",
	)
	.bind(database)
	.bind(failed)
	.bind((!failed).then_some(message))
	.execute(&mut *tx)
	.await?;
	tx.commit().await?;
	if let Some(upgrade) = ended.filter(|_| failed) {
		notify(
			state,
			&upgrade,
			EventKind::DatabaseUpgradeFailed,
			"still runs the old version",
		)
		.await;
	}
	Ok(())
}

/// Says how an upgrade ended. No data and nothing a server printed.
async fn notify(state: &AppState, upgrade: &Upgrade, kind: EventKind, what: &str) {
	let Some(target) =
		crate::notifications::hooks::database(&state.db, upgrade.database_id.0).await
	else {
		return;
	};
	let title = match kind {
		EventKind::DatabaseUpgradeSucceeded => format!("{} was upgraded", target.name),
		_ => format!("Upgrade of {} failed", target.name),
	};
	let event = target
		.event(kind, title)
		.body(format!(
			"Postgres {} to {}: {} {what}.",
			upgrade.from_version, upgrade.to_version, target.name
		))
		.link(format!("{}/upgrade", target.link));
	crate::notifications::emit(state, event).await;
}

/// Queues the job of every upgrade on `server` that has a step left and nothing running it: a
/// phase cut off by a restart, a deploy that failed, or a copy whose retention ended. A failed
/// step is retried after a minute.
pub(crate) async fn reconcile(state: &AppState, server: ServerId) -> AppResult<()> {
	let due: Vec<DatabaseId> = sqlx::query_scalar(
		"SELECT DISTINCT d.id FROM database_upgrades u JOIN databases d ON d.id = u.database_id
		WHERE d.server_id = $1 AND d.status <> 'deleting'
			AND (u.phase NOT IN ('done', 'failed', 'rolled_back') OR u.kept_until <= NOW())
			AND (u.error IS NULL OR u.updated_at < NOW() - INTERVAL '1 minute')
			AND NOT EXISTS (SELECT 1 FROM jobs j
				WHERE j.lock_key = 'db:' || d.id AND j.status IN ('queued', 'running'))",
	)
	.bind(server)
	.fetch_all(&state.db)
	.await?;
	for id in due {
		jobs::enqueue(
			state,
			JobKind::DatabaseUpgrade,
			server,
			id.0,
			LockKey::Database(id),
		)
		.await?;
	}
	Ok(())
}

/// The generations whose volumes a database may have on its server, the serving one first.
pub(crate) async fn generations(
	db: impl PgExecutor<'_>,
	id: DatabaseId,
) -> Result<Vec<i64>, sqlx::Error> {
	sqlx::query_scalar(
		"SELECT generation FROM (
			SELECT generation, 0 AS rank FROM databases WHERE id = $1
			UNION ALL SELECT from_generation, 1 FROM database_upgrades WHERE database_id = $1
			UNION ALL SELECT id, 1 FROM database_upgrades WHERE database_id = $1
		) g GROUP BY generation ORDER BY MIN(rank), generation",
	)
	.bind(id)
	.fetch_all(db)
	.await
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod live_tests;
