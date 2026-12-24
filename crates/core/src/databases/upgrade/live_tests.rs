//! The real thing: the real agent as its own process (so it can be killed), Podman, Postgres
//! 17 and 18, `PgBouncer`, and for the point-in-time case a Garage container.
//!
//! It needs the `podkit-agent` binary built next to the test binary, a Podman API socket named
//! by `PODKIT_LIVE_PODMAN_SOCKET`, and the loopback ports 26551, 26552 and 20741:
//!
//! ```text
//! PODKIT_LIVE_PODMAN_SOCKET=/path/podman.sock \
//!   cargo test -p podkit-core --lib -- --ignored upgrade_live --test-threads=1
//! ```

use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection, PgPool, Row};
use tokio_util::sync::CancellationToken;

use crate::jobs::{self, JobKind};
use crate::state::AppState;
use crate::tests::{call, server_id, state, user_with_team};

const PORT: u16 = 26551;
const POOLED_PORT: u16 = 26552;
const S3_PORT: u16 = 20_741;

struct Live {
	db: PgPool,
	state: AppState,
	app: Router,
	token: String,
	team: i64,
	base: String,
	server: i64,
	socket: String,
	agent_dir: std::path::PathBuf,
	agent: tokio::sync::Mutex<Option<tokio::process::Child>>,
}

async fn podman_at(socket: &str, args: &[&str]) -> Result<String, String> {
	let out = tokio::process::Command::new("podman")
		.arg("--url")
		.arg(format!("unix://{socket}"))
		.args(args)
		.output()
		.await
		.map_err(|e| e.to_string())?;
	if out.status.success() {
		Ok(String::from_utf8_lossy(&out.stdout).into_owned())
	} else {
		Err(String::from_utf8_lossy(&out.stderr).into_owned())
	}
}

impl Live {
	async fn new(db: PgPool, socket: String) -> Self {
		let state = state(db.clone());
		let app = crate::routes::routes(state.clone()).await.unwrap();
		let (token, team) = user_with_team(&app, "alice").await;
		let (s, project) = call(
			&app,
			"POST",
			&format!("/api/v1/teams/{team}/projects"),
			Some(&token),
			Some(json!({ "name": "shop", "slug": "shop" })),
		)
		.await;
		assert!(s.is_success(), "{project}");
		let live = Self {
			server: server_id(&db, team).await,
			team,
			base: format!("/api/v1/teams/{team}/projects/{}", project["id"]),
			db,
			state,
			app,
			token,
			socket,
			agent_dir: tempfile::tempdir().unwrap().keep(),
			agent: tokio::sync::Mutex::new(None),
		};
		live.start_agent().await;
		live
	}

	async fn start_agent(&self) {
		let path = &self.state.config.local_agent_socket;
		let _ = std::fs::remove_file(path);
		let child = tokio::process::Command::new(crate::tests::agent_binary())
			.arg("--data-dir")
			.arg(&self.agent_dir)
			.arg("--podman-socket")
			.arg(&self.socket)
			.arg("--socket")
			.arg(path)
			.stdout(Stdio::null())
			.stderr(Stdio::null())
			.kill_on_drop(true)
			.spawn()
			.expect("start podkit-agent");
		*self.agent.lock().await = Some(child);
		for _ in 0..600 {
			if path.exists() {
				return;
			}
			tokio::time::sleep(Duration::from_millis(100)).await;
		}
		panic!("the agent did not listen");
	}

	/// SIGKILL: no cleanup of any kind runs.
	async fn kill_agent(&self) {
		let mut child = self.agent.lock().await.take().expect("a running agent");
		child.kill().await.unwrap();
	}

	async fn podman(&self, args: &[&str]) -> Result<String, String> {
		podman_at(&self.socket, args).await
	}

	async fn containers(&self, prefix: &str) -> Vec<String> {
		self.podman(&["ps", "-a", "--format", "{{.Names}}"])
			.await
			.unwrap()
			.lines()
			.filter(|l| l.starts_with(prefix))
			.map(str::to_owned)
			.collect()
	}

	async fn volume_exists(&self, name: &str) -> bool {
		self.podman(&["volume", "exists", name]).await.is_ok()
	}

