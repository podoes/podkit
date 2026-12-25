//! Claims queued jobs and runs them on the task tracker.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use sqlx::{Connection, PgPool};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::{Job, JobFailure, JobKind, JobStatus, LockKey, fail_target};
use crate::ids::JobId;
use crate::logs::JobLog;
use crate::state::AppState;

/// Concurrent running jobs allowed per server, of the kinds that
/// [take a slot](JobKind::takes_slot).
const MAX_JOBS_PER_SERVER: i64 = 2;

/// How long a deploy job may run when the instance does not say (`DEPLOY_DEADLINE_MINUTES`),
/// the wait for a build slot and the build included. Past it the job is cancelled and fails: a
/// repository host that stalls, or a build that never ends, must not hold one of the server's
/// job slots for ever.
pub const DEFAULT_DEPLOY_DEADLINE: Duration = Duration::from_hours(1);
/// The accepted range of `DEPLOY_DEADLINE_MINUTES`.
pub const DEPLOY_DEADLINE_MINUTES: std::ops::RangeInclusive<u32> = 10..=1440;
/// How long a job that was told to stop at its deadline gets to clean up before it is dropped.
const CANCEL_GRACE: Duration = Duration::from_secs(60);

pub(crate) const INTERRUPTED: &str = "interrupted: podkit restarted";

/// Serializes claims across every process over one database: a claim reads the running jobs
/// to keep a lock key and a server within their limits, and two claims that read before either
/// commits would both pass.
const CLAIM_LOCK: i64 = 0x706f_646b_6974_0002;

/// Dispatcher wakeups, cancellation handles of running jobs and their tasks.
pub struct Jobs {
	pub notify: Notify,
	running: Mutex<HashMap<JobId, CancellationToken>>,
	pub tracker: TaskTracker,
	/// Names this process in `jobs.claimed_by`, and is the advisory lock it holds on
	/// `liveness` for as long as it lives: another process finds the jobs of a process that died
	/// by taking that lock.
	pub(crate) instance: i64,
	liveness: tokio::sync::Mutex<Option<sqlx::PgConnection>>,
}

impl Default for Jobs {
	fn default() -> Self {
		Self {
			notify: Notify::new(),
			running: Mutex::default(),
			tracker: TaskTracker::new(),
			instance: crypto::generate_id(),
			liveness: tokio::sync::Mutex::new(None),
		}
	}
}

impl Jobs {
	pub fn new() -> Self {
		Self::default()
	}

	fn running(&self) -> MutexGuard<'_, HashMap<JobId, CancellationToken>> {
		self.running.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// The handle [`cancel`] fires for a job this process runs.
	pub(crate) fn track(&self, id: JobId) -> CancellationToken {
		let token = CancellationToken::new();
		self.running().insert(id, token.clone());
		token
	}
}

/// How often a process says it is alive, takes its liveness lock again when that connection was
/// lost, and looks for jobs of processes that are gone.
const HEARTBEAT_EVERY: Duration = Duration::from_secs(5);
/// A process whose jobs have not beaten for this long, and whose liveness lock is free, is gone.
/// Several beats, so a slow database round trip does not make a live process look dead.
const STALE_AFTER_SECS: f64 = 30.0;

/// Makes the database drop the liveness session of a process it cannot reach, within about
/// [`STALE_AFTER_SECS`] (15 s idle, then 3 probes 5 s apart). A host that dies without closing its
/// sockets (power loss, a partition) would otherwise keep its backend, and so its lock, for the
/// server's default of two hours, and its jobs would stay `running` that long.
const LIVENESS_KEEPALIVE: &str = "SELECT set_config('tcp_keepalives_idle', '15', false),
	set_config('tcp_keepalives_interval', '5', false),
	set_config('tcp_keepalives_count', '3', false)";

/// A dedicated connection that holds this process's advisory lock for as long as it lives.
/// With `wait` false, `None` when the lock is held: by an older session of this process that the
/// database has not noticed is dead yet. Waiting for it would stall the heartbeat, so a beat
/// tries again at the next one.
async fn take_liveness(
	state: &AppState,
	wait: bool,
) -> Result<Option<sqlx::PgConnection>, sqlx::Error> {
	let mut live = sqlx::PgConnection::connect_with(&state.db.connect_options()).await?;
	sqlx::query(LIVENESS_KEEPALIVE).execute(&mut live).await?;
	if wait {
		sqlx::query("SELECT pg_advisory_lock($1)")
			.bind(state.jobs.instance)
			.execute(&mut live)
			.await?;
		return Ok(Some(live));
	}
	let taken: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
		.bind(state.jobs.instance)
		.fetch_one(&mut live)
		.await?;
	Ok(taken.then_some(live))
}

/// Fails every job left `running` by a process that is gone. A process that is still there,
/// another control plane over the same database, keeps its jobs. Run before the dispatcher.
pub async fn recover(state: &AppState) -> Result<(), sqlx::Error> {
	let Some(mut live) = take_liveness(state, true).await? else {
		return Ok(());
	};
	reap(state, &mut live).await?;
	*state.jobs.liveness.lock().await = Some(live);
	Ok(())
}

