//! Durable job queue: rows in `jobs` are claimed by [`worker`] and executed
//! against a server's agent. This module holds the row type, enqueueing and
//! the mapping from a failed job onto the row it was acting on.

#[cfg(test)]
mod fail_tests;
mod lock;
pub mod worker;

use sqlx::PgExecutor;

use crate::ids::{JobId, ServerId, StackId};
use crate::state::AppState;

pub use lock::LockKey;

/// Declares the enum together with `ALL`, so no kind can be missing from it.
macro_rules! job_kinds {
	($(#[$meta:meta])* pub enum $name:ident { $($(#[$doc:meta])* $kind:ident,)+ }) => {
		$(#[$meta])*
		pub enum $name {
			$($(#[$doc])* $kind,)+
		}

		impl $name {
			pub const ALL: &[Self] = &[$(Self::$kind),+];
		}
	};
}

job_kinds! {
	/// What a job does; `target_id` points at the row of the matching table.
	#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, serde::Serialize, serde::Deserialize)]
	#[sqlx(type_name = "varchar", rename_all = "snake_case")]
	#[serde(rename_all = "snake_case")]
	pub enum JobKind {
		/// `target_id` is a deployment id.
		Deploy,
		/// `target_id` is a server id.
		ServerBootstrap,
		/// `target_id` is a database id.
		DatabaseProvision,
		/// `target_id` is a database id.
		DatabaseStart,
		/// `target_id` is a database id.
		DatabaseStop,
		/// `target_id` is a database id.
		DatabaseRemove,
		/// `target_id` is a database id.
		DatabasePurge,
		/// `target_id` is a database id. Makes its connection pooler match its settings.
		DatabasePooler,
		/// `target_id` is a bucket id. Deploys its engine and sets it up.
		BucketDeploy,
		/// `target_id` is a bucket id. Brings a running engine in line with the row.
		BucketConfigure,
		/// `target_id` is a bucket id.
		BucketStop,
		/// `target_id` is a bucket id. Removes the bucket and keeps its data volume.
		BucketRemove,
		/// `target_id` is a bucket id. Like [`JobKind::BucketRemove`], and deletes the volume.
		BucketPurge,
		/// `target_id` is a database id. Takes its open version upgrade or roll back one phase
		/// further, and removes copies whose retention ended.
		DatabaseUpgrade,
		/// `target_id` is a backup id.
		Backup,
		/// `target_id` is a backup id, not a database id.
		Restore,
		/// `target_id` is a restore drill id. Restores the drill's backup into a throwaway copy
		/// of the database and counts its tables; the real database is never touched.
		RestoreDrill,
		/// `target_id` is a `pitr_base_backups` id. Runs `pg_basebackup` in the database's container
		/// and uploads it to the backup target.
		PitrBase,
		/// `target_id` is the id of a new database that is being built from a base backup and WAL
		/// of another, to the time it was asked for.
		PitrRestore,
		/// `target_id` is a control plane backup id. Dumps podkit's own Postgres on one server's
		/// agent, encrypted to the instance's age recipient, and uploads it.
		ControlPlaneBackup,
		/// `target_id` is a model file id.
		ModelDownload,
		/// `target_id` is a model id. Deploys the engine container and waits until it answers.
		ModelStart,
		/// `target_id` is a model id.
		ModelStop,
		/// `target_id` is a model id.
		ModelRemove,
		/// `target_id` is a stack id. Translates the compose file and deploys what changed.
		StackDeploy,
		/// `target_id` is a stack id.
		StackStop,
		/// `target_id` is a stack id. Removes containers and network, keeps volumes.
		StackRemove,
		/// `target_id` is a stack id. Like [`JobKind::StackRemove`], and deletes the volumes.
		StackPurge,
		/// `target_id` is a stack service id.
		StackRestartService,
		/// `target_id` is an image scan id. Resolves the image, scans it and stores the findings.
		ImageScan,
		/// `target_id` is a server id. Runs Grype over the stored SBOMs of its running images.
		ImageRescan,
		/// `target_id` is a cron run id. Runs a scheduled task's command once.
		CronRun,
		/// `target_id` is a volume backup id.
		VolumeBackup,
		/// `target_id` is a volume restore id.
		VolumeRestore,
		/// `target_id` is an environment clone id. Provisions the cloned databases, copies their
		/// data and the volumes when asked, and deploys; the report says what each step did.
		EnvironmentClone,
		/// `target_id` is a preview id. Brings the pull request's preview up (or redeploys it) and
		/// runs its post-deploy command, or takes it down when the preview is `removing`.
		Preview,
		/// `target_id` is an application id. Starts the Tailscale sidecar and waits for its node.
		TailscaleStart,
		/// `target_id` is an application id. Logs the node out and removes the sidecar.
		TailscaleRemove,
		/// `target_id` is an application move id. Copies the application to another server and
		/// switches it over; waits for the backup, restore and deploy jobs it queues.
		ApplicationMove,
		/// `target_id` is a server drain id. Moves the server's applications one at a time.
		ServerDrain,
		/// `target_id` is the id of the rows of `bundle_stopped` a bundle export wrote. Starts
		/// what it stopped on this server, when the export could not.
		BundleRestart,
	}
}

impl JobKind {
	/// Whether a job of this kind counts against the running jobs of its server. Scans and cron
	/// runs do not: scans have a lane of their own (one at a time per server, by lock key), and
	/// a run of a scheduled task is policed by its task's concurrency policy, so a deploy never
	/// waits for either and neither waits for a deploy. Nor does an environment clone, a
	/// preview, an application move or a server drain: each mostly waits for the jobs it
	/// queues, which need the slots. A bundle restart is inserted already running.
	pub const fn takes_slot(self) -> bool {
		match self {
			Self::ImageScan
			| Self::ImageRescan
			| Self::CronRun
			| Self::EnvironmentClone
			| Self::Preview
			| Self::ApplicationMove
			| Self::ServerDrain
			| Self::BundleRestart => false,
			Self::Deploy
			| Self::ServerBootstrap
			| Self::DatabaseProvision
			| Self::DatabaseStart
			| Self::DatabaseStop
			| Self::DatabaseRemove
			| Self::DatabasePurge
			| Self::DatabasePooler
			| Self::BucketDeploy
			| Self::BucketConfigure
			| Self::BucketStop
			| Self::BucketRemove
			| Self::BucketPurge
			| Self::DatabaseUpgrade
			| Self::Backup
			| Self::Restore
			| Self::RestoreDrill
			| Self::PitrBase
			| Self::PitrRestore
			| Self::ControlPlaneBackup
			| Self::ModelDownload
			| Self::ModelStart
			| Self::ModelStop
			| Self::ModelRemove
			| Self::StackDeploy
			| Self::StackStop
			| Self::StackRemove
			| Self::StackPurge
			| Self::StackRestartService
			| Self::VolumeBackup
			| Self::VolumeRestore
			| Self::TailscaleStart
			| Self::TailscaleRemove => true,
		}
	}

	/// Whether the job is one a database's page shows as what was last done to it. Its
	/// `target_id` is then the database.
	pub const fn changes_database(self) -> bool {
		match self {
			Self::DatabaseProvision
			| Self::DatabaseStart
			| Self::DatabaseStop
			| Self::DatabaseRemove
			| Self::DatabasePurge
			| Self::PitrRestore
			| Self::DatabaseUpgrade => true,
			Self::Deploy
			| Self::ServerBootstrap
			| Self::DatabasePooler
			| Self::BucketDeploy
			| Self::BucketConfigure
			| Self::BucketStop
			| Self::BucketRemove
			| Self::BucketPurge
			| Self::Backup
			| Self::Restore
			| Self::RestoreDrill
			| Self::PitrBase
			| Self::ControlPlaneBackup
			| Self::ModelDownload
			| Self::ModelStart
			| Self::ModelStop
			| Self::ModelRemove
			| Self::StackDeploy
			| Self::StackStop
			| Self::StackRemove
			| Self::StackPurge
			| Self::StackRestartService
			| Self::ImageScan
			| Self::ImageRescan
			| Self::CronRun
			| Self::VolumeBackup
			| Self::VolumeRestore
			| Self::EnvironmentClone
			| Self::Preview
			| Self::TailscaleStart
			| Self::TailscaleRemove
			| Self::ApplicationMove
			| Self::ServerDrain
			| Self::BundleRestart => false,
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, serde::Serialize, serde::Deserialize)]
#[sqlx(type_name = "varchar", rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
	Queued,
	Running,
	Succeeded,
	Failed,
	Cancelled,
}

/// A row of `jobs`.
#[derive(Debug, Clone, sqlx::FromRow)]
#[allow(
	dead_code,
	reason = "columns are read by the slices that run and display jobs"
)]
pub struct Job {
	pub id: JobId,
	pub kind: JobKind,
	pub server_id: ServerId,
	pub target_id: i64,
	pub lock_key: String,
	pub status: JobStatus,
	pub error: Option<String>,
}

/// Why a job did not succeed.
#[derive(Debug, Clone)]
pub enum JobFailure {
	Cancelled,
	Failed(String),
}

/// Inserts a queued job and wakes the dispatcher. Jobs sharing a `lock`
/// never run concurrently.
pub async fn enqueue(
	state: &AppState,
	kind: JobKind,
	server: ServerId,
	target_id: i64,
	lock: LockKey,
) -> Result<JobId, sqlx::Error> {
	let id = insert(&state.db, kind, server, target_id, lock).await?;
	state.jobs.notify.notify_one();
	Ok(id)
}

/// Inserts a queued job without waking the dispatcher: for a caller that does it inside its own
/// transaction and notifies once that commits.
pub async fn insert(
	db: impl PgExecutor<'_>,
	kind: JobKind,
	server: ServerId,
	target_id: i64,
	lock: LockKey,
) -> Result<JobId, sqlx::Error> {
	let id = JobId::generate();
	sqlx::query(
		"INSERT INTO jobs (id, kind, server_id, target_id, lock_key) VALUES ($1, $2, $3, $4, $5)",
	)
	.bind(id)
	.bind(kind)
	.bind(server)
	.bind(target_id)
	.bind(lock.to_string())
	.execute(db)
	.await?;
	Ok(id)
}

/// The newest job of `kind` for `target_id`.
pub async fn latest_for(
	db: impl PgExecutor<'_>,
	kind: JobKind,
	target_id: i64,
) -> Result<Option<Job>, sqlx::Error> {
	sqlx::query_as::<_, Job>(
		"SELECT id, kind, server_id, target_id, lock_key, status, error FROM jobs
		WHERE kind = $1 AND target_id = $2 ORDER BY id DESC LIMIT 1",
	)
	.bind(kind)
	.bind(target_id)
	.fetch_optional(db)
	.await
}

/// The newest provision, start, stop, remove or purge job of a database.
pub async fn latest_for_database(
	db: impl PgExecutor<'_>,
	database: i64,
) -> Result<Option<Job>, sqlx::Error> {
	let kinds: Vec<JobKind> = JobKind::ALL
		.iter()
		.copied()
		.filter(|k| k.changes_database())
		.collect();
	sqlx::query_as::<_, Job>(
		"SELECT id, kind, server_id, target_id, lock_key, status, error FROM jobs
		WHERE kind = ANY($2) AND target_id = $1
		ORDER BY id DESC LIMIT 1",
	)
	.bind(database)
	.bind(kinds)
	.fetch_optional(db)
	.await
}

/// The newest deploy, stop, remove or purge job of a stack, or restart job of
/// one of its services.
pub async fn latest_for_stack(
	db: impl PgExecutor<'_>,
	stack: i64,
) -> Result<Option<Job>, sqlx::Error> {
	sqlx::query_as::<_, Job>(
		"SELECT id, kind, server_id, target_id, lock_key, status, error FROM jobs
		WHERE lock_key = $1 ORDER BY id DESC LIMIT 1",
	)
	.bind(LockKey::Stack(StackId(stack)).to_string())
	.fetch_optional(db)
	.await
}

/// Whether a queued or running job of `kind` exists for `target_id`.
pub async fn active_exists(
	db: impl PgExecutor<'_>,
	kind: JobKind,
	target_id: i64,
) -> Result<bool, sqlx::Error> {
	sqlx::query_scalar(
		"SELECT EXISTS (SELECT 1 FROM jobs
		WHERE kind = $1 AND target_id = $2 AND status IN ('queued', 'running'))",
	)
	.bind(kind)
	.bind(target_id)
	.fetch_one(db)
	.await
}

/// Reflects a failed or cancelled job onto the row it was acting on. A
/// missing row is ignored; database errors are logged, not returned, because
/// callers are already on a failure path.
#[allow(clippy::too_many_lines, reason = "one arm per job kind")]
pub async fn fail_target(state: &AppState, kind: JobKind, target_id: i64, failure: &JobFailure) {
	let result = match kind {
		JobKind::Deploy => {
			let (status, message) = match failure {
				JobFailure::Cancelled => ("cancelled", "cancelled"),
				JobFailure::Failed(m) => ("failed", m.as_str()),
			};
			// The status guard keeps a deployment that already went live from being rewritten.
			sqlx::query(
				"UPDATE deployments SET status = $2, error_message = $3, finished_at = NOW()
				WHERE id = $1 AND status IN ('queued', 'building', 'deploying')",
			)
			.bind(target_id)
			.bind(status)
			.bind(message)
			.execute(&state.db)
			.await
		}
		JobKind::ServerBootstrap => {
			let message = match failure {
				JobFailure::Cancelled => "agent bootstrap cancelled",
				JobFailure::Failed(m) => m.as_str(),
			};
			sqlx::query(
				"UPDATE servers SET status = 'unreachable', status_message = $2, updated_at = NOW()
				WHERE id = $1",
			)
			.bind(target_id)
			.bind(message)
			.execute(&state.db)
			.await
		}
		JobKind::DatabaseProvision
		| JobKind::DatabaseStart
		| JobKind::DatabaseStop
		| JobKind::PitrRestore => {
			let message = match failure {
				JobFailure::Cancelled => "cancelled",
				JobFailure::Failed(m) => m.as_str(),
			};
			sqlx::query(
				"UPDATE databases SET status = 'failed', status_message = $2, updated_at = NOW()
				WHERE id = $1 AND status <> 'upgrading'",
			)
			.bind(target_id)
			.bind(message)
			.execute(&state.db)
			.await
		}
		JobKind::DatabaseRemove | JobKind::DatabasePurge => {
			sqlx::query("UPDATE databases SET status = 'failed', updated_at = NOW() WHERE id = $1")
				.bind(target_id)
				.execute(&state.db)
				.await
		}
		JobKind::BucketDeploy
		| JobKind::BucketConfigure
		| JobKind::BucketStop
		| JobKind::BucketRemove
		| JobKind::BucketPurge => {
			crate::buckets::run::fail(state, kind, crate::ids::BucketId(target_id), failure).await
		}
		JobKind::DatabasePooler => {
			let message = match failure {
				JobFailure::Cancelled => "cancelled",
				JobFailure::Failed(m) => m.as_str(),
			};
			crate::databases::pooler::set_message(
				&state.db,
				crate::ids::DatabaseId(target_id),
				message,
			)
			.await
		}
		JobKind::DatabaseUpgrade => {
			crate::databases::upgrade::job_failed(state, crate::ids::DatabaseId(target_id), failure)
				.await
		}
		JobKind::Backup => {
			let message = match failure {
				JobFailure::Cancelled => "cancelled",
				JobFailure::Failed(m) => m.as_str(),
			};
			// The status guard keeps a finished backup from being rewritten.
			sqlx::query(
				"UPDATE backups SET status = 'failed', error = $2, finished_at = NOW()
				WHERE id = $1 AND status IN ('queued', 'running')",
			)
			.bind(target_id)
			.bind(message)
			.execute(&state.db)
			.await
		}
		// A failed restore leaves the dump intact and restorable, so it is
		// reported on the database instead of the backup.
		JobKind::Restore => {
			let message = match failure {
				JobFailure::Cancelled => "restore cancelled".to_owned(),
				JobFailure::Failed(m) => format!("restore failed: {m}"),
			};
			sqlx::query(
				"UPDATE databases SET status_message = $2, updated_at = NOW()
				WHERE id = (SELECT database_id FROM backups WHERE id = $1)",
			)
			.bind(target_id)
			.bind(message)
			.execute(&state.db)
			.await
		}
		// The drill row says how it ended; the database and its backup are untouched.
		JobKind::RestoreDrill => crate::backups::drills::fail(state, target_id, failure).await,
		JobKind::PitrBase => {
			let message = match failure {
				JobFailure::Cancelled => "cancelled",
				JobFailure::Failed(m) => m.as_str(),
			};
			crate::backups::pitr::fail_base(&state.db, target_id, message).await
		}
		JobKind::ControlPlaneBackup => {
			crate::control_plane_backup::fail(state, target_id, failure).await
		}
		// The volume keeps what was downloaded, so a retry resumes.
		JobKind::ModelDownload => {
			let message = match failure {
				JobFailure::Cancelled => "cancelled",
				JobFailure::Failed(m) => m.as_str(),
			};
			sqlx::query(
				"UPDATE model_files SET status = 'failed', error = $2, updated_at = NOW()
				WHERE id = $1 AND status IN ('queued', 'downloading')",
			)
			.bind(target_id)
			.bind(message)
			.execute(&state.db)
			.await
		}
		// A failed removal leaves the row so it can be retried. A start or stop that
		// fails after a removal was requested must not hide the removal.
		JobKind::ModelStart | JobKind::ModelStop | JobKind::ModelRemove => {
			let message = match failure {
				JobFailure::Cancelled => "cancelled",
				JobFailure::Failed(m) => m.as_str(),
			};
			sqlx::query(
				"UPDATE models SET status = 'failed', error = $2, updated_at = NOW()
				WHERE id = $1 AND ($3 OR status <> 'removing')",
			)
			.bind(target_id)
			.bind(message)
			.bind(kind == JobKind::ModelRemove)
			.execute(&state.db)
			.await
		}
		// A failed removal leaves the row so it can be retried.
		JobKind::StackDeploy | JobKind::StackStop | JobKind::StackRemove | JobKind::StackPurge => {
			let message = match failure {
				JobFailure::Cancelled => "cancelled",
				JobFailure::Failed(m) => m.as_str(),
			};
			sqlx::query(
				"UPDATE stacks SET status = 'failed', status_message = $2, updated_at = NOW()
				WHERE id = $1",
			)
			.bind(target_id)
			.bind(message)
			.execute(&state.db)
			.await
		}
		JobKind::StackRestartService => {
			let message = match failure {
				JobFailure::Cancelled => "cancelled",
				JobFailure::Failed(m) => m.as_str(),
			};
			sqlx::query(
				"UPDATE stack_services SET status = 'failed', status_message = $2, updated_at = NOW()
				WHERE id = $1",
			)
			.bind(target_id)
			.bind(message)
			.execute(&state.db)
			.await
		}
		// A failed scan never touches the resource it was scanning.
		JobKind::ImageScan => {
			let message = match failure {
				JobFailure::Cancelled => "cancelled",
				JobFailure::Failed(m) => m.as_str(),
			};
			sqlx::query(
				"UPDATE image_scans SET status = 'failed', error = $2, finished_at = NOW()
				WHERE id = $1 AND status IN ('queued', 'scanning')",
			)
			.bind(target_id)
			.bind(message)
			.execute(&state.db)
			.await
		}
		// The daily rescan keeps the findings it had when it fails.
		JobKind::ImageRescan => {
			tracing::warn!(target_id, ?failure, "daily rescan did not finish");
			return;
		}
		// The run row says how it ended; a cancelled one is the user's doing.
		JobKind::CronRun => {
			let (status, message) = match failure {
				JobFailure::Cancelled => (crate::cron::RunStatus::Cancelled, "cancelled"),
				JobFailure::Failed(m) => (crate::cron::RunStatus::Failed, m.as_str()),
			};
			crate::cron::store::mark_finished(
				&state.db,
				crate::ids::CronRunId(target_id),
				status,
				None,
				Some(message),
			)
			.await
		}
		JobKind::VolumeBackup => {
			crate::volume_backups::fail_backup(state, target_id, failure).await
		}
		JobKind::VolumeRestore => {
			crate::volume_backups::fail_restore(state, target_id, failure).await
		}
		JobKind::EnvironmentClone => {
			crate::environments::clone::fail_clone(state, target_id, failure).await
		}
		JobKind::Preview => crate::previews::run::fail(state, target_id, failure).await,
		// A failed start leaves the row (the sidecar may be half there) so the page can show
		// why; a failed removal leaves it so the removal can be tried again.
		JobKind::TailscaleStart | JobKind::TailscaleRemove => {
			let message = match failure {
				JobFailure::Cancelled => "cancelled",
				JobFailure::Failed(m) => m.as_str(),
			};
			sqlx::query(
				"UPDATE tailscale_exposures SET status = 'failed', error = $2, updated_at = NOW()
				WHERE application_id = $1",
			)
			.bind(target_id)
			.bind(message)
			.execute(&state.db)
			.await
		}
		// A move cut off after its switch is put back on the old server.
		JobKind::ApplicationMove => crate::moves::fail_move(state, target_id, failure)
			.await
			.map(|()| sqlx::postgres::PgQueryResult::default()),
		// The containers are still stopped: cut off, not failed, the job runs again.
		JobKind::BundleRestart => crate::bundle::restart::fail(state, target_id, failure)
			.await
			.map(|()| sqlx::postgres::PgQueryResult::default()),
		// The report keeps what it said; the server stays draining.
		JobKind::ServerDrain => crate::moves::fail_drain(state, target_id, failure)
			.await
			.map(|()| sqlx::postgres::PgQueryResult::default()),
	};
	if let Err(e) = result {
		tracing::warn!(
			?kind,
			target_id,
			"failed to record job failure on its target: {e}"
		);
	}
}

#[cfg(test)]
mod tests {
	use sqlx::PgPool;

	use super::*;
	use crate::tests::state;

	/// Inserts a database with a succeeded backup; returns (database id, backup id).
	async fn seed_backup(db: &PgPool) -> (i64, i64) {
		let (team, user, project, server, database, backup): (i64, i64, i64, i64, i64, i64) =
			(1, 2, 3, 4, 5, 6);
		for (sql, binds) in [
			("INSERT INTO teams (id, name, slug, logo) VALUES ($1, 't', 't', '')", vec![team]),
			(
				"INSERT INTO users (id, name, email, password_hash) VALUES ($1, 'U', 'u@test.dev', 'x')",
				vec![user],
			),
			(
				"INSERT INTO projects (id, team_id, name, slug) VALUES ($1, $2, 'p', 'p')",
				vec![project, team],
			),
			(
				"INSERT INTO servers (id, team_id, name, hostname, podman_socket_path, is_local)
				VALUES ($1, $2, 'local', 'localhost', '/run/podman.sock', TRUE)",
				vec![server, team],
			),
			(
				"INSERT INTO databases (id, project_id, server_id, name, engine, version, credentials)
				VALUES ($1, $2, $3, 'db', 'postgres', '16', '\\x00')",
				vec![database, project, server],
			),
			(
				"INSERT INTO backups (id, database_id, status, triggered_by)
				VALUES ($1, $2, 'succeeded', $3)",
				vec![backup, database, user],
			),
		] {
			let mut query = sqlx::query(sql);
			for bind in binds {
				query = query.bind(bind);
			}
			query.execute(db).await.unwrap();
		}
		(database, backup)
	}

	#[sqlx::test(migrator = "crate::db::MIGRATOR")]
	async fn failed_backup_job_marks_backup_failed(db: PgPool) {
		let (_, backup) = seed_backup(&db).await;
		sqlx::query("UPDATE backups SET status = 'running' WHERE id = $1")
			.bind(backup)
			.execute(&db)
			.await
			.unwrap();

		fail_target(
			&state(db.clone()),
			JobKind::Backup,
			backup,
			&JobFailure::Failed("dump exited with 1".into()),
		)
		.await;

		let (status, error, finished): (String, Option<String>, bool) = sqlx::query_as(
			"SELECT status, error, finished_at IS NOT NULL FROM backups WHERE id = $1",
		)
		.bind(backup)
		.fetch_one(&db)
		.await
		.unwrap();
		assert_eq!(status, "failed");
		assert_eq!(error.as_deref(), Some("dump exited with 1"));
		assert!(finished);
	}

	#[sqlx::test(migrator = "crate::db::MIGRATOR")]
	async fn failed_restore_job_keeps_backup_and_flags_database(db: PgPool) {
		let (database, backup) = seed_backup(&db).await;

		fail_target(
			&state(db.clone()),
			JobKind::Restore,
			backup,
			&JobFailure::Failed("psql exited with 2".into()),
		)
		.await;

		let status: String = sqlx::query_scalar("SELECT status FROM backups WHERE id = $1")
			.bind(backup)
			.fetch_one(&db)
			.await
			.unwrap();
		assert_eq!(status, "succeeded");
		let (db_status, message): (String, Option<String>) =
			sqlx::query_as("SELECT status, status_message FROM databases WHERE id = $1")
				.bind(database)
				.fetch_one(&db)
				.await
				.unwrap();
		assert_eq!(db_status, "pending");
		assert_eq!(
			message.as_deref(),
			Some("restore failed: psql exited with 2")
		);
	}
}
