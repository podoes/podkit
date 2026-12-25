//! What a failed or cancelled job of each kind leaves on the row it was acting on.

use sqlx::PgPool;

use super::worker::INTERRUPTED;
use super::{JobFailure, JobKind, fail_target};
use crate::tests::{db_test, state};

/// One row of everything a job can point at, each in the state such a job would find it.
const SEED: &str = r#"
INSERT INTO teams (id, name, slug, logo) VALUES (1, 't', 't', '');
INSERT INTO users (id, name, email, password_hash) VALUES (2, 'U', 'u@test.dev', 'x');
INSERT INTO projects (id, team_id, name, slug) VALUES (3, 1, 'p', 'p');
INSERT INTO environments (id, project_id, name, slug) VALUES (30, 3, 'e', 'e');
INSERT INTO servers (id, team_id, name, hostname, podman_socket_path, is_local)
VALUES (4, 1, 'one', 'localhost', '/run/podman.sock', TRUE);
INSERT INTO applications (id, project_id, server_id, name, slug, container_port, environment_id,
	source_kind, image)
VALUES (5, 3, 4, 'a', 'a', 80, 30, 'image', 'i');
INSERT INTO deployments (id, application_id, status) VALUES (6, 5, 'building');
INSERT INTO databases (id, project_id, server_id, name, engine, version, credentials,
	environment_id, status_message)
VALUES (7, 3, 4, 'db', 'postgres', '16', '\x00', 30, 'before');
INSERT INTO database_poolers (database_id, pool_size, max_client_conn, password)
VALUES (7, 1, 1, '\x00');
INSERT INTO database_upgrades (id, database_id, from_version, to_version, from_generation, phase)
VALUES (8, 7, '16', '17', 0, 'preparing');
INSERT INTO backup_targets (id, team_id, name, endpoint, region, bucket, access_key_id,
	secret_access_key)
VALUES (9, 1, 't', 'http://s3', 'r', 'b', 'k', '\x00');
INSERT INTO backups (id, database_id, status) VALUES (10, 7, 'running');
INSERT INTO restore_drills (id, database_id, status) VALUES (11, 7, 'running');
INSERT INTO pitr_base_backups (id, database_id, status) VALUES (12, 7, 'running');
INSERT INTO control_plane_backups (id, podkit_version, status) VALUES (13, '1', 'running');
INSERT INTO model_files (id, team_id, server_id, repo, revision, selection, total_bytes,
	volume_name, status)
VALUES (14, 1, 4, 'r', 'main', '[]', 1, 'v', 'downloading');
INSERT INTO models (id, project_id, server_id, model_files_id, name, slug, engine, image, port,
	served_name, context_size, environment_id, status)
VALUES (15, 3, 4, 14, 'm', 'm', 'vllm', 'i', 80, 'm', 1, 30, 'running');
INSERT INTO stacks (id, project_id, environment_id, server_id, name, slug, compose_yaml, env)
VALUES (16, 3, 30, 4, 's', 's', '', '\x00');
INSERT INTO stack_services (id, stack_id, name) VALUES (17, 16, 'web');
INSERT INTO image_scans (id, team_id, server_id, image_ref, status)
VALUES (18, 1, 4, 'i', 'scanning');
INSERT INTO cron_tasks (id, project_id, environment_id, server_id, application_id, name, kind,
	command, schedule)
VALUES (19, 3, 30, 4, 5, 'c', 'container', 'true', '* * * * *');
INSERT INTO cron_runs (id, task_id, status, trigger) VALUES (20, 19, 'running', 'manual');
INSERT INTO volumes (id, name, environment_id, label, server_id) VALUES (21, 'v', 30, 'v', 4);
INSERT INTO volume_backup_policies (id, volume_id, volume_name, label) VALUES (22, 21, 'v', 'v');
INSERT INTO volume_backups (id, policy_id, status, consistency) VALUES (23, 22, 'running', 'live');
INSERT INTO volume_restores (id, backup_id, status, mode, dest_volume)
VALUES (24, 23, 'restoring', 'same', 'v');
INSERT INTO environment_clones (id, team_id, project_id, source_name, name, slug, options,
	status, report)