/// One beat of this process, every [`HEARTBEAT_EVERY`] until it exits: marks its running jobs
/// as alive, takes the liveness lock again when its connection was lost, and fails the jobs of
/// processes that are gone, which a restart of this one would otherwise be the only way to find.
pub async fn run_keeper(state: AppState) {
	let mut tick = tokio::time::interval(HEARTBEAT_EVERY);
	tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
	loop {
		tick.tick().await;
		if let Err(e) = keep(&state).await {
			tracing::error!("job heartbeat failed: {e}");
		}
	}
}

async fn keep(state: &AppState) -> Result<(), sqlx::Error> {
	sqlx::query(
		"UPDATE jobs SET heartbeat_at = NOW() WHERE status = 'running' AND claimed_by = $1",
	)
	.bind(state.jobs.instance)
	.execute(&state.db)
	.await?;
	let mut slot = state.jobs.liveness.lock().await;
	let held = match slot.as_mut() {
		Some(conn) => sqlx::query("SELECT 1").execute(conn).await.is_ok(),
		None => false,
	};
	if !held {
		*slot = None;
		tracing::warn!("the liveness connection was lost; taking the lock again");
		*slot = take_liveness(state, false).await?;
	}
	match slot.as_mut() {
		Some(live) => reap(state, live).await,
		None => Ok(()),
	}
}

/// Fails the running jobs of the processes that are gone: no heartbeat for [`STALE_AFTER_SECS`]
/// and a free liveness lock. Either alone is not enough: a lost liveness connection frees the
/// lock of a process that is still running its jobs, and a slow heartbeat is not a death.
async fn reap(state: &AppState, live: &mut sqlx::PgConnection) -> Result<(), sqlx::Error> {
	let owners: Vec<Option<i64>> = sqlx::query_scalar(
		"SELECT DISTINCT claimed_by FROM jobs
		WHERE status = 'running' AND (claimed_by IS NULL OR claimed_by <> $1)
			AND (heartbeat_at IS NULL OR heartbeat_at < NOW() - make_interval(secs => $2))",
	)
	.bind(state.jobs.instance)
	.bind(STALE_AFTER_SECS)
	.fetch_all(&state.db)
	.await?;
	let mut gone = Vec::new();
	for owner in owners.into_iter().flatten() {
		let free: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
			.bind(owner)
			.fetch_one(&mut *live)
			.await?;
		if free {
			sqlx::query("SELECT pg_advisory_unlock($1)")
				.bind(owner)
				.execute(&mut *live)
				.await?;
			gone.push(owner);
		}
	}
	let rows = sqlx::query_as::<_, (JobKind, i64)>(
		"UPDATE jobs SET status = 'failed', error = $1, finished_at = NOW()
		WHERE status = 'running' AND (claimed_by = ANY($2)
			OR (claimed_by IS NULL AND (heartbeat_at IS NULL OR heartbeat_at < NOW() - make_interval(secs => $3))))
		RETURNING kind, target_id",
	)
	.bind(INTERRUPTED)
	.bind(&gone)
	.bind(STALE_AFTER_SECS)
	.fetch_all(&state.db)
	.await?;
	for (kind, target_id) in rows {
		fail_target(
			state,
			kind,
			target_id,
			&JobFailure::Failed(INTERRUPTED.to_owned()),
		)
		.await;
	}
	Ok(())
}

/// Claims and spawns jobs until `shutdown` is cancelled. Shutdown only stops
/// claiming; running jobs get independent tokens that only `cancel()` fires.
pub async fn run_dispatcher(state: AppState, shutdown: CancellationToken) {
	while !shutdown.is_cancelled() {
		loop {
			match claim(&state.db, MAX_JOBS_PER_SERVER, state.jobs.instance).await {
				Ok(Some(job)) => {
					// Registered before spawning so a cancel cannot miss a claimed job.
					let token = state.jobs.track(job.id);
					state.jobs.tracker.spawn(run_job(state.clone(), job, token));
				}
				Ok(None) => break,
				Err(e) => {
					tracing::error!("failed to claim a job: {e}");
					break;
				}
			}
		}
		// Not a service of its own: the delivery queue is worked from this loop.
		crate::notifications::delivery::wake(&state);
		crate::cron::scheduler::tick(&state).await;
		crate::uptime::runner::wake(&state);
		tokio::select! {
			() = state.jobs.notify.notified() => {}
			() = tokio::time::sleep(Duration::from_secs(5)) => {}
			() = shutdown.cancelled() => {}
		}
	}
}

/// Moves the oldest runnable job to `running`, for `instance`. A job is runnable when no
/// running job holds its lock key and its server has fewer than `max` running jobs. The claims
/// of every process queue behind one advisory lock, so each reads what the one before it wrote.
/// Of the deploys of applications with a canary policy, which run for as long as the rollout, at
/// most one runs per server, so no one can keep every place of a server with rollouts that
/// never finish.
pub(crate) async fn claim(
	db: &PgPool,
	max: i64,
	instance: i64,
) -> Result<Option<Job>, sqlx::Error> {
	let mut tx = db.begin().await?;
	sqlx::query("SELECT pg_advisory_xact_lock($1)")
		.bind(CLAIM_LOCK)
		.execute(&mut *tx)
		.await?;
	let job = claim_one(&mut tx, max, instance).await?;
	tx.commit().await?;
	Ok(job)
}

