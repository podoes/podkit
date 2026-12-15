//! Settings, the scheduler and how a failed job lands on the backup row.
//!
//! `cargo test -p podkit-core -- control_plane_backup::tests`

use sqlx::PgPool;

use super::{SaveInput, save, settings, sweep};
use crate::error::ServerError;
use crate::ids::{BackupTargetId, ServerId, UserId};
use crate::jobs::{JobFailure, JobKind, fail_target};
use crate::tests::{count, server_id, state, user_id, user_with_team};

struct Rig {
	s: crate::state::AppState,
	admin: UserId,
	other: UserId,
	server: ServerId,
	target: BackupTargetId,
	foreign_target: BackupTargetId,
}

async fn rig(db: PgPool) -> Rig {
	let s = state(db.clone());
	let app = crate::routes::routes(s.clone()).await.unwrap();
	let (_, team) = user_with_team(&app, "admin").await;
	let (_, other_team) = user_with_team(&app, "other").await;
	for (id, team) in [(10, team), (11, other_team)] {
		sqlx::query(
			"INSERT INTO backup_targets
				(id, team_id, name, endpoint, region, bucket, access_key_id, secret_access_key)
			VALUES ($1, $2, 's3', 'https://s3.example.com', 'us-east-1', 'b', 'k', '\\x00')",
		)
		.bind(id)
		.bind(team)
		.execute(&db)
		.await
		.unwrap();
	}
	Rig {
		admin: UserId(user_id(&db, "admin").await),
		other: UserId(user_id(&db, "other").await),
		server: ServerId(server_id(&db, team).await),
		target: BackupTargetId(10),
		foreign_target: BackupTargetId(11),
		s,
	}
}

impl Rig {
	fn input(&self, target: BackupTargetId) -> SaveInput {
		SaveInput {
			server_id: self.server,
			container: "podkit-database-1".to_owned(),
			pg_user: "postgres".to_owned(),
			pg_database: "podkit".to_owned(),
			target_id: target,
			schedule: "0 3 * * *".to_owned(),
			keep: 7,
		}
	}