	async fn send(&self, method: &str, rest: &str, body: Option<Value>) -> (StatusCode, Value) {
		let uri = format!("{}{rest}", self.base);
		call(&self.app, method, &uri, Some(&self.token), body).await
	}

	/// Runs the newest job of `kind` as the worker does, failure handling included.
	async fn run(&self, kind: JobKind, id: i64) -> Result<(), String> {
		let job = jobs::latest_for(&self.db, kind, id)
			.await
			.unwrap()
			.expect("a queued job");
		let mut log = self.state.logs.open(job.id).await.unwrap();
		let result =
			crate::databases::run::run(&self.state, &job, &CancellationToken::new(), &mut log)
				.await;
		log.finish().await;
		sqlx::query("UPDATE jobs SET status = 'succeeded' WHERE id = $1")
			.bind(job.id)
			.execute(&self.db)
			.await
			.unwrap();
		if let Err(failure) = &result {
			jobs::fail_target(&self.state, kind, id, failure).await;
		}
		result.map_err(|e| format!("{e:?}"))
	}

	/// What the status sync does a minute after a step failed.
	async fn retry(&self, id: i64) -> Result<(), String> {
		sqlx::query("UPDATE database_upgrades SET updated_at = NOW() - INTERVAL '2 minutes'")
			.execute(&self.db)
			.await
			.unwrap();
		super::reconcile(&self.state, crate::ids::ServerId(self.server))
			.await
			.unwrap();
		self.run(JobKind::DatabaseUpgrade, id).await
	}

	async fn upgrade(&self, id: i64) {
		let (s, body) = self
			.send(
				"POST",
				&format!("/databases/{id}/upgrade"),
				Some(json!({ "version": "18", "acknowledge_warnings": true })),
			)
			.await;
		assert_eq!(s, StatusCode::ACCEPTED, "{body}");
	}

	async fn row(&self, id: i64) -> (String, String) {
		sqlx::query_as("SELECT status, version FROM databases WHERE id = $1")
			.bind(id)
			.fetch_one(&self.db)
			.await
			.unwrap()
	}

	async fn upgrade_id(&self) -> i64 {
		sqlx::query_scalar("SELECT MAX(id) FROM database_upgrades")
			.fetch_one(&self.db)
			.await
			.unwrap()
	}

	async fn phase(&self) -> String {
		sqlx::query_scalar("SELECT phase FROM database_upgrades ORDER BY id DESC LIMIT 1")
			.fetch_one(&self.db)
			.await
			.unwrap()
	}

	async fn url(&self, id: i64) -> String {
		let (s, body) = self.send("GET", &format!("/databases/{id}"), None).await;
		assert!(s.is_success(), "{body}");
		let password = body["connection"]["password"].as_str().unwrap();
		format!("postgres://podkit:{password}@127.0.0.1:{PORT}/podkit")
	}

	/// Whether a process called `name` runs in the upgrade's new server.
	async fn copying_with(&self, id: i64, name: &str) -> bool {
		self.podman(&["exec", &format!("podkit-upgrade-dst-{id}"), "pgrep", name])
			.await
			.is_ok()
	}

	async fn cleanup(&self, ids: &[i64]) {
		for id in ids {
			for prefix in [
				format!("podkit-db-{id}-"),
				format!("podkit-pooler-{id}-"),
				format!("podkit-upgrade-src-{id}"),
				format!("podkit-upgrade-dst-{id}"),
			] {
				for name in self.containers(&prefix).await {
					let _ = self.podman(&["rm", "-f", "-t", "0", &name]).await;
				}
			}
			let volumes = self
				.podman(&["volume", "ls", "--format", "{{.Name}}"])
				.await
				.unwrap_or_default();
			for name in volumes
				.lines()
				.filter(|v| v.starts_with(&format!("podkit-db-{id}-")))
			{
				let _ = self.podman(&["volume", "rm", "-f", name]).await;
			}
		}
		let networks: Vec<String> = sqlx::query_scalar("SELECT podman_name FROM networks")
			.fetch_all(&self.db)
			.await
			.unwrap_or_default();
		for name in networks {
			let _ = self.podman(&["network", "rm", "-f", &name]).await;
		}
		if let Some(mut child) = self.agent.lock().await.take() {
			let _ = child.kill().await;
		}
	}
}