VALUES (25, 1, 3, 's', 'n', 'n',
	'{"blank": false, "copy_database_data": false, "copy_volume_data": false, "deploy": false}',
	'running', '[{"label": "x", "status": "running"}]');
INSERT INTO previews (id, team_id, project_id, application_id, number, state)
VALUES (26, 1, 3, 5, 1, 'building');
INSERT INTO tailscale_exposures (application_id, hostname) VALUES (5, 'h');
INSERT INTO application_moves (id, application_id, from_server_name, to_server_name, method,
	status)
VALUES (27, 5, 'one', 'two', 'redeploy', 'running');
INSERT INTO server_drains (id, team_id, server_id, target_server_name, status)
VALUES (28, 1, 4, 'two', 'running');
INSERT INTO buckets (id, environment_id, server_id, volume_id, name, size_limit_mb,
	access_key_id, secret_key, rpc_secret, web_alias, status)
VALUES (29, 30, 4, 21, 'b', 1, 'k', '\x00', '\x00', 'w', 'running');
"#;

/// The bundle restart a failure is about.
const RESTART: i64 = 31;

/// Where a job of `kind` writes its end: its target, the status and message of that row, and
/// what they are after a failure with `boom` and after a cancel.
struct Case {
	target: i64,
	read: &'static str,
	failed: (&'static str, Option<&'static str>),
	cancelled: (&'static str, Option<&'static str>),
}

#[allow(clippy::too_many_lines, reason = "one arm per job kind")]
fn case(kind: JobKind) -> Case {
	let case = |target, read, failed: (_, _), cancelled: (_, _)| Case {
		target,
		read,
		failed,
		cancelled,
	};
	let plain = |target, read| {
		case(
			target,
			read,
			("failed", Some("boom")),
			("failed", Some("cancelled")),
		)
	};
	let database = "SELECT status, status_message FROM databases WHERE id = 7";
	let model = "SELECT status, error FROM models WHERE id = 15";
	let stack = "SELECT status, status_message FROM stacks WHERE id = 16";
	let bucket = "SELECT status, status_message FROM buckets WHERE id = 29";
	let exposure = "SELECT status, error FROM tailscale_exposures WHERE application_id = 5";
	let scan = "SELECT status, error FROM image_scans WHERE id = 18";
	match kind {
		JobKind::Deploy => case(
			6,
			"SELECT status, error_message FROM deployments WHERE id = 6",
			("failed", Some("boom")),
			("cancelled", Some("cancelled")),
		),
		JobKind::ServerBootstrap => case(
			4,
			"SELECT status, status_message FROM servers WHERE id = 4",
			("unreachable", Some("boom")),
			("unreachable", Some("agent bootstrap cancelled")),
		),
		JobKind::DatabaseProvision
		| JobKind::DatabaseStart
		| JobKind::DatabaseStop
		| JobKind::PitrRestore => plain(7, database),
		JobKind::DatabaseRemove | JobKind::DatabasePurge => case(
			7,
			database,
			("failed", Some("before")),
			("failed", Some("before")),
		),
		JobKind::DatabasePooler => case(
			7,
			"SELECT '', status_message FROM database_poolers WHERE database_id = 7",
			("", Some("boom")),
			("", Some("cancelled")),
		),
		JobKind::DatabaseUpgrade => {
			plain(7, "SELECT phase, error FROM database_upgrades WHERE id = 8")
		}
		JobKind::BucketDeploy
		| JobKind::BucketStop
		| JobKind::BucketRemove
		| JobKind::BucketPurge => plain(29, bucket),
		JobKind::BucketConfigure => case(
			29,
			bucket,
			(
				"running",
				Some(
					"The engine was not updated, so earlier keys and settings may still work: boom",
				),
			),
			(
				"running",
				Some(
					"The engine was not updated, so earlier keys and settings may still work: cancelled",
				),
			),
		),
		JobKind::Backup => plain(10, "SELECT status, error FROM backups WHERE id = 10"),
		JobKind::Restore => case(
			10,
			database,
			("pending", Some("restore failed: boom")),
			("pending", Some("restore cancelled")),
		),
		JobKind::RestoreDrill => {
			plain(11, "SELECT status, error FROM restore_drills WHERE id = 11")
		}
		JobKind::PitrBase => plain(
			12,
			"SELECT status, error FROM pitr_base_backups WHERE id = 12",
		),
		JobKind::ControlPlaneBackup => plain(
			13,
			"SELECT status, error FROM control_plane_backups WHERE id = 13",
		),
		JobKind::ModelDownload => plain(14, "SELECT status, error FROM model_files WHERE id = 14"),
		JobKind::ModelStart | JobKind::ModelStop | JobKind::ModelRemove => plain(15, model),
		JobKind::StackDeploy | JobKind::StackStop | JobKind::StackRemove | JobKind::StackPurge => {
			plain(16, stack)
		}
		JobKind::StackRestartService => plain(
			17,
			"SELECT status, status_message FROM stack_services WHERE id = 17",
		),
		JobKind::ImageScan => plain(18, scan),
		JobKind::ImageRescan => case(4, scan, ("scanning", None), ("scanning", None)),
		JobKind::CronRun => case(
			20,
			"SELECT status, error FROM cron_runs WHERE id = 20",
			("failed", Some("boom")),
			("cancelled", Some("cancelled")),
		),
		JobKind::VolumeBackup => {
			plain(23, "SELECT status, error FROM volume_backups WHERE id = 23")
		}
		JobKind::VolumeRestore => case(
			24,
			"SELECT status, error FROM volume_restores WHERE id = 24",
			("failed", Some("boom")),
			("cancelled", Some("cancelled")),
		),
		JobKind::EnvironmentClone => plain(
			25,
			"SELECT status, report->0->>'detail' FROM environment_clones WHERE id = 25",
		),
		JobKind::Preview => plain(26, "SELECT state, detail FROM previews WHERE id = 26"),
		JobKind::TailscaleStart | JobKind::TailscaleRemove => plain(5, exposure),
		JobKind::ApplicationMove => case(
			27,
			"SELECT status, error FROM application_moves WHERE id = 27",
			("failed", Some("boom")),
			("cancelled", Some("cancelled")),
		),
		JobKind::ServerDrain => case(
			28,
			"SELECT status, NULL::text FROM server_drains WHERE id = 28",
			("failed", None),
			("cancelled", None),
		),
		// Only a restart that was cut off is touched, see below.
		JobKind::BundleRestart => case(
			RESTART,
			"SELECT status, error FROM jobs WHERE target_id = 31",
			("failed", Some("boom")),
			("failed", Some("boom")),
		),
	}
}