async fn claim_one(
	conn: &mut sqlx::PgConnection,
	max: i64,
	instance: i64,
) -> Result<Option<Job>, sqlx::Error> {
	let slot_free: Vec<JobKind> = JobKind::ALL
		.iter()
		.copied()
		.filter(|k| !k.takes_slot())
		.collect();
	sqlx::query_as::<_, Job>(
		"UPDATE jobs SET status = 'running', started_at = NOW(), heartbeat_at = NOW(), claimed_by = $2,
			canary = CASE WHEN kind = 'deploy' THEN EXISTS (
				SELECT 1 FROM deployments d JOIN applications a ON a.id = d.application_id
				WHERE d.id = jobs.target_id AND a.canary IS NOT NULL) END
		WHERE id = (
			SELECT j.id FROM jobs j
			WHERE j.status = 'queued' AND j.run_after <= NOW()
				AND NOT EXISTS (SELECT 1 FROM jobs r WHERE r.status = 'running' AND r.lock_key = j.lock_key)
				-- A job on a data volume holds the lock of every application that mounts it, so
				-- a stop-mode copy and a mounter's deploy never run together.
				AND NOT EXISTS (SELECT 1 FROM jobs r JOIN volume_mounts m
					ON (r.lock_key = 'volume:' || m.volume_id AND j.lock_key = 'app:' || m.application_id)
						OR (r.lock_key = 'app:' || m.application_id AND j.lock_key = 'volume:' || m.volume_id)
					WHERE r.status = 'running')
				AND (j.kind = ANY($3)
					OR (SELECT COUNT(*) FROM jobs r WHERE r.status = 'running' AND r.server_id = j.server_id
						AND r.kind <> ALL($3)) < $1)
				AND NOT (j.kind = 'deploy' AND EXISTS (
						SELECT 1 FROM deployments d JOIN applications a ON a.id = d.application_id
						WHERE d.id = j.target_id AND a.canary IS NOT NULL)
					AND EXISTS (
						SELECT 1 FROM jobs r
						WHERE r.status = 'running' AND r.kind = 'deploy' AND r.server_id = j.server_id
							AND r.canary))
			ORDER BY j.id FOR UPDATE SKIP LOCKED LIMIT 1)
		RETURNING id, kind, server_id, target_id, lock_key, status, error",
	)
	.bind(max)
	.bind(instance)
	.bind(slot_free)
	.fetch_optional(conn)
	.await
}

pub(crate) async fn run_job(state: AppState, job: Job, token: CancellationToken) {
	let (result, log) = match state.logs.open(job.id).await {
		Ok(mut log) => {
			// Only here are secret references fetched, and their values stay out of the log.
			let session = std::sync::Arc::<crate::secret_providers::session::Session>::default();
			log.redact_with(session.redactor());
			let run = Box::pin(crate::secret_providers::session::scope(
				session,
				dispatch(&state, &job, &token, &mut log),
			));
			// Only a deploy builds. A preview, a move, a drain or an environment clone queues
			// deploy jobs and waits for them in steps of their own (at most an hour each), so
			// the deploys are what must end; a parent that waits for many of them (a drain) is
			// not meant to be cut at one deploy's limit.
			let result = match job.kind {
				JobKind::Deploy => {
					let limit = deploy_limit(&state, &job).await;
					Box::pin(within_deadline(limit, CANCEL_GRACE, &token, run)).await
				}
				_ => run.await,
			};
			// The error is stored and notified about: the same masking applies.
			let result = result.map_err(|e| match e {
				JobFailure::Failed(message) => {
					JobFailure::Failed(log.redact(&message).into_owned())
				}
				JobFailure::Cancelled => e,
			});
			(result, Some(log))
		}
		Err(e) => (
			Err(JobFailure::Failed(format!("cannot open job log: {e}"))),
			None,
		),
	};

	let (status, error) = match &result {
		Ok(()) => (JobStatus::Succeeded, None),
		Err(JobFailure::Cancelled) => (JobStatus::Cancelled, None),
		Err(JobFailure::Failed(message)) => (JobStatus::Failed, Some(message.as_str())),
	};
	match store_outcome(&state.db, job.id, status, error).await {
		Ok(true) => {}
		Ok(false) => tracing::warn!(
			job = %job.id,
			"the job was no longer running when it finished; its stored status stays"
		),
		Err(e) => tracing::error!(job = %job.id, "failed to finalize job: {e}"),
	}
	if let Err(failure) = &result {
		fail_target(&state, job.kind, job.target_id, failure).await;
	}
	crate::notifications::hooks::job_finished(&state, &job, &result).await;
	crate::autodeploy::engine::deploy_finished(&state, &job, &result);

	// The log ends only after the final status is stored, so a client that sees
	// `event: end` and refetches reads a settled state.
	if let Some(log) = log {
		log.finish().await;
	}
	state.jobs.running().remove(&job.id);
	state.jobs.notify.notify_one();
}

/// How long a job may run, and which rule said so (the message names it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limit {
	pub after: Duration,
	/// Whether a canary rollout stretched it past the instance's deploy deadline.
	pub canary: bool,
	/// Whether a pre-deploy command stretched it by its timeout.
	pub predeploy: bool,
}

/// The limit of a deploy: `base` (`DEPLOY_DEADLINE_MINUTES`), and for an application with a
/// canary policy `base` plus the policy's own timeout (`canary_secs`): the clone and the build
/// come first and take what a plain deploy takes, then the rollout runs for up to its timeout.
#[must_use]
pub fn limit(base: Duration, canary_secs: Option<u64>) -> Limit {
	match canary_secs {
		Some(secs) => Limit {
			after: base + Duration::from_secs(secs.min(crate::canary::MAX_TIMEOUT_SECS)),
			canary: true,
			predeploy: false,
		},
		None => Limit {
			after: base,
			canary: false,
			predeploy: false,
		},
	}
}

