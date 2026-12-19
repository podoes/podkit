//! The real thing: the real agent, Podman, a Garage container and the job dispatcher.
//!
//! A Postgres with point-in-time recovery on gets a base backup, a table with rows A, a note
//! of the time, 70 seconds (longer than `archive_timeout`, so the WAL of the rows is archived
//! on its own), rows B and a forced segment switch. The WAL is shipped, and a restore to the
//! noted time must make a new database with rows A and without rows B. It also restores at
//! the end of the archive and a second before it (after the last commit, where the archive
//! ends before the target), which must both have rows A and B.
//!
//! Needs a Podman API socket of its own, named by `PODKIT_LIVE_PODMAN_SOCKET`, so it never
//! touches the Podman of the person running it (start one with `podman --root R --runroot X
//! system service --time=0 unix:///path/podman.sock`), the network (it pulls garage and
//! postgres) and a Postgres for `#[sqlx::test]` (`DATABASE_URL`):
//!
//! ```text
//! PODKIT_LIVE_PODMAN_SOCKET=/path/podman.sock \
//!   cargo test -p podkit-core --lib -- --ignored pitr_live
//! ```
//!
//! `PODKIT_LIVE_PG_VERSION=18` runs it on Postgres 18 (17 by default).
//!
//! Garage as in `environments::clone::tests::live` (single-node start with a default key and
//! bucket from the environment, path-style requests). `MinIO`'s community images are no longer
//! published on quay.io, so it cannot be pinned.

use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use agent::Ctx;
use agent::podman::Podman;
use agent::supervisor::Supervisor;
use serde_json::json;
use sqlx::PgPool;
use time::OffsetDateTime;

use super::service::{self, RestoreInput};
use super::{list_bases, usable_bases};
use crate::databases::service::{CreateInput, SettingsInput};
use crate::databases::{self, DatabaseStatus, EngineKind};
use crate::ids::{BackupTargetId, DatabaseId, ProjectId, ServerId, TeamId, UserId};
use crate::tests::{call, server_id, state, user_id, user_with_team};

const GARAGE: &str = "docker.io/dxflrs/garage:v2.5.0";
const ACCESS_KEY: &str = "GK0123456789abcdef01234567";
const SECRET_KEY: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
const BUCKET: &str = "podkit-pitr";
const S3_PORT: u16 = 20_731;

fn socket() -> String {
	std::env::var("PODKIT_LIVE_PODMAN_SOCKET")
		.expect("PODKIT_LIVE_PODMAN_SOCKET names a private Podman API socket")
}

/// `podman` against the private socket.
fn podman(args: &[&str]) -> Result<String, String> {
	let path = format!(
		"{}:/run/current-system/sw/bin",
		std::env::var("PATH").unwrap_or_default()
	);
	let out = Command::new("podman")
		.arg("--url")
		.arg(format!("unix://{}", socket()))
		.args(args)
		.env("PATH", path)
		.output()
		.map_err(|e| format!("podman {args:?}: {e}"))?;
	if out.status.success() {
		Ok(String::from_utf8_lossy(&out.stdout).into_owned())
	} else {
		Err(format!(
			"podman {args:?}: {}",
			String::from_utf8_lossy(&out.stderr)
		))
	}
}

/// Removes by name what the test made, whatever happened.
struct Cleanup {
	containers: Vec<String>,
	volumes: Vec<String>,
	networks: Vec<String>,
}

impl Drop for Cleanup {
	fn drop(&mut self) {
		for name in &self.containers {
			let _ = podman(&["rm", "-f", "-t", "0", name]);
		}
		for name in &self.volumes {
			let _ = podman(&["volume", "rm", "-f", name]);
		}
		for name in &self.networks {
			let _ = podman(&["network", "rm", "-f", name]);
		}
	}
}

/// What `sql` returns from the database's own `psql`. The container is "running" while the
/// image's first-start init still restarts the server once, so the first calls can find no
/// socket.
fn psql(container: &str, sql: &str) -> String {
	let mut last = String::new();
	for _ in 0..30 {
		match podman(&[
			"exec", container, "psql", "-U", "podkit", "-d", "podkit", "-tA", "-c", sql,
		]) {
			Ok(out) => return out.trim().to_owned(),
			Err(e) => last = e,
		}
		std::thread::sleep(Duration::from_secs(2));
	}
	panic!("psql never answered: {last}");
}

