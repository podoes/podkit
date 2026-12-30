//! Starting again what a bundle export stopped. The containers are written to `bundle_stopped`
//! before they are stopped, with a `BundleRestart` job per server that this process holds as if
//! it had claimed it. An export that ends starts them itself; when the process dies, the job is
//! reaped like any other and queued again, and so it is when a container does not start.

use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::agents::FleetError;
use crate::audit::{self, Diff, Target};
use crate::error::{AppResult, ServerError};
use crate::ids::{JobId, ProjectId, ServerId, TeamId, UserId};
use crate::jobs::{Job, JobFailure, JobKind, LockKey, worker::INTERRUPTED};
use crate::scope;
use crate::state::AppState;

/// An hour of tries: an agent that restarts with its server is back well within it.
const TRIES: u32 = 60;
const PAUSE: Duration = Duration::from_millis(if cfg!(test) { 10 } else { 60_000 });

/// Writes down what is about to be stopped, and returns the id it is started again by.
pub(super) async fn record(
	state: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	running: &[(ServerId, String)],
) -> AppResult<i64> {
	let restart = JobId::generate().0;
	let mut servers: Vec<ServerId> = running.iter().map(|(server, _)| *server).collect();
	servers.sort_unstable_by_key(|s| s.0);
	servers.dedup();
	let mut tx = state.db.begin().await?;
	// Team, project, server: the order every delete of one of them goes by.
	crate::teams::hold(&mut tx, team).await?;
	crate::projects::hold(&mut tx, team, project).await?;
	for server in &servers {
		crate::servers::hold(&mut tx, *server).await?;
	}
	for (seq, (server, container)) in (0_i32..).zip(running) {
		sqlx::query(
			"INSERT INTO bundle_stopped
				(restart_id, seq, server_id, container_id, team_id, project_id, user_id)
			VALUES ($1, $2, $3, $4, $5, $6, $7)",
		)
		.bind(restart)
		.bind(seq)
		.bind(server)
		.bind(container)
		.bind(team)
		.bind(project)
		.bind(user)
		.execute(&mut *tx)
		.await?;
	}
	for server in servers {
		sqlx::query(
			"INSERT INTO jobs (id, kind, server_id, target_id, lock_key, status, started_at,
				heartbeat_at, claimed_by)
			VALUES ($1, $2, $3, $4, $5, 'running', NOW(), NOW(), $6)",
		)
		.bind(JobId::generate())
		.bind(JobKind::BundleRestart)
		.bind(server)
		.bind(restart)
		.bind(LockKey::BundleRestart { restart, server }.to_string())
		.bind(state.jobs.instance)
		.execute(&mut *tx)
		.await?;
	}
	tx.commit().await?;
	Ok(restart)
}

#[derive(sqlx::FromRow)]
struct Stopped {
	seq: i32,
	server_id: ServerId,
	container_id: String,
	team_id: TeamId,
	project_id: ProjectId,
	user_id: UserId,
}

/// Starts what `restart` stopped, on one server or all, last first. Every one is tried, and
/// what runs again is forgotten. `Some` says what did not, which `audit` also records.
async fn start(
	state: &AppState,
	restart: i64,
	server: Option<ServerId>,
	audit: bool,
) -> AppResult<Option<String>> {
	let rows: Vec<Stopped> = sqlx::query_as(
		"SELECT seq, server_id, container_id, team_id, project_id, user_id FROM bundle_stopped
		WHERE restart_id = $1 AND ($2::bigint IS NULL OR server_id = $2) ORDER BY seq DESC",
	)
	.bind(restart)
	.bind(server)
	.fetch_all(&state.db)
	.await?;
	let mut problems = Vec::new();
	for row in &rows {
		let started = async {
			let server = scope::resource_server(&state.db, row.team_id, row.server_id).await?;
			let client = state.agents.client(state, &server).await?;
			match client.start_container(&row.container_id).await {
				// Removed since, by a deploy: there is nothing left to start.
				Err(FleetError::Invalid(m)) if m.ends_with("not found") => Ok(()),
				other => other.map_err(ServerError::from),
			}
		}
		.await;
		match started {
			Ok(()) => {
				sqlx::query("DELETE FROM bundle_stopped WHERE restart_id = $1 AND seq = $2")
					.bind(restart)
					.bind(row.seq)
					.execute(&state.db)
					.await?;
			}
			Err(e) => {
				tracing::warn!(container = %row.container_id, "cannot start a container after an export: {e}");
				problems.push(format!("{} did not start again: {e}", row.container_id));
			}
		}
	}
	if problems.is_empty() {
		return Ok(None);
	}
	let problems = problems.join("; ");
	if audit && let Some(row) = rows.first() {
		audit::log(
			&state.db,
			row.user_id,
			row.team_id,
			"bundle.restart_failed",
			Target::new("project", row.project_id).in_project(row.project_id),
			Diff::new().set("problems", problems.clone()),
		)
		.await;
	}
	Ok(Some(problems))
}