impl Limit {
	fn message(self) -> String {
		let minutes = self.after.as_secs().div_ceil(60);
		let minutes = if minutes == 1 {
			"1 minute".to_owned()
		} else {
			format!("{minutes} minutes")
		};
		if self.canary {
			format!(
				"the canary deploy ran longer than {minutes} (the deploy deadline plus the canary timeout) and was stopped"
			)
		} else if self.predeploy {
			format!(
				"the deploy ran longer than {minutes} (DEPLOY_DEADLINE_MINUTES plus the pre-deploy timeout) and was stopped"
			)
		} else {
			format!(
				"the deploy ran longer than {minutes} (DEPLOY_DEADLINE_MINUTES) and was stopped"
			)
		}
	}
}

/// The limit of this deploy job: the instance's deadline, stretched by the application's canary
/// policy when it has one, and by the time its pre-deploy command may take.
pub(crate) async fn deploy_limit(state: &AppState, job: &Job) -> Limit {
	let canary = sqlx::query_scalar::<_, Option<sqlx::types::Json<crate::canary::Policy>>>(
		"SELECT a.canary FROM deployments d JOIN applications a ON a.id = d.application_id
			JOIN jobs j ON j.id = $2
		WHERE d.id = $1 AND j.canary IS NOT FALSE",
	)
	.bind(job.target_id)
	.bind(job.id)
	.fetch_optional(&state.db)
	.await
	.ok()
	.flatten()
	.flatten()
	.map(|sqlx::types::Json(policy)| policy.timeout_secs());
	let predeploy: Option<i32> = sqlx::query_scalar(
		"SELECT a.predeploy_timeout_secs FROM deployments d
			JOIN applications a ON a.id = d.application_id
		WHERE d.id = $1 AND a.predeploy_command IS NOT NULL
			AND d.predeploy IS DISTINCT FROM 'skip'",
	)
	.bind(job.target_id)
	.fetch_optional(&state.db)
	.await
	.ok()
	.flatten();
	let mut limit = limit(state.config.deploy_deadline, canary);
	if let Some(secs) = predeploy {
		limit.after += Duration::from_secs(u64::try_from(secs).unwrap_or(0));
		limit.predeploy = true;
	}
	limit
}

/// Runs `work`; when `limit` passes first it cancels `token`, gives `work` `grace` to wind
/// down, and fails the job with a message that says why.
async fn within_deadline(
	limit: Limit,
	grace: Duration,
	token: &CancellationToken,
	work: impl Future<Output = Result<(), JobFailure>>,
) -> Result<(), JobFailure> {
	let mut work = std::pin::pin!(work);
	tokio::select! {
		result = &mut work => result,
		() = tokio::time::sleep(limit.after) => {
			token.cancel();
			let _ = tokio::time::timeout(grace, &mut work).await;
			Err(JobFailure::Failed(limit.message()))
		}
	}
}

async fn dispatch(
	state: &AppState,
	job: &Job,
	token: &CancellationToken,
	log: &mut JobLog,
) -> Result<(), JobFailure> {
	match job.kind {
		JobKind::Deploy => crate::deployments::run::run(state, job, token, log).await,
		JobKind::DatabaseProvision
		| JobKind::DatabaseStart
		| JobKind::DatabaseStop
		| JobKind::DatabaseRemove
		| JobKind::DatabasePurge
		| JobKind::DatabasePooler
		| JobKind::DatabaseUpgrade
		| JobKind::PitrRestore => crate::databases::run::run(state, job, token, log).await,
		JobKind::BucketDeploy
		| JobKind::BucketConfigure
		| JobKind::BucketStop
		| JobKind::BucketRemove
		| JobKind::BucketPurge => crate::buckets::run::run(state, job, token, log).await,
		JobKind::PitrBase => crate::backups::pitr::run_base(state, job, token, log).await,
		JobKind::Backup => crate::backups::run_backup(state, job, token, log).await,
		JobKind::Restore => crate::backups::run_restore(state, job, token, log).await,
		JobKind::RestoreDrill => crate::backups::drills::run(state, job, token, log).await,
		JobKind::ControlPlaneBackup => {
			crate::control_plane_backup::run(state, job, token, log).await
		}
		JobKind::ServerBootstrap => crate::servers::bootstrap::run(state, job, token, log).await,
		JobKind::ModelDownload => crate::model_files::run::run(state, job, token, log).await,
		JobKind::ModelStart | JobKind::ModelStop | JobKind::ModelRemove => {
			crate::models::run::run(state, job, token, log).await
		}
		JobKind::StackDeploy
		| JobKind::StackStop
		| JobKind::StackRemove
		| JobKind::StackPurge
		| JobKind::StackRestartService => crate::stacks::run::run(state, job, token, log).await,
		JobKind::ImageScan | JobKind::ImageRescan => {
			crate::scanning::run::run(state, job, token, log).await
		}
		JobKind::CronRun => crate::cron::run::run(state, job, token, log).await,
		JobKind::VolumeBackup => {
			crate::volume_backups::run::run_backup(state, job, token, log).await
		}
		JobKind::VolumeRestore => {
			crate::volume_backups::run::run_restore(state, job, token, log).await
		}
		JobKind::EnvironmentClone => {
			crate::environments::clone::run::run(state, job, token, log).await
		}
		JobKind::Preview => crate::previews::run::run(state, job, token, log).await,
		JobKind::TailscaleStart | JobKind::TailscaleRemove => {
			crate::tailscale::run::run(state, job, token, log).await
		}
		JobKind::ApplicationMove => crate::moves::run::run_move(state, job, token, log).await,
		JobKind::ServerDrain => crate::moves::run::run_drain(state, job, token, log).await,
		JobKind::BundleRestart => crate::bundle::restart::run(state, job, token).await,
	}
}