async fn seed(db: &PgPool, error: &str) {
	sqlx::raw_sql("TRUNCATE teams, users, control_plane_backups, jobs CASCADE")
		.execute(db)
		.await
		.unwrap();
	sqlx::raw_sql(SEED).execute(db).await.unwrap();
	sqlx::query(
		"INSERT INTO jobs (id, kind, server_id, target_id, lock_key, status, error)
		VALUES (32, $1, 4, $2, 'x', 'failed', $3)",
	)
	.bind(JobKind::BundleRestart)
	.bind(RESTART)
	.bind(error)
	.execute(db)
	.await
	.unwrap();
}

async fn after(db: &PgPool, read: &'static str) -> (String, Option<String>) {
	sqlx::query_as(read).fetch_one(db).await.unwrap()
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn every_kind_records_a_failure_and_a_cancel_on_its_target(db: PgPool) {
	let state = state(db.clone());
	for &kind in JobKind::ALL {
		let case = case(kind);
		for (failure, (status, message)) in [
			(JobFailure::Failed("boom".to_owned()), case.failed),
			(JobFailure::Cancelled, case.cancelled),
		] {
			seed(&db, "boom").await;
			fail_target(&state, kind, case.target, &failure).await;
			let (got_status, got_message) = after(&db, case.read).await;
			assert_eq!(
				(got_status.as_str(), got_message.as_deref()),
				(status, message),
				"{kind:?} after {failure:?}"
			);
		}
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_bundle_restart_that_was_cut_off_is_queued_again(db: PgPool) {
	let state = state(db.clone());
	seed(&db, INTERRUPTED).await;
	fail_target(
		&state,
		JobKind::BundleRestart,
		RESTART,
		&JobFailure::Failed(INTERRUPTED.to_owned()),
	)
	.await;
	let job = after(&db, "SELECT status, error FROM jobs WHERE target_id = 31").await;
	assert_eq!(job, ("queued".to_owned(), None));
}