async fn wait_running(db: &PgPool, id: DatabaseId) -> String {
	for _ in 0..180 {
		let row = databases::find_by_id(db, id).await.unwrap().unwrap();
		match row.status {
			DatabaseStatus::Running if row.container_id.is_some() => {
				return row.container_id.unwrap();
			}
			DatabaseStatus::Failed => panic!("database failed: {:?}", row.status_message),
			_ => tokio::time::sleep(Duration::from_secs(2)).await,
		}
	}
	panic!("database did not start");
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
#[ignore = "needs PODKIT_LIVE_PODMAN_SOCKET, the network and a free local port"]
async fn pitr_live_restores_to_a_time_between_two_batches_of_rows(db: PgPool) {
	#[allow(deprecated)]
	let _ = rustls::crypto::ring::default_provider().install_default();
	let version = std::env::var("PODKIT_LIVE_PG_VERSION").unwrap_or_else(|_| "17".to_owned());
	let garage = "pk-pitr-garage";
	let dir = tempfile::tempdir().unwrap();
	let config = dir.path().join("garage.toml");
	std::fs::write(
		&config,
		format!(
			"metadata_dir = \"/tmp/meta\"\ndata_dir = \"/tmp/data\"\ndb_engine = \"sqlite\"\n\
			replication_factor = 1\nrpc_bind_addr = \"[::]:3901\"\nrpc_secret = \"{SECRET_KEY}\"\n\n\
			[s3_api]\ns3_region = \"garage\"\napi_bind_addr = \"[::]:3900\"\n"
		),
	)
	.unwrap();
	let mut cleanup = Cleanup {
		containers: vec![garage.to_owned()],
		volumes: Vec::new(),
		networks: Vec::new(),
	};
	let _ = podman(&["rm", "-f", "-t", "0", garage]);
	podman(&[
		"run",
		"-d",
		"--name",
		garage,
		"-p",
		&format!("127.0.0.1:{S3_PORT}:3900"),
		"-v",
		&format!("{}:/etc/garage.toml:ro,z", config.display()),
		"-e",
		&format!("GARAGE_DEFAULT_ACCESS_KEY={ACCESS_KEY}"),
		"-e",
		&format!("GARAGE_DEFAULT_SECRET_KEY={SECRET_KEY}"),
		"-e",
		&format!("GARAGE_DEFAULT_BUCKET={BUCKET}"),
		GARAGE,
		"/garage",
		"server",
		"--single-node",
		"--default-bucket",
	])
	.unwrap();
	let http = reqwest::Client::new();
	let mut ready = false;
	for _ in 0..60 {
		if http
			.get(format!("http://127.0.0.1:{S3_PORT}/"))
			.send()
			.await
			.is_ok()
		{
			ready = true;
			break;
		}
		tokio::time::sleep(Duration::from_secs(1)).await;
	}
	assert!(
		ready,
		"garage did not come up: {:?}",
		podman(&["logs", garage])
	);
	tokio::time::sleep(Duration::from_secs(3)).await;

	let state = state(db.clone());
	let app = crate::routes::routes(state.clone()).await.unwrap();
	let (_, team) = user_with_team(&app, "alice").await;
	let (status, body) = call(
		&app,
		"POST",
		"/api/v1/auth/login",
		None,
		Some(json!({ "email": "alice@example.com", "password": "correct horse battery" })),
	)
	.await;
	assert!(status.is_success(), "{body}");
	let token = body["token"].as_str().unwrap().to_owned();
	let (status, body) = call(
		&app,
		"POST",
		&format!("/api/v1/teams/{team}/projects"),
		Some(&token),
		Some(json!({ "name": "web", "slug": "web" })),
	)
	.await;
	assert!(status.is_success(), "{status} {body}");
	let project = ProjectId(body["id"].as_i64().unwrap());
	let (team, user, server) = (
		TeamId(team),
		UserId(user_id(&db, "alice").await),
		ServerId(server_id(&db, team).await),
	);

	let target = BackupTargetId(9901);
	sqlx::query(
		"INSERT INTO backup_targets
			(id, team_id, name, endpoint, region, bucket, access_key_id, secret_access_key, path_style)
		VALUES ($1, $2, 'garage', $3, 'garage', $4, $5, $6, TRUE)",
	)
	.bind(target)
	.bind(team)
	.bind(format!("http://127.0.0.1:{S3_PORT}"))
	.bind(BUCKET)
	.bind(ACCESS_KEY)
	.bind(state.secrets.encrypt(SECRET_KEY).unwrap())
	.execute(&db)
	.await
	.unwrap();

	// The real agent on the socket the control plane's local server uses, and the real
	// dispatcher, so every job runs.
	let socket = socket();
	let podman_client = Podman::connect(&socket).expect("connect to podman.sock");
	let data_dir = dir.path().join("agent");
	std::fs::create_dir_all(&data_dir).unwrap();
	let ctx = Arc::new(Ctx {
		docker: podman_client.docker().clone(),
		supervisor: Supervisor::start(podman_client.clone(), &data_dir).await,
		data_dir,
		podman_socket: socket,
		http: reqwest::Client::new(),
	});
	let listener = tokio::net::UnixListener::bind(&state.config.local_agent_socket).unwrap();
	tokio::spawn({
		let router = agent::routes::router(ctx);
		async move { axum::serve(listener, router).await.unwrap() }
	});

	// The source, with point-in-time recovery on from its first start.
	let source = databases::service::create(
		&state,
		user,
		team,
		project,
		CreateInput {
			name: "orders".to_owned(),
			engine: EngineKind::Postgres,
			version: Some(version.clone()),
			server: server.into(),
			public_port: None,
			memory_limit_mb: None,
			cpu_limit: None,
			environment_id: None,
		},
	)
	.await
	.unwrap();
	sqlx::query("DELETE FROM jobs").execute(&db).await.unwrap();
	databases::service::update_settings(
		&state,
		user,
		team,
		project,
		source.id,
		SettingsInput {
			public_port: None,
			memory_limit_mb: None,
			cpu_limit: None,
			backup_target_id: Some(target),
			backup_schedule: None,
			backup_keep: Some(2),
			pitr_enabled: Some(true),
			pitr_base_schedule: None,
		},
	)
	.await
	.unwrap();
	cleanup
		.volumes
		.push(format!("podkit-db-{}-data", source.id));
	cleanup.volumes.push(format!("podkit-db-{}-wal", source.id));
	// The networks the container joins, made without DNS: a private rootless Podman often cannot
	// start aardvark-dns (it needs the user's systemd bus), and nothing here resolves a name.
	let attach = crate::networks::attach::for_resource(
		&db,
		crate::networks::attach::Home {
			kind: crate::networks::ResourceKind::Database,
			id: source.id.0,
			environment: source.environment_id,
			server: source.server_id,
		},
		&[],
	)
	.await
	.unwrap();
	for name in std::iter::once("podkit").chain(attach.iter().map(|a| a.name.as_str())) {
		if podman(&["network", "exists", name]).is_err() {
			podman(&["network", "create", "--disable-dns", name]).unwrap();
		}
		cleanup.networks.push(name.to_owned());
	}
	tokio::spawn(crate::jobs::worker::run_dispatcher(
		state.clone(),
		state.shutdown.clone(),
	));
	let container = wait_running(&db, source.id).await;
	cleanup.containers.push(container.clone());
	psql(
		&container,
		"CREATE TABLE orders (n int, batch text); SELECT pg_switch_wal()",
	);

	// A base backup, taken by the same tick that ships.
	super::ship::sweep(&state).await;
	let mut base_done = false;
	for _ in 0..120 {
		if !usable_bases(&db, source.id).await.unwrap().is_empty() {
			base_done = true;
			break;
		}
		let rows = list_bases(&db, source.id, 1).await.unwrap();
		assert!(
			rows.first().is_none_or(|b| b.error.is_none()),
			"base backup failed: {:?}",
			rows.first()
		);
		tokio::time::sleep(Duration::from_secs(2)).await;
	}
	assert!(base_done, "no base backup after four minutes");

	psql(
		&container,
		"INSERT INTO orders SELECT g, 'a' FROM generate_series(1, 500) g",
	);
	let noted = OffsetDateTime::now_utc();
	tokio::time::sleep(Duration::from_secs(70)).await;
	psql(
		&container,
		"INSERT INTO orders SELECT g, 'b' FROM generate_series(1, 300) g",
	);
	// Idle for a while before the segment is closed, so that the end of the archive is later
	// than the last commit in it.
	tokio::time::sleep(Duration::from_secs(3)).await;
	psql(&container, "SELECT pg_switch_wal()");

	// The spool drains into the target, and the archive reaches past the noted time.
	let mut reaches = false;
	for _ in 0..60 {
		super::ship::sweep(&state).await;
		let row = databases::find_by_id(&db, source.id)
			.await
			.unwrap()
			.unwrap();
		if row.pitr_archived_until.is_some_and(|until| until > noted) {
			reaches = true;
			break;
		}
		tokio::time::sleep(Duration::from_secs(5)).await;
	}
	assert!(reaches, "the archive never passed the noted time");

	// To the time between the two batches.
	let copy = restore_at(
		&state,
		&db,
		&mut cleanup,
		(user, team, project, source.id),
		noted,
		"orders-before-b",
	)
	.await;
	assert_eq!(count(&copy, "a"), "500", "rows A are in the copy");
	assert_eq!(count(&copy, "b"), "0", "rows B are not");
	assert_eq!(
		psql(&container, "SELECT count(*) FROM orders"),
		"800",
		"the source is untouched"
	);

	let until = databases::find_by_id(&db, source.id)
		.await
		.unwrap()
		.unwrap()
		.pitr_archived_until
		.unwrap();
	// Exactly the end of the archive: no target time, the server replays all of it.
	let at_end = restore_at(
		&state,
		&db,
		&mut cleanup,
		(user, team, project, source.id),
		until,
		"orders-at-end",
	)
	.await;
	assert_eq!(count(&at_end, "a"), "500");
	assert_eq!(
		count(&at_end, "b"),
		"300",
		"the end of the archive has rows B"
	);
	// A second before it: after the last commit, so the archive ends before the target is
	// reached. The restore still ends with everything that was committed by then.
	let near_end = restore_at(
		&state,
		&db,
		&mut cleanup,
		(user, team, project, source.id),
		until - time::Duration::seconds(1),
		"orders-near-end",
	)
	.await;
	assert_eq!(count(&near_end, "a"), "500");
	assert_eq!(count(&near_end, "b"), "300");
}

fn count(container: &str, batch: &str) -> String {
	psql(
		container,
		&format!("SELECT count(*) FROM orders WHERE batch = '{batch}'"),
	)
}

/// Restores `source` to `at` as a new database, waits for it to run, and checks that it has
/// promoted and that its WAL volume is gone. Returns its container.
async fn restore_at(
	state: &crate::state::AppState,
	db: &PgPool,
	cleanup: &mut Cleanup,
	(user, team, project, source): (UserId, TeamId, ProjectId, DatabaseId),
	at: OffsetDateTime,
	name: &str,
) -> String {
	let copy = service::restore(
		state,
		user,
		team,
		project,
		source,
		RestoreInput {
			target_time: at,
			name: name.to_owned(),
		},
	)
	.await
	.unwrap();
	cleanup.volumes.push(format!("podkit-db-{}-data", copy.id));
	cleanup
		.volumes
		.push(format!("podkit-db-{}-walrestore", copy.id));
	wait_running(db, copy.id).await;
	// The database is `running` while the server still replays the WAL; the job then marks the
	// restore done, recreates the container without the WAL volume and removes the volume.
	let mut recovering = true;
	for _ in 0..120 {
		recovering = sqlx::query_scalar(
			"SELECT state = 'recovering' FROM pitr_restores WHERE database_id = $1",
		)
		.bind(copy.id)
		.fetch_one(db)
		.await
		.unwrap();
		if !recovering {
			break;
		}
		tokio::time::sleep(Duration::from_secs(2)).await;
	}
	assert!(!recovering, "{name} is still recovering");
	let wal_volume = format!("podkit-db-{}-walrestore", copy.id);
	for _ in 0..60 {
		if podman(&["volume", "inspect", &wal_volume]).is_err() {
			break;
		}
		tokio::time::sleep(Duration::from_secs(2)).await;
	}
	assert!(
		podman(&["volume", "inspect", &wal_volume]).is_err(),
		"the WAL volume of {name} is gone"
	);
	// The container of the finished restore: the job recreated it without the WAL volume.
	let container = wait_running(db, copy.id).await;
	cleanup.containers.push(container.clone());
	assert_eq!(
		psql(&container, "SELECT pg_is_in_recovery()"),
		"f",
		"{name} has promoted"
	);
	container
}
