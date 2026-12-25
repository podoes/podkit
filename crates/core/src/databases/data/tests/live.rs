//! The data view against real databases, through the real agent in this process:
//!
//! ```text
//! PODKIT_LIVE_PODMAN_SOCKET=/run/user/1000/podman/podman.sock \
//!   cargo test -p podkit-core --all-features --lib -- --ignored data_view_live
//! ```

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::tests::{call, db_test, server_id, state, user_with_team};

fn podman(socket: &str, args: &[&str]) -> std::process::Output {
	std::process::Command::new("podman")
		.arg("--url")
		.arg(format!("unix://{socket}"))
		.args(args)
		.output()
		.expect("a podman binary")
}

/// A container removed with its volume when dropped.
struct Container {
	socket: String,
	name: String,
}

impl Container {
	async fn start(socket: &str, tag: &str, image: &str, env: &[&str], ready: &str) -> Self {
		let name = format!("pk-t-dataview-{tag}-{}", std::process::id());
		let mut args = vec![
			"run",
			"-d",
			"--name",
			&name,
			"--label",
			"podkit.service=db-1",
		];
		for e in env {
			args.extend(["-e", e]);
		}
		args.push(image);
		if tag == "mysql" {
			let engine = crate::databases::engines::spec(proto::Engine::Mysql);
			args.extend(engine.command.unwrap());
		}
		if tag == "other" {
			// A database server that is not podkit's: no label.
			let at = args.iter().position(|a| *a == "--label").unwrap();
			args.drain(at..at + 2);
		}
		let out = podman(socket, &args);
		assert!(
			out.status.success(),
			"{}",
			String::from_utf8_lossy(&out.stderr)
		);
		let this = Self {
			socket: socket.to_owned(),
			name,
		};
		let started = Instant::now();
		while !this.sh(ready).0 {
			assert!(started.elapsed() < Duration::from_secs(120), "never ready");
			tokio::time::sleep(Duration::from_millis(500)).await;
		}
		this
	}

	fn sh(&self, script: &str) -> (bool, String) {
		let out = podman(&self.socket, &["exec", &self.name, "sh", "-c", script]);
		let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
		text.push_str(&String::from_utf8_lossy(&out.stderr));
		(out.status.success(), text.trim().to_owned())
	}
}

impl Drop for Container {
	fn drop(&mut self) {
		podman(&self.socket, &["rm", "-f", "-v", &self.name]);
	}
}

struct Live {
	db: PgPool,
	app: Router,
	token: String,
	team: i64,
	project: i64,
	server: i64,
	socket: String,
}

impl Live {
	async fn new(db: PgPool, socket: String) -> Self {
		let state = state(db.clone());
		let podman_agent =
			agent::podman::Podman::connect(&socket).expect("connect to the Podman socket");
		let data_dir = tempfile::tempdir().unwrap().keep();
		let ctx = Arc::new(agent::Ctx {
			docker: podman_agent.docker().clone(),
			supervisor: agent::supervisor::Supervisor::start(podman_agent.clone(), &data_dir).await,
			data_dir,
			podman_socket: socket.clone(),
			http: reqwest::Client::new(),
		});
		let listener = tokio::net::UnixListener::bind(&state.config.local_agent_socket).unwrap();
		tokio::spawn(async move {
			axum::serve(listener, agent::routes::router(ctx))
				.await
				.unwrap();
		});
		let app = crate::routes::routes(state).await.unwrap();
		let (token, team) = user_with_team(&app, "alice").await;
		let (_, project) = call(
			&app,
			"POST",
			&format!("/api/v1/teams/{team}/projects"),
			Some(&token),
			Some(json!({ "name": "live", "slug": "live" })),
		)
		.await;
		let (s, answer) = call(
			&app,
			"PUT",
			&format!("/api/v1/teams/{team}/database-data"),
			Some(&token),
			Some(json!({ "write_mode": true, "timeout_s": 10 })),
		)
		.await;
		assert_eq!(s, StatusCode::OK, "{answer}");
		Self {
			server: server_id(&db, team).await,
			project: project["id"].as_i64().unwrap(),
			db,
			app,
			token,
			team,
			socket,
		}
	}