/// Connects to the database's published port, waiting for the server to listen.
async fn connect(url: &str) -> PgConnection {
	let deadline = Instant::now() + Duration::from_mins(2);
	loop {
		match PgConnection::connect(url).await {
			Ok(connection) => return connection,
			Err(e) if Instant::now() > deadline => panic!("cannot connect: {e}"),
			Err(_) => tokio::time::sleep(Duration::from_millis(500)).await,
		}
	}
}

async fn run_sql(connection: &mut PgConnection, statements: &[&'static str]) {
	for sql in statements {
		sqlx::raw_sql(*sql)
			.execute(&mut *connection)
			.await
			.unwrap_or_else(|e| panic!("{sql}: {e}"));
	}
}

/// What must be the same before and after: rows, sequence, large object, extensions, roles with
/// their password verifiers, settings, comments, grants and owners, over both databases.
async fn fingerprint(url: &str) -> Vec<String> {
	let mut seen = Vec::new();
	for (database, queries) in [
		(
			"podkit",
			vec![
				"SELECT count(*) || ' ' || sum(length(note)) FROM big",
				"SELECT last_value || ' ' || is_called FROM counter",
				"SELECT convert_from(lo_get(90001), 'UTF8')",
				"SELECT string_agg(extname, ',' ORDER BY extname) FROM pg_extension",
				// Bringing the pooler back sets its own role's password again.
				"SELECT string_agg(rolname || ':' || rolpassword, ';' ORDER BY rolname) \
					FROM pg_authid WHERE rolname !~ '^pg_' AND rolname <> 'podkit_pooler'",
				"SELECT string_agg(coalesce(d.datname, '*') || coalesce(r.rolname, '*') || s.setconfig::text, ';' \
					ORDER BY d.datname, r.rolname) FROM pg_db_role_setting s \
					LEFT JOIN pg_database d ON d.oid = s.setdatabase LEFT JOIN pg_roles r ON r.oid = s.setrole",
				"SELECT obj_description('big'::regclass)",
				"SELECT has_table_privilege('app2', 'big', 'SELECT')::text",
				"SELECT string_agg(datname || ' ' || pg_get_userbyid(datdba) || ' ' || datcollate, ';' ORDER BY datname) \
					FROM pg_database WHERE NOT datistemplate",
			],
		),
		(
			"other",
			vec![
				"SELECT count(*)::text FROM notes",
				"SELECT current_setting('work_mem')",
			],
		),
	] {
		let mut connection =
			connect(&format!("{}/{database}", url.rsplit_once('/').unwrap().0)).await;
		for sql in queries {
			let row = sqlx::query(sql)
				.fetch_one(&mut connection)
				.await
				.unwrap_or_else(|e| panic!("{sql}: {e}"));
			seen.push(row.get::<String, _>(0));
		}
	}
	seen
}

async fn server_major(url: &str) -> String {
	let mut connection = connect(url).await;
	sqlx::query_scalar("SELECT (current_setting('server_version_num')::int / 10000)::text")
		.fetch_one(&mut connection)
		.await
		.unwrap()
}

/// Writes one numbered row after another over the published port until told to stop, noting
/// which commits were acknowledged and how many attempts failed.
struct Writer {
	acknowledged: Arc<Mutex<Vec<i64>>>,
	refused: Arc<Mutex<usize>>,
	stop: CancellationToken,
	task: tokio::task::JoinHandle<()>,
}

impl Writer {
	fn start(url: String) -> Self {
		let acknowledged: Arc<Mutex<Vec<i64>>> = Arc::default();
		let refused: Arc<Mutex<usize>> = Arc::default();
		let stop = CancellationToken::new();
		let task = tokio::spawn({
			let (acknowledged, refused, stop) =
				(acknowledged.clone(), refused.clone(), stop.clone());
			async move {
				let mut connection: Option<PgConnection> = None;
				let mut n = 0i64;
				while !stop.is_cancelled() {
					tokio::time::sleep(Duration::from_millis(20)).await;
					if connection.is_none() {
						connection = PgConnection::connect(&url).await.ok();
					}
					let Some(open) = connection.as_mut() else {
						*refused.lock().unwrap() += 1;
						continue;
					};
					n += 1;
					let written = sqlx::query("INSERT INTO writes (n) VALUES ($1)")
						.bind(n)
						.execute(open)
						.await;
					if written.is_ok() {
						acknowledged.lock().unwrap().push(n);
					} else {
						*refused.lock().unwrap() += 1;
						connection = None;
					}
				}
			}
		});
		Self {
			acknowledged,
			refused,
			stop,
			task,
		}
	}

	async fn finish(self) -> (Vec<i64>, usize) {
		self.stop.cancel();
		self.task.await.unwrap();
		let acknowledged = self.acknowledged.lock().unwrap().clone();
		let refused = *self.refused.lock().unwrap();
		(acknowledged, refused)
	}
}

async fn create(live: &Live, extra: Value) -> i64 {
	let mut body = json!({ "name": "pg", "engine": "postgres", "version": "17",
		"server_id": live.server });
	body.as_object_mut()
		.unwrap()
		.extend(extra.as_object().unwrap().clone());
	let (s, database) = live.send("POST", "/databases", Some(body)).await;
	assert!(s.is_success(), "{database}");
	let id = database["id"].as_i64().unwrap();
	live.run(JobKind::DatabaseProvision, id).await.unwrap();
	id
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
#[ignore = "needs PODKIT_LIVE_PODMAN_SOCKET, the podkit-agent binary, the images; binds ports"]
async fn upgrade_live_17_to_18_survives_failures_and_agent_kills_and_rolls_back(db: PgPool) {
	let Some(socket) = crate::tests::live_podman_socket("upgrade_live") else {
		return;
	};
	let live = Live::new(db, socket).await;
	let mut made = Vec::new();
	let result = futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(scenario(
		&live, &mut made,
	)))
	.await;
	live.cleanup(&made).await;
	if let Err(panic) = result {
		std::panic::resume_unwind(panic);
	}
}

#[allow(
	clippy::too_many_lines,
	reason = "one scenario, in the order it happens"
)]
async fn scenario(live: &Live, made: &mut Vec<i64>) {
	let id = create(live, json!({ "public_port": PORT })).await;
	made.push(id);
	let url = live.url(id).await;
	let mut seed = connect(&url).await;
	run_sql(
		&mut seed,
		&[
			"CREATE EXTENSION citext",
			"CREATE EXTENSION pg_trgm",
			"CREATE ROLE app2 LOGIN PASSWORD 'app2-secret'",
			"CREATE TABLE big (id int PRIMARY KEY, note citext NOT NULL)",
			"INSERT INTO big SELECT n, md5(n::text) || md5((n+1)::text) FROM generate_series(1, 2000000) n",
			"CREATE INDEX big_note ON big USING gin ((note::text) gin_trgm_ops) WHERE id < 100000",
			"COMMENT ON TABLE big IS 'the big one'",
			"GRANT SELECT ON big TO app2",
			"CREATE SEQUENCE counter",
			"SELECT setval('counter', 4242)",
			"SELECT lo_from_bytea(90001, 'a large object')",
			"CREATE TABLE writes (n bigint PRIMARY KEY)",
			"CREATE DATABASE other OWNER app2",
			"ALTER DATABASE other SET work_mem = '7MB'",
			"ALTER ROLE app2 IN DATABASE other SET statement_timeout = '90s'",
			"ALTER ROLE app2 SET application_name = 'two'",
			"ALTER DATABASE podkit SET random_page_cost = 1.5",
		],
	)
	.await;
	let mut other = connect(&format!("{}/other", url.rsplit_once('/').unwrap().0)).await;
	run_sql(
		&mut other,
		&["CREATE TABLE notes AS SELECT generate_series(1, 17) n"],
	)
	.await;
	drop((seed, other));
	let (s, body) = live
		.send(
			"PUT",
			&format!("/databases/{id}/pooler"),
			Some(json!({ "public_port": POOLED_PORT })),
		)
		.await;
	assert_eq!(s, StatusCode::ACCEPTED, "{body}");
	live.run(JobKind::DatabasePooler, id).await.unwrap();
	// Taken with the pooler's login role, which the upgrade carries too.
	let before = fingerprint(&url).await;

	// The preflight sees the extensions in the 18 image and passes them.
	let (s, report) = live
		.send(
			"POST",
			&format!("/databases/{id}/upgrade/preflight"),
			Some(json!({ "version": "18" })),
		)
		.await;
	assert_eq!(s, StatusCode::OK, "{report}");
	let levels: Vec<(&str, &str)> = report["findings"]
		.as_array()
		.unwrap()
		.iter()
		.map(|f| (f["title"].as_str().unwrap(), f["level"].as_str().unwrap()))
		.collect();
	assert!(
		levels.contains(&("Extensions in the new image", "pass")),
		"{report}"
	);
	assert!(
		levels.contains(&("Disk space for a second copy", "pass")),
		"{report}"
	);

	// A restore that fails: the check reads a table the dump loads after the one it guards.
	let mut connection = connect(&url).await;
	run_sql(
		&mut connection,
		&[
			"CREATE TABLE zz_lookup (v int PRIMARY KEY)",
			"INSERT INTO zz_lookup VALUES (1)",
			"CREATE FUNCTION known(x int) RETURNS boolean LANGUAGE sql \
				AS 'SELECT EXISTS (SELECT 1 FROM public.zz_lookup WHERE v = x)'",
			"CREATE TABLE aa_items (x int CHECK (public.known(x)))",
			"INSERT INTO aa_items VALUES (1)",
		],
	)
	.await;
	drop(connection);
	live.upgrade(id).await;
	let failure = live.run(JobKind::DatabaseUpgrade, id).await.unwrap_err();
	assert!(failure.contains("the copy failed"), "{failure}");
	let failed = live.upgrade_id().await;
	assert_eq!(live.row(id).await, ("running".to_owned(), "17".to_owned()));
	assert_eq!(live.phase().await, "failed");
	assert_eq!(server_major(&url).await, "17");
	assert!(
		!live
			.volume_exists(&format!("podkit-db-{id}-data-g{failed}"))
			.await
	);
	assert!(live.containers("podkit-upgrade-").await.is_empty());
	let mut connection = connect(&url).await;
	run_sql(
		&mut connection,
		&[
			"DROP TABLE aa_items",
			"DROP FUNCTION known",
			"DROP TABLE zz_lookup",
		],
	)
	.await;
	drop(connection);
	assert_eq!(fingerprint(&url).await, before);

	// The agent is killed while pg_dumpall is writing into the new server.
	cut_off(live, id, &url, &before, Cut::DuringCopy).await;
	// And once the copy is through, before the swap.
	cut_off(live, id, &url, &before, Cut::BeforeSwap).await;

	// Killed right after the swap: the new version is what comes up.
	let writer = Writer::start(url.clone());
	tokio::time::sleep(Duration::from_secs(2)).await;
	live.upgrade(id).await;
	let (result, ()) = tokio::join!(live.run(JobKind::DatabaseUpgrade, id), async {
		while live.phase().await != "swapped" {
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
		live.kill_agent().await;
	});
	result.unwrap_err();
	let upgrade = live.upgrade_id().await;
	assert_eq!(
		live.row(id).await,
		("upgrading".to_owned(), "18".to_owned())
	);
	// Nothing serves the old data while the new one is not up yet.
	live.start_agent().await;
	live.retry(id).await.unwrap();
	assert_eq!(live.row(id).await, ("running".to_owned(), "18".to_owned()));
	assert_eq!(live.phase().await, "done");
	assert_eq!(server_major(&url).await, "18");
	// The writer comes back by itself on the new server.
	let resumed_at = writer.acknowledged.lock().unwrap().len();
	tokio::time::sleep(Duration::from_secs(3)).await;
	let (acknowledged, refused) = writer.finish().await;
	assert!(refused > 0, "the writer was never refused");
	assert!(
		acknowledged.len() > resumed_at,
		"the writer never came back"
	);
	let mut connection = connect(&url).await;
	let stored: Vec<i64> = sqlx::query_scalar("SELECT n FROM writes ORDER BY n")
		.fetch_all(&mut connection)
		.await
		.unwrap();
	let lost: Vec<&i64> = acknowledged
		.iter()
		.filter(|n| !stored.contains(n))
		.collect();
	assert!(lost.is_empty(), "acknowledged writes are gone: {lost:?}");
	drop(connection);

	assert_eq!(fingerprint(&url).await, before);
	// The second role logs in with its old password, and so does the pooler's client.
	let app2 = url.replace("podkit:", "app2:");
	let password = url.split(':').nth(2).unwrap().split('@').next().unwrap();
	let app2 = app2.replace(password, "app2-secret");
	connect(&app2.replace("/podkit", "/other")).await;
	let pooled = url.replace(&PORT.to_string(), &POOLED_PORT.to_string());
	assert_eq!(server_major(&pooled).await, "18");
	assert!(live.volume_exists(&format!("podkit-db-{id}-data")).await);

	// Roll back: the 17 database, as it was at the swap.
	let mut connection = connect(&url).await;
	run_sql(&mut connection, &["CREATE TABLE after_upgrade (x int)"]).await;
	drop(connection);
	let (s, body) = live
		.send(
			"POST",
			&format!("/databases/{id}/upgrade/rollback"),
			Some(json!({ "confirm": "pg" })),
		)
		.await;
	assert_eq!(s, StatusCode::ACCEPTED, "{body}");
	live.run(JobKind::DatabaseUpgrade, id).await.unwrap();
	assert_eq!(live.row(id).await, ("running".to_owned(), "17".to_owned()));
	assert_eq!(server_major(&url).await, "17");
	assert_eq!(fingerprint(&url).await, before);
	let mut connection = connect(&url).await;
	let after: bool = sqlx::query_scalar("SELECT to_regclass('after_upgrade') IS NOT NULL")
		.fetch_one(&mut connection)
		.await
		.unwrap();
	assert!(!after);
	drop(connection);

	let (s, body) = live
		.send(
			"DELETE",
			&format!("/databases/{id}/upgrade/kept-copy"),
			None,
		)
		.await;
	assert_eq!(s, StatusCode::ACCEPTED, "{body}");
	live.run(JobKind::DatabaseUpgrade, id).await.unwrap();
	assert!(
		!live
			.volume_exists(&format!("podkit-db-{id}-data-g{upgrade}"))
			.await
	);
	assert!(live.volume_exists(&format!("podkit-db-{id}-data")).await);
	assert_eq!(server_major(&url).await, "17");
}

const GARAGE: &str = "docker.io/dxflrs/garage:v2.5.0";
const ACCESS_KEY: &str = "GK0123456789abcdef01234567";
const SECRET_KEY: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

/// Polls `sql`, one boolean, until it is true.
async fn until(db: &PgPool, what: &str, sql: &'static str) {
	let deadline = Instant::now() + Duration::from_mins(5);
	while !sqlx::query_scalar::<_, bool>(sql)
		.fetch_one(db)
		.await
		.unwrap()
	{
		assert!(Instant::now() < deadline, "never happened: {what}");
		tokio::time::sleep(Duration::from_secs(1)).await;
	}
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
#[ignore = "needs PODKIT_LIVE_PODMAN_SOCKET, the podkit-agent binary, the images; binds ports"]
async fn upgrade_live_of_an_archiving_database_backs_up_first_and_restores_after(db: PgPool) {
	let Some(socket) = crate::tests::live_podman_socket("upgrade_live") else {
		return;
	};
	outbound::install_ring_provider();
	let garage = "pk-upgrade-garage";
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
	let _ = podman_at(&socket, &["rm", "-f", "-t", "0", garage]).await;
	podman_at(
		&socket,
		&[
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
			"GARAGE_DEFAULT_BUCKET=upgrade",
			GARAGE,
			"/garage",
			"server",
			"--single-node",
			"--default-bucket",
		],
	)
	.await
	.unwrap();
	let live = Live::new(db, socket.clone()).await;
	let mut made = Vec::new();
	let result = futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(archiving(
		&live, &mut made,
	)))
	.await;
	live.state.shutdown.cancel();
	live.cleanup(&made).await;
	let _ = podman_at(&socket, &["rm", "-f", "-t", "0", garage]).await;
	if let Err(panic) = result {
		std::panic::resume_unwind(panic);
	}
}

#[allow(
	clippy::too_many_lines,
	reason = "one scenario, in the order it happens"
)]
async fn archiving(live: &Live, made: &mut Vec<i64>) {
	sqlx::query(
		"INSERT INTO backup_targets
			(id, team_id, name, endpoint, region, bucket, access_key_id, secret_access_key, path_style)
		VALUES (9901, $1, 'garage', $2, 'garage', 'upgrade', $3, $4, TRUE)",
	)
	.bind(live.team)
	.bind(format!("http://127.0.0.1:{S3_PORT}"))
	.bind(ACCESS_KEY)
	.bind(live.state.secrets.encrypt(SECRET_KEY).unwrap())
	.execute(&live.db)
	.await
	.unwrap();
	tokio::spawn(crate::jobs::worker::run_dispatcher(
		live.state.clone(),
		live.state.shutdown.clone(),
	));
	let (s, database) = live
		.send(
			"POST",
			"/databases",
			Some(json!({ "name": "pg", "engine": "postgres", "version": "17",
				"server_id": live.server, "public_port": PORT })),
		)
		.await;
	assert!(s.is_success(), "{database}");
	let id = database["id"].as_i64().unwrap();
	made.push(id);
	let running = "SELECT EXISTS (SELECT 1 FROM databases WHERE status = 'running' AND container_id IS NOT NULL)";
	until(&live.db, "the database runs", running).await;
	let (s, body) = live
		.send(
			"PUT",
			&format!("/databases/{id}/settings"),
			Some(json!({ "public_port": PORT, "backup_target_id": 9901, "pitr_enabled": true })),
		)
		.await;
	assert!(s.is_success(), "{body}");
	until(
		&live.db,
		"the settings are applied",
		"SELECT NOT EXISTS (SELECT 1 FROM jobs WHERE status IN ('queued', 'running'))",
	)
	.await;
	until(&live.db, "the database runs again", running).await;
	tokio::spawn(crate::backups::pitr::run_shipping(
		live.state.clone(),
		live.state.shutdown.clone(),
	));
	until(
		&live.db,
		"a base backup of 17",
		"SELECT EXISTS (SELECT 1 FROM pitr_base_backups WHERE status = 'succeeded' AND generation = 0)",
	)
	.await;
	let url = live.url(id).await;
	let mut connection = connect(&url).await;
	run_sql(
		&mut connection,
		&["CREATE TABLE t (x text)", "INSERT INTO t VALUES ('before')"],
	)
	.await;
	drop(connection);

	live.upgrade(id).await;
	until(
		&live.db,
		"the upgrade ends",
		"SELECT EXISTS (SELECT 1 FROM database_upgrades WHERE phase IN ('done', 'failed'))",
	)
	.await;
	assert_eq!(live.phase().await, "done");
	let upgrade = live.upgrade_id().await;
	let proven: (i64, i64) = sqlx::query_as(
		"SELECT (SELECT COUNT(*) FROM backups WHERE status = 'succeeded'),
			(SELECT COUNT(*) FROM restore_drills WHERE status = 'passed')",
	)
	.fetch_one(&live.db)
	.await
	.unwrap();
	assert_eq!(proven, (1, 1));

	until(&live.db, "a base backup of 18", "SELECT EXISTS (SELECT 1 FROM pitr_base_backups b JOIN databases d ON d.id = b.database_id WHERE b.status = 'succeeded' AND b.generation = d.generation AND d.generation > 0)").await;
	let key: String = sqlx::query_scalar(
		"SELECT key FROM pitr_base_backups WHERE generation = $1 AND status = 'succeeded' LIMIT 1",
	)
	.bind(upgrade)
	.fetch_one(&live.db)
	.await
	.unwrap();
	assert!(
		key.contains(&format!("pitr/db-{id}/g{upgrade}/base/")),
		"{key}"
	);

	let mut connection = connect(&url).await;
	run_sql(&mut connection, &["INSERT INTO t VALUES ('kept')"]).await;
	tokio::time::sleep(Duration::from_secs(2)).await;
	let target = time::OffsetDateTime::now_utc();
	tokio::time::sleep(Duration::from_secs(2)).await;
	run_sql(
		&mut connection,
		&["INSERT INTO t VALUES ('later')", "SELECT pg_switch_wal()"],
	)
	.await;
	drop(connection);
	let deadline = Instant::now() + Duration::from_mins(4);
	loop {
		let until: Option<time::OffsetDateTime> =
			sqlx::query_scalar("SELECT pitr_archived_until FROM databases WHERE id = $1")
				.bind(id)
				.fetch_one(&live.db)
				.await
				.unwrap();
		if until.is_some_and(|u| u > target) {
			break;
		}
		assert!(Instant::now() < deadline, "the WAL was not shipped");
		tokio::time::sleep(Duration::from_secs(2)).await;
	}
	let project = live.base.rsplit('/').next().unwrap().parse().unwrap();
	let user = crate::tests::user_id(&live.db, "alice").await;
	let copy = crate::backups::pitr::service::restore(
		&live.state,
		crate::ids::UserId(user),
		crate::ids::TeamId(live.team),
		crate::ids::ProjectId(project),
		crate::ids::DatabaseId(id),
		crate::backups::pitr::service::RestoreInput {
			target_time: target,
			name: "restored".to_owned(),
		},
	)
	.await
	.unwrap();
	made.push(copy.id.0);
	until(&live.db, "the restore ends", "SELECT EXISTS (SELECT 1 FROM databases WHERE name = 'restored' AND status IN ('running', 'failed'))").await;
	let restored = crate::databases::find_by_id(&live.db, copy.id)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(restored.version, "18", "{:?}", restored.status_message);
	let container = restored.container_id.expect("a restored container");
	let rows = live
		.podman(&[
			"exec",
			&container,
			"psql",
			"-U",
			"podkit",
			"-d",
			"podkit",
			"-Atc",
			"SELECT string_agg(x, ',' ORDER BY x) FROM t",
		])
		.await
		.unwrap();
	assert_eq!(rows.trim(), "before,kept");
}

