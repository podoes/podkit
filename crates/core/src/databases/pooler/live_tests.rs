//! The real thing: the real agent, Podman, Postgres and `PgBouncer`.
//!
//! It needs the `podkit-agent` binary built next to the test binary and a Podman API socket
//! named by `PODKIT_LIVE_PODMAN_SOCKET`:
//!
//! ```text
//! PODKIT_LIVE_PODMAN_SOCKET=/path/podman.sock \
//!   cargo test -p podkit-core --lib -- --ignored pooler_live
//! ```

use std::process::Stdio;
use std::time::Duration;

use axum::Router;
use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

use crate::jobs::{self, JobKind};
use crate::state::AppState;
use crate::tests::{call, server_id, state, user_with_team};

const PUBLIC_PORT: u16 = 26543;

struct Live {
	db: PgPool,
	state: AppState,
	app: Router,
	token: String,
	base: String,
	server: i64,
	socket: String,
}

impl Live {
	async fn podman(&self, args: &[&str]) -> Result<String, String> {
		let out = tokio::process::Command::new("podman")
			.arg("--url")
			.arg(format!("unix://{}", self.socket))
			.args(args)
			.output()
			.await
			.map_err(|e| e.to_string())?;
		let text = format!(
			"{}{}",
			String::from_utf8_lossy(&out.stdout),
			String::from_utf8_lossy(&out.stderr)
		);
		if out.status.success() {
			Ok(text)
		} else {
			Err(text)
		}
	}

	/// The running containers whose name starts with `prefix`.
	async fn containers(&self, prefix: &str) -> Vec<String> {
		self.podman(&[
			"ps",
			"--filter",
			&format!("name={prefix}"),
			"--format",
			"{{.Names}}",
		])
		.await
		.unwrap()
		.lines()
		.filter(|l| l.starts_with(prefix))
		.map(str::to_owned)
		.collect()
	}

	async fn send(&self, method: &str, rest: &str, body: Option<Value>) -> (StatusCode, Value) {
		let uri = format!("{}{rest}", self.base);
		call(&self.app, method, &uri, Some(&self.token), body).await
	}

	async fn run(&self, kind: JobKind, id: i64) {
		let job = jobs::latest_for(&self.db, kind, id)
			.await
			.unwrap()
			.expect("a queued job");
		let mut log = self.state.logs.open(job.id).await.unwrap();
		crate::databases::run::run(&self.state, &job, &CancellationToken::new(), &mut log)
			.await
			.unwrap_or_else(|e| panic!("{kind:?} of {id}: {e:?}"));
		log.finish().await;
		sqlx::query("UPDATE jobs SET status = 'succeeded' WHERE id = $1")
			.bind(job.id)
			.execute(&self.db)
			.await
			.unwrap();
	}

	/// SQL as the superuser over the database container's own socket.
	async fn admin(&self, container: &str, sql: &str) -> String {
		self.podman(&[
			"exec", container, "psql", "-U", "podkit", "-d", "podkit", "-Atqc", sql,
		])
		.await
		.unwrap_or_else(|e| panic!("{sql}: {e}"))
		.trim()
		.to_owned()
	}

	/// One query through the pooler, from inside the environment's network.
	async fn pooled(
		&self,
		from: &str,
		host: &str,
		user: &str,
		password: &str,
	) -> Result<String, String> {
		self.podman(&[
			"exec",
			from,
			"psql",
			&format!("postgres://{user}:{password}@{host}:6432/podkit?connect_timeout=5"),
			"-Atqc",
			"SELECT current_user",
		])
		.await
		.map(|out| out.trim().to_owned())
	}
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
#[ignore = "needs PODKIT_LIVE_PODMAN_SOCKET, the podkit-agent binary, the postgres and pgbouncer images; binds port 26543"]
async fn pooler_live_pools_clients_and_follows_a_password_change(db: PgPool) {
	let Some(socket) = crate::tests::live_podman_socket("pooler_live") else {
		return;
	};
	let state = state(db.clone());
	let agent_dir = tempfile::tempdir().unwrap().keep();
	let mut agent = tokio::process::Command::new(crate::tests::agent_binary())
		.arg("--data-dir")
		.arg(&agent_dir)
		.arg("--podman-socket")
		.arg(&socket)
		.arg("--socket")
		.arg(&state.config.local_agent_socket)
		.stdout(Stdio::inherit())
		.stderr(Stdio::inherit())
		.kill_on_drop(true)
		.spawn()
		.expect("start podkit-agent");
	for _ in 0..100 {
		if state.config.local_agent_socket.exists() {
			break;
		}
		tokio::time::sleep(Duration::from_millis(100)).await;
	}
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
	let live = Live {
		server: server_id(&db, team).await,
		base: format!("/api/v1/teams/{team}/projects/{}", project["id"]),
		db,
		state,
		app,
		token,
		socket,
	};
	let mut made = None;
	let result = futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(scenario(
		&live, &mut made,
	)))
	.await;