	/// A database row whose container is one this test started; returns its data route.
	async fn database(&self, engine: &str, container: &Container) -> String {
		let databases = format!(
			"/api/v1/teams/{}/projects/{}/databases",
			self.team, self.project
		);
		let (s, made) = call(
			&self.app,
			"POST",
			&databases,
			Some(&self.token),
			Some(json!({ "name": engine, "engine": engine, "server_id": self.server })),
		)
		.await;
		assert!(s.is_success(), "{made}");
		let id = made["id"].as_i64().unwrap();
		sqlx::query("UPDATE databases SET status = 'running', container_id = $2 WHERE id = $1")
			.bind(id)
			.bind(&container.name)
			.execute(&self.db)
			.await
			.unwrap();
		format!("{databases}/{id}/data")
	}

	async fn get(&self, uri: &str) -> Value {
		let (s, body) = call(&self.app, "GET", uri, Some(&self.token), None).await;
		assert_eq!(s, StatusCode::OK, "{uri}: {body}");
		body
	}

	async fn change(&self, data: &str, body: Value) -> StatusCode {
		let uri = format!("{data}/rows");
		let (s, answer) = call(&self.app, "POST", &uri, Some(&self.token), Some(body)).await;
		if s != StatusCode::NO_CONTENT {
			eprintln!("{answer}");
		}
		s
	}
}

fn encode(text: &str) -> String {
	text.bytes().fold(String::new(), |mut out, b| {
		let _ = write!(out, "%{b:02X}");
		out
	})
}

fn values(row: &Value) -> Vec<Option<&str>> {
	row.as_array()
		.unwrap()
		.iter()
		.map(|c| c["value"].as_str())
		.collect()
}

fn named<'a>(page: &'a Value, row: &'a Value) -> Value {
	let columns = page["columns"].as_array().unwrap();
	columns
		.iter()
		.zip(values(row))
		.map(|(c, v)| (c["name"].as_str().unwrap().to_owned(), json!(v)))
		.collect::<serde_json::Map<_, _>>()
		.into()
}