/// Stores how a job ended, unless something else already settled it (a peer that took this
/// process for dead): a finished job's status is never overwritten. Whether it was stored.
async fn store_outcome(
	db: &PgPool,
	id: JobId,
	status: JobStatus,
	error: Option<&str>,
) -> Result<bool, sqlx::Error> {
	let stored = sqlx::query(
		"UPDATE jobs SET status = $2, error = $3, finished_at = NOW() WHERE id = $1 AND status = 'running'",
	)
	.bind(id)
	.bind(status)
	.bind(error)
	.execute(db)
	.await?;
	Ok(stored.rows_affected() == 1)
}

/// Cancels a queued job outright or signals a running one. Returns whether
/// the job was in a cancellable state.
pub async fn cancel(state: &AppState, id: JobId) -> Result<bool, sqlx::Error> {
	let queued = sqlx::query_as::<_, (JobKind, i64)>(
		"UPDATE jobs SET status = 'cancelled', finished_at = NOW()
		WHERE id = $1 AND status = 'queued' RETURNING kind, target_id",
	)
	.bind(id)
	.fetch_optional(&state.db)
	.await?;
	if let Some((kind, target_id)) = queued {
		fail_target(state, kind, target_id, &JobFailure::Cancelled).await;
		return Ok(true);
	}
	let token = state.jobs.running().get(&id).cloned();
	Ok(token.is_some_and(|t| {
		t.cancel();
		true
	}))
}