	// Leave nothing behind, whatever happened above.
	if let Some(id) = made {
		for prefix in [format!("podkit-db-{id}-"), format!("podkit-pooler-{id}-")] {
			for name in live.containers(&prefix).await {
				let _ = live.podman(&["rm", "-f", "-t", "0", &name]).await;
			}
		}
		let _ = live
			.podman(&["volume", "rm", "-f", &format!("podkit-db-{id}-data")])
			.await;
	}
	let networks: Vec<String> = sqlx::query_scalar("SELECT podman_name FROM networks")
		.fetch_all(&live.db)
		.await
		.unwrap_or_default();
	for name in networks {
		let _ = live.podman(&["network", "rm", "-f", &name]).await;
	}
	let _ = agent.kill().await;
	if let Err(panic) = result {
		std::panic::resume_unwind(panic);
	}
}

#[allow(
	clippy::too_many_lines,
	reason = "one scenario, in the order it happens"
)]
async fn scenario(live: &Live, made: &mut Option<i64>) {
	let (s, database) = live
		.send(
			"POST",
			"/databases",
			Some(json!({ "name": "pg", "engine": "postgres", "server_id": live.server })),
		)
		.await;
	assert!(s.is_success(), "{database}");
	let id = database["id"].as_i64().unwrap();
	*made = Some(id);
	live.run(JobKind::DatabaseProvision, id).await;
	let pooler_path = format!("/databases/{id}/pooler");
	let (s, body) = live
		.send(
			"PUT",
			&pooler_path,
			Some(json!({ "pool_size": 20, "max_client_conn": 500, "public_port": PUBLIC_PORT })),
		)
		.await;
	assert_eq!(s, StatusCode::ACCEPTED, "{body}");
	live.run(JobKind::DatabasePooler, id).await;

	let pg = live.containers(&format!("podkit-db-{id}-")).await.remove(0);
	let pooler = live
		.containers(&format!("podkit-pooler-{id}-"))
		.await
		.remove(0);
	let host = format!("podkit-pooler-{id}");
	let (_, shown) = live.send("GET", &format!("/databases/{id}"), None).await;
	let password = shown["connection"]["password"].as_str().unwrap().to_owned();
	tokio::time::sleep(Duration::from_secs(1)).await;

	// SCRAM passes through for the database's user and for an ordinary role, and for no other
	// superuser.
	assert_eq!(
		live.pooled(&pg, &host, "podkit", &password).await.unwrap(),
		"podkit"
	);
	live.admin(&pg, "CREATE ROLE app LOGIN PASSWORD 'apppw'")
		.await;
	live.admin(&pg, "CREATE ROLE boss SUPERUSER LOGIN PASSWORD 'bosspw'")
		.await;
	assert_eq!(
		live.pooled(&pg, &host, "app", "apppw").await.unwrap(),
		"app"
	);
	live.pooled(&pg, &host, "boss", "bosspw").await.unwrap_err();
	live.pooled(&pg, &host, "podkit", "wrong")
		.await
		.unwrap_err();

	// The published port.
	let out = tokio::process::Command::new("psql")
		.arg(format!(
			"postgres://podkit:{password}@127.0.0.1:{PUBLIC_PORT}/podkit?connect_timeout=5"
		))
		.args(["-Atqc", "SELECT 1"])
		.output()
		.await
		.unwrap();
	assert_eq!(String::from_utf8_lossy(&out.stdout), "1\n", "{out:?}");

	// 200 clients, at most 20 server connections, with protocol-level prepared statements.
	let url_env = format!("PGPASSWORD={password}");
	let bench = format!(
		"echo 'SELECT pg_sleep(0.05);' > /tmp/q.sql && pgbench -n -M prepared -c 200 -j 4 -T 8 \
		 -f /tmp/q.sql -h {host} -p 6432 -U podkit podkit 2>&1"
	);
	let args = ["exec", "-e", &url_env, &pg, "sh", "-c", &bench];
	let load = live.podman(&args);
	let watch = async {
		let mut most = 0_u32;
		for _ in 0..20 {
			tokio::time::sleep(Duration::from_millis(350)).await;
			let n: u32 = live
				.admin(
					&pg,
					"SELECT COUNT(*) FROM pg_stat_activity WHERE backend_type = 'client backend' AND usename = 'podkit' AND datname = 'podkit' AND client_addr IS NOT NULL",
				)
				.await
				.parse()
				.unwrap();
			most = most.max(n);
		}
		most
	};
	let (load, most) = tokio::join!(load, watch);
	let load = load.unwrap();
	eprintln!("{load}\nmost server connections: {most}");
	assert!(load.contains("number of clients: 200"), "{load}");
	assert!(load.contains("number of failed transactions: 0 "), "{load}");
	assert!((15..=20).contains(&most), "{most}");

	// A new password works at once, the old one stops, and the pooler is left running.
	live.admin(&pg, "ALTER ROLE podkit PASSWORD 'rotated-password'")
		.await;
	assert_eq!(
		live.pooled(&pg, &host, "podkit", "rotated-password")
			.await
			.unwrap(),
		"podkit"
	);
	live.pooled(&pg, &host, "podkit", &password)
		.await
		.unwrap_err();
	assert_eq!(
		live.containers(&format!("podkit-pooler-{id}-")).await,
		std::slice::from_ref(&pooler)
	);

	// Neither password reaches the container's description or its log.
	let inspect = live.podman(&["inspect", &pooler]).await.unwrap();
	let logs = live.podman(&["logs", &pooler]).await.unwrap();
	let lookup = super::find(&live.db, crate::ids::DatabaseId(id))
		.await
		.unwrap()
		.unwrap();
	let lookup = live.state.secrets.decrypt(&lookup.password).unwrap();
	for secret in [&password, &lookup] {
		assert!(!inspect.contains(secret.as_str()));
		assert!(!logs.contains(secret.as_str()), "{logs}");
	}

	// A restart of the database brings a pooler that works.
	let (s, body) = live
		.send("POST", &format!("/databases/{id}/restart"), None)
		.await;
	assert!(s.is_success(), "{body}");
	live.run(JobKind::DatabaseProvision, id).await;
	let pg = live.containers(&format!("podkit-db-{id}-")).await.remove(0);
	tokio::time::sleep(Duration::from_secs(1)).await;
	assert_eq!(
		live.pooled(&pg, &host, "podkit", "rotated-password")
			.await
			.unwrap(),
		"podkit"
	);

	// Off: no container, no role.
	let (s, body) = live.send("DELETE", &pooler_path, None).await;
	assert!(s.is_success(), "{body}");
	live.run(JobKind::DatabasePooler, id).await;
	assert_eq!(
		live.containers(&format!("podkit-pooler-{id}-")).await,
		Vec::<String>::new()
	);
	assert_eq!(
		live.admin(
			&pg,
			"SELECT COUNT(*) FROM pg_roles WHERE rolname = 'podkit_pooler'"
		)
		.await,
		"0"
	);

	// An md5 password is not pooled.
	live.admin(
		&pg,
		"SET password_encryption = 'md5'; ALTER ROLE podkit PASSWORD 'old-style'",
	)
	.await;
	let (s, body) = live.send("PUT", &pooler_path, Some(json!({}))).await;
	assert_eq!(s, StatusCode::CONFLICT, "{body}");
	assert!(body.to_string().contains("rotate the password"), "{body}");
}