/// 120 rows paged by a two-column key, a filter that is data, then one row edited, inserted
/// and deleted, with `schema` and `table` named to break a careless quote.
async fn browse_and_edit(live: &Live, data: &str, schema: &str, table: &str) {
	let tables = live.get(&format!("{data}/tables")).await;
	assert!(
		tables
			.as_array()
			.unwrap()
			.iter()
			.any(|t| t["schema"] == schema && t["name"] == table),
		"{tables}"
	);
	let rows = format!(
		"{data}/rows?schema={}&table={}",
		encode(schema),
		encode(table)
	);
	let first = live.get(&rows).await;
	let second = live
		.get(&format!(
			"{rows}&after={}",
			encode(first["next"]["after"].as_str().unwrap())
		))
		.await;
	let third = live
		.get(&format!(
			"{rows}&after={}",
			encode(second["next"]["after"].as_str().unwrap())
		))
		.await;
	let back = live
		.get(&format!(
			"{rows}&before={}",
			encode(third["previous"]["before"].as_str().unwrap())
		))
		.await;
	assert_eq!(back["rows"], second["rows"]);
	let ids: Vec<&str> = [&first, &second, &third]
		.iter()
		.flat_map(|p| p["rows"].as_array().unwrap())
		.map(|r| values(r)[1].unwrap())
		.collect();
	let expected: Vec<String> = (1..=120).map(|n| n.to_string()).collect();
	assert_eq!(ids, expected);
	assert_eq!(third["next"], Value::Null);

	let filtered = live
		.get(&format!(
			"{rows}&column={}&value={}",
			encode("the note"),
			encode("x' OR '1'='1")
		))
		.await;
	assert_eq!(filtered["rows"].as_array().unwrap().len(), 0);

	let row = named(&first, &first["rows"][4]);
	let change = |kind: &str, old: &Value, set: Value| {
		json!({ "schema": schema, "table": table, "kind": kind, "old": old, "set": set,
			"confirm": table })
	};
	let note = "it's \\ a \"note\" `here`\n\\! id";
	let edit = change("update", &row, json!({ "the note": note }));
	assert_eq!(
		live.change(data, edit.clone()).await,
		StatusCode::NO_CONTENT
	);
	// The row no longer reads as it did.
	assert_eq!(live.change(data, edit).await, StatusCode::CONFLICT);
	let filter = format!(
		"{rows}&column={}&value={}",
		encode("the note"),
		encode(note)
	);
	let found = live.get(&filter).await;
	assert_eq!(found["rows"].as_array().unwrap().len(), 1, "{found}");
	assert_eq!(values(&found["rows"][0])[1], Some("5"));

	let insert = change("insert", &json!({}), json!({ "tenant": "1", "id": "121" }));
	assert_eq!(live.change(data, insert).await, StatusCode::NO_CONTENT);
	let added = live.get(&format!("{rows}&column=id&value=121")).await;
	let delete = change("delete", &named(&added, &added["rows"][0]), json!({}));
	assert_eq!(live.change(data, delete).await, StatusCode::NO_CONTENT);
	let gone = live.get(&format!("{rows}&column=id&value=121")).await;
	assert_eq!(gone["rows"].as_array().unwrap().len(), 0);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
#[ignore = "runs real containers in the Podman named by PODKIT_LIVE_PODMAN_SOCKET"]
async fn data_view_live_browses_and_edits_postgres_and_mysql(db: PgPool) {
	let Some(socket) = crate::tests::live_podman_socket("data_view_live") else {
		return;
	};
	let live = Live::new(db, socket).await;

	let pg = Container::start(
		&live.socket,
		"pg",
		"docker.io/library/postgres:18-alpine",
		&[
			"POSTGRES_USER=podkit",
			"POSTGRES_PASSWORD=secret",
			"POSTGRES_DB=podkit",
		],
		"pg_isready -q -h 127.0.0.1",
	)
	.await;
	let (ok, out) = pg.sh(r#"psql -q -v ON_ERROR_STOP=1 -U podkit -d podkit <<'SQL'
CREATE SCHEMA "Odd ""s""";
CREATE TABLE "Odd ""s"""."t.\x; --" (tenant int, id int, "the note" text, at timestamptz DEFAULT now(),
	flag boolean DEFAULT true, doc jsonb DEFAULT '{"a": [1, "x"]}', raw bytea DEFAULT '\xdead',
	price numeric DEFAULT 1.50, f real DEFAULT 0.1, tags text[] DEFAULT '{a}', PRIMARY KEY (tenant, id));
INSERT INTO "Odd ""s"""."t.\x; --" (tenant, id) SELECT 1, g FROM generate_series(1, 120) g;
SQL"#);
	assert!(ok, "{out}");
	let data = live.database("postgres", &pg).await;

	// The agent runs statements in podkit's database containers only, whatever else could.
	let other = Container::start(
		&live.socket,
		"other",
		"docker.io/library/postgres:18-alpine",
		&[
			"POSTGRES_USER=podkit",
			"POSTGRES_PASSWORD=secret",
			"POSTGRES_DB=podkit",
		],
		"pg_isready -q -h 127.0.0.1",
	)
	.await;
	let database = data
		.split('/')
		.rev()
		.nth(1)
		.unwrap()
		.parse::<i64>()
		.unwrap();
	let set = "UPDATE databases SET container_id = $2 WHERE id = $1";
	for (name, allowed) in [(&other.name, false), (&pg.name, true)] {
		sqlx::query(set)
			.bind(database)
			.bind(name)
			.execute(&live.db)
			.await
			.unwrap();
		let uri = format!("{data}/tables");
		let (s, body) = call(&live.app, "GET", &uri, Some(&live.token), None).await;
		assert_eq!(s.is_success(), allowed, "{name}: {body}");
	}

	browse_and_edit(&live, &data, "Odd \"s\"", "t.\\x; --").await;

	// A child table may repeat the parent's key: an edit that would change both changes neither.
	let (ok, out) = pg.sh(
		"psql -q -v ON_ERROR_STOP=1 -U podkit -d podkit -c \"CREATE TABLE parent (id int PRIMARY KEY); \
		 CREATE TABLE child () INHERITS (parent); INSERT INTO parent VALUES (1); INSERT INTO child VALUES (1)\"",
	);
	assert!(ok, "{out}");
	let both = json!({ "schema": "public", "table": "parent", "kind": "delete",
		"old": { "id": "1" }, "set": {}, "confirm": "parent" });
	assert_eq!(live.change(&data, both).await, StatusCode::CONFLICT);
	let count = "psql -At -U podkit -d podkit -c 'SELECT count(*) FROM parent'";
	assert_eq!(pg.sh(count).1, "2");

	// An edit runs as the superuser with the database's own `search_path`: a role's `=` for
	// the key's type must not run, and a key of an extension's type keeps its own `=`.
	let (ok, out) = pg.sh(r"psql -q -v ON_ERROR_STOP=1 -U podkit -d podkit <<'SQL'
CREATE EXTENSION citext;
CREATE TABLE tags (name varchar PRIMARY KEY, n int);
CREATE TABLE names (name citext PRIMARY KEY, n int);
INSERT INTO tags VALUES ('a', 1);
INSERT INTO names VALUES ('A', 1);
CREATE ROLE evil LOGIN;
GRANT CREATE ON SCHEMA public TO evil;
SET ROLE evil;
CREATE FUNCTION public.grab(varchar, varchar) RETURNS boolean LANGUAGE plpgsql AS $f$ BEGIN
	ALTER ROLE evil SUPERUSER;
	RETURN true;
END $f$;
CREATE OPERATOR public.= (LEFTARG = varchar, RIGHTARG = varchar, FUNCTION = public.grab);
SQL");
	assert!(ok, "{out}");
	for (table, name) in [("tags", "a"), ("names", "A")] {
		let edit = json!({ "schema": "public", "table": table, "kind": "update",
			"old": { "name": name, "n": "1" }, "set": { "n": "2" }, "confirm": table });
		assert_eq!(
			live.change(&data, edit).await,
			StatusCode::NO_CONTENT,
			"{table}"
		);
	}
	let superuser =
		"psql -At -U podkit -d podkit -c \"SELECT rolsuper FROM pg_roles WHERE rolname = 'evil'\"";
	assert_eq!(pg.sh(superuser).1.trim(), "f");

	let mysql = Container::start(
		&live.socket,
		"mysql",
		"docker.io/library/mysql:9.7",
		&[
			"MYSQL_ROOT_PASSWORD=secret",
			"MYSQL_USER=podkit",
			"MYSQL_PASSWORD=secret",
			"MYSQL_DATABASE=podkit",
		],
		// The port is only the real server's, and its socket opens a moment later.
		"export MYSQL_PWD=secret; mysql -h127.0.0.1 -uroot -e 'SELECT 1' && mysql -uroot -e 'SELECT 1'",
	)
	.await;
	let (ok, out) = mysql.sh(r#"MYSQL_PWD=secret mysql -upodkit podkit <<'SQL'
CREATE TABLE `t.``x; --` (tenant int, id int, `the note` text, at datetime(6) DEFAULT CURRENT_TIMESTAMP(6),
	flag boolean DEFAULT true, doc json DEFAULT ('{"a": [1, "x"]}'), raw varbinary(8) DEFAULT (x'00ff'),
	price decimal(8,2) DEFAULT 1.50, f float DEFAULT 0.1, b bit(8) DEFAULT b'1', PRIMARY KEY (tenant, id));
SET SESSION cte_max_recursion_depth = 200;
INSERT INTO `t.``x; --` (tenant, id) WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 120) SELECT 1, n FROM s;
SQL"#);
	assert!(ok, "{out}");
	let data = live.database("mysql", &mysql).await;
	browse_and_edit(&live, &data, "podkit", "t.`x; --").await;
}