/// Cancels every queued job and signals every running one that shares `lock`: what a
/// delete does before it takes the row the jobs are about.
pub async fn cancel_active(state: &AppState, lock: LockKey) -> Result<(), sqlx::Error> {
	let active: Vec<JobId> = sqlx::query_scalar(
		"SELECT id FROM jobs WHERE lock_key = $1 AND status IN ('queued', 'running')",
	)
	.bind(lock.to_string())
	.fetch_all(&state.db)
	.await?;
	for job in active {
		cancel(state, job).await?;
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	const INSTANCE: i64 = 1;

	async fn seed_server(db: &PgPool) -> i64 {
		let team = crypto::generate_id();
		let server = crypto::generate_id();
		sqlx::query("INSERT INTO teams (id, name, slug, logo) VALUES ($1, 't', $2, '')")
			.bind(team)
			.bind(format!("t{team}"))
			.execute(db)
			.await
			.unwrap();
		sqlx::query(
			"INSERT INTO servers (id, team_id, name, hostname, podman_socket_path, is_local)
			VALUES ($1, $2, 'local', 'localhost', '/run/podman.sock', TRUE)",
		)
		.bind(server)
		.bind(team)
		.execute(db)
		.await
		.unwrap();
		server
	}

	async fn queue(db: &PgPool, server: i64, lock: &str) {
		sqlx::query(
			"INSERT INTO jobs (id, kind, server_id, target_id, lock_key) VALUES ($1, 'deploy', $2, $1, $3)",
		)
		.bind(crypto::generate_id())
		.bind(server)
		.bind(lock)
		.execute(db)
		.await
		.unwrap();
	}

	fn secs(n: u64) -> Duration {
		Duration::from_secs(n)
	}

	#[test]
	fn a_canary_stretches_the_deadline_by_its_own_timeout_and_a_plain_deploy_does_not() {
		let base = Duration::from_hours(1);
		assert_eq!(
			limit(base, None),
			Limit {
				after: secs(3600),
				canary: false,
				predeploy: false
			}
		);
		// 5 % every 300 s: ceil(100/5) * 300 + 300 = 6300 s of rollout, after the build.
		// A policy that would run for a hundred days gets one day, not a hundred.
		assert_eq!(
			limit(base, Some(8_640_300)),
			Limit {
				after: secs(3600 + 86_700),
				canary: true,
				predeploy: false
			}
		);
		assert_eq!(
			limit(base, Some(6300)),
			Limit {
				after: secs(9900),
				canary: true,
				predeploy: false
			}
		);
	}

	#[tokio::test(start_paused = true)]
	async fn a_deploy_is_cancelled_at_the_deadline_and_a_canary_rollout_of_the_same_length_is_not()
	{
		// A deploy that needs 25 s with a 10 s deadline: cancelled, and the message names the limit.
		let token = CancellationToken::new();
		let result = within_deadline(limit(secs(10), None), secs(5), &token, async {
			tokio::time::sleep(secs(25)).await;
			Ok(())
		})
		.await;
		assert!(matches!(
			&result,
			Err(JobFailure::Failed(m))
				if m == "the deploy ran longer than 1 minute (DEPLOY_DEADLINE_MINUTES) and was stopped"
		));
		assert!(token.is_cancelled());

		// The same 25 s with a canary timeout of 30 s on top of the 10 s: finishes.
		let token = CancellationToken::new();
		let result = within_deadline(limit(secs(10), Some(30)), secs(5), &token, async {
			tokio::time::sleep(secs(25)).await;
			Ok(())
		})
		.await;
		assert!(result.is_ok());
		assert!(!token.is_cancelled());

		// A canary that outlasts even that names the canary limit.
		let result = within_deadline(
			limit(secs(10), Some(30)),
			secs(5),
			&CancellationToken::new(),
			async {
				tokio::time::sleep(secs(100)).await;
				Ok(())
			},
		)
		.await;
		assert!(matches!(
			&result,
			Err(JobFailure::Failed(m)) if m.starts_with("the canary deploy ran longer than 1 minute")
		));
	}

	#[tokio::test(start_paused = true)]
	async fn a_job_past_its_deadline_is_cancelled_and_cleans_up() {
		let token = CancellationToken::new();
		let seen = token.clone();
		let cleaned_up = std::sync::atomic::AtomicBool::new(false);
		let work = async {
			seen.cancelled().await;
			cleaned_up.store(true, std::sync::atomic::Ordering::SeqCst);
			Err(JobFailure::Cancelled)
		};
		let result =
			within_deadline(limit(Duration::from_hours(1), None), secs(60), &token, work).await;
		assert!(matches!(
			result,
			Err(JobFailure::Failed(m))
				if m == "the deploy ran longer than 60 minutes (DEPLOY_DEADLINE_MINUTES) and was stopped"
		));
		assert!(cleaned_up.load(std::sync::atomic::Ordering::SeqCst));
	}

	#[tokio::test(start_paused = true)]
	async fn a_job_that_ignores_the_cancel_is_dropped_after_the_grace() {
		let token = CancellationToken::new();
		let result = within_deadline(
			limit(secs(10), None),
			secs(5),
			&token,
			std::future::pending(),
		)
		.await;
		assert!(matches!(result, Err(JobFailure::Failed(_))));
		assert!(token.is_cancelled());
	}

	#[tokio::test(start_paused = true)]
	async fn a_job_that_finishes_in_time_keeps_its_own_result() {
		let token = CancellationToken::new();
		let result = within_deadline(limit(secs(10), None), secs(5), &token, async {
			Err(JobFailure::Failed("build failed".to_owned()))
		})
		.await;
		assert!(matches!(result, Err(JobFailure::Failed(m)) if m == "build failed"));
		assert!(!token.is_cancelled());
	}

	#[sqlx::test(migrator = "crate::db::MIGRATOR")]
	async fn scanning_jobs_never_take_a_deploy_slot(db: PgPool) {
		let server = seed_server(&db).await;
		// The server is busy with two deploys.
		for lock in ["app:1", "app:2"] {
			queue(&db, server, lock).await;
			claim(&db, MAX_JOBS_PER_SERVER, INSTANCE)
				.await
				.unwrap()
				.unwrap();
		}
		queue(&db, server, "app:3").await;
		assert!(
			claim(&db, MAX_JOBS_PER_SERVER, INSTANCE)
				.await
				.unwrap()
				.is_none()
		);

		// A scan still runs; a second scan of the same server waits for the first.
		for kind in ["image_scan", "image_scan", "image_rescan"] {
			sqlx::query(
				"INSERT INTO jobs (id, kind, server_id, target_id, lock_key) VALUES ($1, $2, $3, $1, $4)",
			)
			.bind(crypto::generate_id())
			.bind(kind)
			.bind(server)
			.bind(format!("scan:{server}"))
			.execute(&db)
			.await
			.unwrap();
		}
		let scan = claim(&db, MAX_JOBS_PER_SERVER, INSTANCE)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(scan.kind, super::super::JobKind::ImageScan);
		assert!(
			claim(&db, MAX_JOBS_PER_SERVER, INSTANCE)
				.await
				.unwrap()
				.is_none()
		);
	}

	#[sqlx::test(migrator = "crate::db::MIGRATOR")]
	async fn on_a_full_server_only_the_slot_free_kinds_are_claimed(db: PgPool) {
		use JobKind as K;
		let free = [
			K::ImageScan,
			K::ImageRescan,
			K::CronRun,
			K::EnvironmentClone,
			K::Preview,
			K::ApplicationMove,
			K::ServerDrain,
			K::BundleRestart,
		];
		let server = seed_server(&db).await;
		for lock in ["app:1", "app:2"] {
			queue(&db, server, lock).await;
			claim(&db, MAX_JOBS_PER_SERVER, INSTANCE)
				.await
				.unwrap()
				.unwrap();
		}
		for &kind in K::ALL {
			sqlx::query(
				"INSERT INTO jobs (id, kind, server_id, target_id, lock_key) VALUES ($1, $2, $3, $1, 'x')",
			)
			.bind(crypto::generate_id())
			.bind(kind)
			.bind(server)
			.execute(&db)
			.await
			.unwrap();
			let claimed = claim(&db, MAX_JOBS_PER_SERVER, INSTANCE).await.unwrap();
			assert_eq!(claimed.is_some(), free.contains(&kind), "{kind:?}");
			sqlx::query("DELETE FROM jobs WHERE lock_key = 'x'")
				.execute(&db)
				.await
				.unwrap();
		}
	}

	#[sqlx::test(migrator = "crate::db::MIGRATOR")]
	async fn same_lock_key_runs_one_at_a_time(db: PgPool) {
		let server = seed_server(&db).await;
		queue(&db, server, "app:1").await;
		queue(&db, server, "app:1").await;

		let first = claim(&db, MAX_JOBS_PER_SERVER, INSTANCE)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(first.status, JobStatus::Running);
		assert!(
			claim(&db, MAX_JOBS_PER_SERVER, INSTANCE)
				.await
				.unwrap()
				.is_none()
		);
	}

	#[sqlx::test(migrator = "crate::db::MIGRATOR")]
	async fn server_runs_at_most_max_jobs(db: PgPool) {
		let server = seed_server(&db).await;
		for lock in ["app:1", "app:2", "app:3"] {
			queue(&db, server, lock).await;
		}

		assert!(
			claim(&db, MAX_JOBS_PER_SERVER, INSTANCE)
				.await
				.unwrap()
				.is_some()
		);
		assert!(
			claim(&db, MAX_JOBS_PER_SERVER, INSTANCE)
				.await
				.unwrap()
				.is_some()
		);
		assert!(
			claim(&db, MAX_JOBS_PER_SERVER, INSTANCE)
				.await
				.unwrap()
				.is_none()
		);
	}

	#[sqlx::test(migrator = "crate::db::MIGRATOR")]
	async fn claims_of_two_processes_queue_behind_each_other(db: PgPool) {
		let server = seed_server(&db).await;
		queue(&db, server, "app:1").await;
		queue(&db, server, "app:1").await;
		// One process has claimed and not yet committed.
		let mut tx = db.begin().await.unwrap();
		sqlx::query("SELECT pg_advisory_xact_lock($1)")
			.bind(CLAIM_LOCK)
			.execute(&mut *tx)
			.await
			.unwrap();
		let first = claim_one(&mut tx, MAX_JOBS_PER_SERVER, INSTANCE)
			.await
			.unwrap();
		assert!(first.is_some());
		let second = tokio::spawn({
			let db = db.clone();
			async move { claim(&db, MAX_JOBS_PER_SERVER, 2).await.unwrap() }
		});
		crate::teams::delete_tests::until_waiting(&db, 1).await;
		tx.commit().await.unwrap();
		assert!(
			second.await.unwrap().is_none(),
			"a second job of lock key app:1 was claimed while the first was running"
		);
	}

	#[sqlx::test(migrator = "crate::db::MIGRATOR")]
	async fn a_starting_process_fails_only_the_jobs_of_processes_that_are_gone(db: PgPool) {
		let server = seed_server(&db).await;
		let (alive, dead) = (7_001_i64, 7_002_i64);
		for (lock, owner) in [
			("app:1", Some(alive)),
			("app:2", Some(dead)),
			("app:3", None),
		] {
			queue(&db, server, lock).await;
			sqlx::query("UPDATE jobs SET status = 'running', claimed_by = $2 WHERE lock_key = $1")
				.bind(lock)
				.bind(owner)
				.execute(&db)
				.await
				.unwrap();
		}
		// The other control plane is still up: its liveness lock is held.
		let mut other = sqlx::PgConnection::connect_with(&db.connect_options())
			.await
			.unwrap();
		sqlx::query("SELECT pg_advisory_lock($1)")
			.bind(alive)
			.execute(&mut other)
			.await
			.unwrap();

		recover(&crate::tests::state(db.clone())).await.unwrap();

		let rows: Vec<(String, String)> =
			sqlx::query_as("SELECT lock_key, status FROM jobs ORDER BY lock_key")
				.fetch_all(&db)
				.await
				.unwrap();
		assert_eq!(
			rows,
			[
				("app:1".to_owned(), "running".to_owned()),
				("app:2".to_owned(), "failed".to_owned()),
				("app:3".to_owned(), "failed".to_owned()),
			]
		);
	}
	async fn run_as(db: &PgPool, owner: i64, lock: &str, beat: &str) -> JobId {
		let server = seed_server(db).await;
		queue(db, server, lock).await;
		sqlx::query_scalar(
			"UPDATE jobs SET status = 'running', claimed_by = $2,
				heartbeat_at = NOW() - make_interval(secs => $3::float8)
			WHERE lock_key = $1 RETURNING id",
		)
		.bind(lock)
		.bind(owner)
		.bind(beat.parse::<f64>().unwrap())
		.fetch_one(db)
		.await
		.unwrap()
	}

	#[sqlx::test(migrator = "crate::db::MIGRATOR")]
	async fn a_beat_does_not_wait_for_a_stale_session_that_still_holds_the_lock(db: PgPool) {
		let a = crate::tests::state(db.clone());
		let job = run_as(&db, a.jobs.instance, "app:1", "300").await;
		// The old liveness session, which the database has not noticed is dead.
		let mut old = sqlx::PgConnection::connect_with(&db.connect_options())
			.await
			.unwrap();
		sqlx::query("SELECT pg_advisory_lock($1)")
			.bind(a.jobs.instance)
			.execute(&mut old)
			.await
			.unwrap();

		tokio::time::timeout(Duration::from_secs(10), keep(&a))
			.await
			.expect("the beat waited for the old session's lock")
			.unwrap();

		let beat: bool = sqlx::query_scalar(
			"SELECT heartbeat_at > NOW() - INTERVAL '1 minute' FROM jobs WHERE id = $1",
		)
		.bind(job)
		.fetch_one(&db)
		.await
		.unwrap();
		assert!(beat, "the beat did not refresh the heartbeat");
		assert!(a.jobs.liveness.lock().await.is_none());

		// The old session ends; the next beat takes the lock.
		drop(old);
		for _ in 0..50 {
			keep(&a).await.unwrap();
			if a.jobs.liveness.lock().await.is_some() {
				return;
			}
			tokio::time::sleep(Duration::from_millis(100)).await;
		}
		panic!("the beat never took the lock after the old session ended");
	}

	async fn status_of(db: &PgPool, id: JobId) -> String {
		sqlx::query_scalar("SELECT status::text FROM jobs WHERE id = $1")
			.bind(id)
			.fetch_one(db)
			.await
			.unwrap()
	}

	#[sqlx::test(migrator = "crate::db::MIGRATOR")]
	async fn a_peer_keeps_the_job_of_a_process_that_lost_its_liveness_connection(db: PgPool) {
		let a = crate::tests::state(db.clone());
		let b = crate::tests::state(db.clone());
		// A runs the job and beats, but its liveness lock is gone: it never held one here.
		let job = run_as(&db, a.jobs.instance, "app:1", "1").await;

		recover(&b).await.unwrap();
		assert_eq!(status_of(&db, job).await, "running");

		// Silent for longer than a beat can be late, with the lock still free: A is gone.
		sqlx::query("UPDATE jobs SET heartbeat_at = NOW() - INTERVAL '5 minutes'")
			.execute(&db)
			.await
			.unwrap();
		keep(&b).await.unwrap();
		assert_eq!(status_of(&db, job).await, "failed");
	}

	#[sqlx::test(migrator = "crate::db::MIGRATOR")]
	async fn a_silent_process_that_still_holds_its_lock_keeps_its_job_until_the_database_drops_it(
		db: PgPool,
	) {
		let (a, b) = (
			crate::tests::state(db.clone()),
			crate::tests::state(db.clone()),
		);
		let job = run_as(&db, a.jobs.instance, "app:1", "300").await;
		// A's host is unreachable: it has not beaten for five minutes, and the database has not
		// noticed that its session is dead.
		let mut backend = sqlx::PgConnection::connect_with(&db.connect_options())
			.await
			.unwrap();
		sqlx::query("SELECT pg_advisory_lock($1)")
			.bind(a.jobs.instance)
			.execute(&mut backend)
			.await
			.unwrap();
		recover(&b).await.unwrap();
		keep(&b).await.unwrap();
		assert_eq!(status_of(&db, job).await, "running");

		// The database drops the session: nothing holds the lock and the heartbeat is stale.
		drop(backend);
		for _ in 0..50 {
			keep(&b).await.unwrap();
			if status_of(&db, job).await == "failed" {
				return;
			}
			tokio::time::sleep(Duration::from_millis(100)).await;
		}
		panic!("the job of the process that is gone was never failed");
	}

	#[sqlx::test(migrator = "crate::db::MIGRATOR")]
	async fn the_liveness_session_asks_the_database_to_drop_it_when_the_host_is_unreachable(
		db: PgPool,
	) {
		let mut live = take_liveness(&crate::tests::state(db.clone()), true)
			.await
			.unwrap()
			.unwrap();
		let sources: Vec<(String, String)> = sqlx::query_as(
			"SELECT name, source FROM pg_settings WHERE name LIKE 'tcp_keepalives_%' ORDER BY name",
		)
		.fetch_all(&mut live)
		.await
		.unwrap();
		assert_eq!(
			sources.iter().map(|(_, s)| s.as_str()).collect::<Vec<_>>(),
			["session", "session", "session"],
			"{sources:?}"
		);
	}

	#[sqlx::test(migrator = "crate::db::MIGRATOR")]
	async fn a_beat_takes_the_liveness_lock_again_and_refreshes_the_heartbeat(db: PgPool) {
		let a = crate::tests::state(db.clone());
		let b = crate::tests::state(db.clone());
		let job = run_as(&db, a.jobs.instance, "app:1", "300").await;

		keep(&a).await.unwrap();

		// B finds A's lock held and its heartbeat fresh: the job stays.
		recover(&b).await.unwrap();
		assert_eq!(status_of(&db, job).await, "running");
		let mut probe = sqlx::PgConnection::connect_with(&db.connect_options())
			.await
			.unwrap();
		let free: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
			.bind(a.jobs.instance)
			.fetch_one(&mut probe)
			.await
			.unwrap();
		assert!(!free, "the beat did not take the liveness lock");
	}

	#[sqlx::test(migrator = "crate::db::MIGRATOR")]
	async fn a_job_failed_by_a_peer_is_not_overwritten_when_its_process_finishes(db: PgPool) {
		let a = crate::tests::state(db.clone());
		let job = run_as(&db, a.jobs.instance, "app:1", "300").await;
		recover(&crate::tests::state(db.clone())).await.unwrap();
		assert_eq!(status_of(&db, job).await, "failed");

		assert!(
			!store_outcome(&db, job, JobStatus::Succeeded, None)
				.await
				.unwrap()
		);
		assert_eq!(status_of(&db, job).await, "failed");

		let running = run_as(&db, a.jobs.instance, "app:2", "1").await;
		assert!(
			store_outcome(&db, running, JobStatus::Succeeded, None)
				.await
				.unwrap()
		);
		assert_eq!(status_of(&db, running).await, "succeeded");
	}
}