/// Starts what an export of this process stopped, and closes its jobs. What does not start
/// is left to them, a minute from now.
pub(super) async fn finish(state: &AppState, restart: i64) -> Option<String> {
	let problems = match start(state, restart, None, true).await {
		Ok(problems) => problems,
		Err(e) => Some(format!(
			"what was stopped could not be started again yet: {e}"
		)),
	};
	let closed = sqlx::query(
		"UPDATE jobs j SET
			status = CASE WHEN s.left_over THEN 'queued' ELSE 'succeeded' END,
			run_after = NOW() + INTERVAL '1 minute',
			claimed_by = NULL,
			finished_at = CASE WHEN s.left_over THEN NULL ELSE NOW() END
		FROM (SELECT j.id, EXISTS (SELECT 1 FROM bundle_stopped b
				WHERE b.restart_id = j.target_id AND b.server_id = j.server_id) AS left_over
			FROM jobs j WHERE j.kind = $1 AND j.target_id = $2) s
		WHERE j.id = s.id AND j.status = 'running'",
	)
	.bind(JobKind::BundleRestart)
	.bind(restart)
	.execute(&state.db)
	.await;
	if let Err(e) = closed {
		// They stay with this process, and are taken up when it is gone.
		tracing::warn!("cannot close the restart jobs of a bundle export: {e}");
	}
	problems
}

/// The `BundleRestart` job: what an export left stopped on the job's server.
///
/// # Errors
/// [`JobFailure`] when a container still does not start after [`TRIES`].
pub(crate) async fn run(
	state: &AppState,
	job: &Job,
	cancel: &CancellationToken,
) -> Result<(), JobFailure> {
	let mut problems = String::new();
	for attempt in 0..TRIES {
		match start(state, job.target_id, Some(job.server_id), attempt == 0).await {
			Ok(None) => return Ok(()),
			Ok(Some(left)) => problems = left,
			Err(e) => problems = e.to_string(),
		}
		tokio::select! {
			() = tokio::time::sleep(PAUSE) => {}
			() = cancel.cancelled() => return Err(JobFailure::Cancelled),
		}
	}
	Err(JobFailure::Failed(problems))
}

/// A job cut off by a restart of podkit is queued again.
pub(crate) async fn fail(
	state: &AppState,
	restart: i64,
	failure: &JobFailure,
) -> Result<(), sqlx::Error> {
	if !matches!(failure, JobFailure::Failed(m) if m == INTERRUPTED) {
		return Ok(());
	}
	sqlx::query(
		"UPDATE jobs SET status = 'queued', error = NULL, finished_at = NULL, claimed_by = NULL,
			heartbeat_at = NULL, run_after = NOW()
		WHERE kind = $1 AND target_id = $2 AND status = 'failed' AND error = $3",
	)
	.bind(JobKind::BundleRestart)
	.bind(restart)
	.bind(INTERRUPTED)
	.execute(&state.db)
	.await?;
	state.jobs.notify.notify_one();
	Ok(())
}