	async fn make_due(&self) {
		sqlx::query(
			"UPDATE control_plane_backup_settings SET next_run_at = NOW() - INTERVAL '1 minute'",
		)
		.execute(&self.s.db)
		.await
		.unwrap();
	}
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn only_the_instance_admin_with_rights_on_the_pieces_can_save(db: PgPool) {
	let r = rig(db.clone()).await;

	assert!(matches!(
		save(&r.s, r.other, r.input(r.target)).await,
		Err(ServerError::Forbidden)
	));
	assert!(
		save(&r.s, r.admin, r.input(r.foreign_target))
			.await
			.is_err(),
		"another team's bucket is not the admin's to use"
	);
	assert!(settings(&db).await.unwrap().is_none(), "nothing was stored");

	let saved = save(&r.s, r.admin, r.input(r.target)).await.unwrap();
	assert_eq!(saved.target_id, Some(r.target));
	assert!(
		saved
			.next_run_at
			.is_some_and(|t| t > time::OffsetDateTime::now_utc())
	);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn names_that_are_not_plain_identifiers_are_refused(db: PgPool) {
	let r = rig(db.clone()).await;
	for (container, user, database) in [
		("db; reboot", "postgres", "podkit"),
		("-rm", "postgres", "podkit"),
		("db", "postgres -c x", "podkit"),
		("db", "postgres", "podkit'; DROP"),
		("db", "1role", "podkit"),
		("db", "", "podkit"),
	] {
		let mut input = r.input(r.target);
		input.container = container.to_owned();
		input.pg_user = user.to_owned();
		input.pg_database = database.to_owned();
		assert!(
			matches!(
				save(&r.s, r.admin, input).await,
				Err(ServerError::Validation(_))
			),
			"{container:?} {user:?} {database:?}"
		);
	}
	assert!(settings(&db).await.unwrap().is_none());
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_server_that_is_not_this_instance_is_refused(db: PgPool) {
	let r = rig(db.clone()).await;
	let team: i64 = sqlx::query_scalar("SELECT team_id FROM servers WHERE id = $1")
		.bind(r.server)
		.fetch_one(&db)
		.await
		.unwrap();
	sqlx::query(
		"INSERT INTO ssh_keys (id, team_id, name, algorithm, private_key)
		VALUES (900, $1, 'k', 'ed25519', '\\x00')",
	)
	.bind(team)
	.execute(&db)
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO servers (id, team_id, name, hostname, ssh_user, ssh_key_id, podman_socket_path, is_local)
		VALUES (901, $1, 'remote', 'remote.example.com', 'root', 900, '/run/podman.sock', FALSE)",
	)
	.bind(team)
	.execute(&db)
	.await
	.unwrap();

	let mut input = r.input(r.target);
	input.server_id = ServerId(901);
	assert!(matches!(
		save(&r.s, r.admin, input).await,
		Err(ServerError::Validation(m)) if m.contains("own server")
	));
	assert!(settings(&db).await.unwrap().is_none());
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_bad_schedule_or_keep_is_refused(db: PgPool) {
	let r = rig(db.clone()).await;
	let mut input = r.input(r.target);
	input.schedule = "every night".to_owned();
	assert!(matches!(
		save(&r.s, r.admin, input).await,
		Err(ServerError::Validation(m)) if m.contains("schedule")
	));
	let mut input = r.input(r.target);
	input.keep = 0;
	assert!(matches!(
		save(&r.s, r.admin, input).await,
		Err(ServerError::Validation(_))
	));
	assert!(settings(&db).await.unwrap().is_none());
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn the_scheduler_queues_one_backup_per_due_run_and_moves_on(db: PgPool) {
	let r = rig(db.clone()).await;
	save(&r.s, r.admin, r.input(r.target)).await.unwrap();

	sweep(&r.s).await;
	assert_eq!(count(&db, "control_plane_backups").await, 0, "not due yet");

	r.make_due().await;
	sweep(&r.s).await;
	assert_eq!(count(&db, "control_plane_backups").await, 1);
	let kind: String = sqlx::query_scalar("SELECT kind FROM jobs")
		.fetch_one(&db)
		.await
		.unwrap();
	assert_eq!(kind, "control_plane_backup");
	let next = settings(&db).await.unwrap().unwrap().next_run_at.unwrap();
	assert!(next > time::OffsetDateTime::now_utc());

	sweep(&r.s).await;
	assert_eq!(
		count(&db, "control_plane_backups").await,
		1,
		"one run, one backup"
	);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_deleted_target_stops_the_schedule_without_deleting_the_settings(db: PgPool) {
	let r = rig(db.clone()).await;
	save(&r.s, r.admin, r.input(r.target)).await.unwrap();

	sqlx::query("DELETE FROM backup_targets WHERE id = $1")
		.bind(r.target)
		.execute(&db)
		.await
		.unwrap();
	let kept = settings(&db).await.unwrap().expect("the settings stay");
	assert_eq!(kept.target_id, None);

	r.make_due().await;
	sweep(&r.s).await;
	assert_eq!(count(&db, "control_plane_backups").await, 0);
	assert!(matches!(
		super::queue(&r.s, None).await,
		Err(ServerError::Validation(m)) if m.contains("deleted")
	));
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_failed_job_marks_the_backup_failed_and_a_finished_one_stays(db: PgPool) {
	let r = rig(db.clone()).await;
	save(&r.s, r.admin, r.input(r.target)).await.unwrap();
	let backup = super::queue(&r.s, Some(r.admin)).await.unwrap();

	fail_target(
		&r.s,
		JobKind::ControlPlaneBackup,
		backup.id.0,
		&JobFailure::Failed("the server agent did not encrypt the dump".into()),
	)
	.await;
	let row = super::find(&db, backup.id).await.unwrap().unwrap();
	assert_eq!(row.status, crate::backups::BackupStatus::Failed);
	assert_eq!(
		row.error.as_deref(),
		Some("the server agent did not encrypt the dump")
	);

	fail_target(
		&r.s,
		JobKind::ControlPlaneBackup,
		backup.id.0,
		&JobFailure::Cancelled,
	)
	.await;
	let row = super::find(&db, backup.id).await.unwrap().unwrap();
	assert_eq!(
		row.error.as_deref(),
		Some("the server agent did not encrypt the dump"),
		"a later report does not rewrite a finished backup"
	);
}