#[derive(Clone, Copy, PartialEq)]
enum Cut {
	DuringCopy,
	BeforeSwap,
}

/// Kills the agent at `cut` and checks that the old version serves again, untouched.
async fn cut_off(live: &Live, id: i64, url: &str, before: &[String], cut: Cut) {
	live.upgrade(id).await;
	let (result, ()) = tokio::join!(live.run(JobKind::DatabaseUpgrade, id), async {
		while !live.copying_with(id, "pg_dumpall").await {
			tokio::time::sleep(Duration::from_millis(50)).await;
		}
		if cut == Cut::BeforeSwap {
			while live.copying_with(id, "pg_dumpall").await {
				tokio::time::sleep(Duration::from_millis(50)).await;
			}
		}
		live.kill_agent().await;
	});
	result.unwrap_err();
	let cut_upgrade = live.upgrade_id().await;
	// Half done: offline, its temporary servers still there, nothing swapped.
	assert_eq!(
		live.row(id).await,
		("upgrading".to_owned(), "17".to_owned())
	);
	assert_eq!(live.phase().await, "reverting");
	assert!(
		live.containers(&format!("podkit-db-{id}-"))
			.await
			.is_empty()
	);
	assert!(PgConnection::connect(url).await.is_err());
	assert_eq!(live.containers("podkit-upgrade-").await.len(), 2);

	live.start_agent().await;
	live.retry(id).await.unwrap();
	assert!(live.containers("podkit-upgrade-").await.is_empty());
	assert_eq!(live.row(id).await, ("running".to_owned(), "17".to_owned()));
	assert_eq!(live.phase().await, "failed");
	assert_eq!(server_major(url).await, "17");
	assert_eq!(fingerprint(url).await, before);
	assert!(
		!live
			.volume_exists(&format!("podkit-db-{id}-data-g{cut_upgrade}"))
			.await
	);
}
