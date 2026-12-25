//! A bundle round trip against a stand-in agent that keeps the volumes, databases and
//! staged files in memory, and what a hostile or damaged bundle does.
//!
//! `cargo test -p podkit-core --lib -- bundle`

use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use age::secrecy::SecretString;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{Method, Request, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use base64::Engine as _;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tower::ServiceExt as _;

use super::format::{self, Data, DataRef, Entry, Key, Manifest, Reader, Seal, hex};
use crate::state::AppState;
use crate::tests::volume_backups::ndjson;
use crate::tests::{call, server_id, state, user_with_team};

const PASSPHRASE: &str = "correct horse bundle staple";
const SECRET: &str = "hunter2-bundle-0xCAFE";
const FILE: &str = "podkit-bundle-volume-payload-0c11";
const ROWS: &str = "INSERT INTO t VALUES ('podkit-bundle-row-7d2e')";

#[derive(Default)]
struct Agent {
	files: Mutex<HashMap<String, Vec<u8>>>,
	volumes: Mutex<BTreeMap<String, Vec<u8>>>,
	databases: Mutex<BTreeMap<String, Vec<u8>>>,
	calls: Mutex<Vec<String>>,
	fail_dump: AtomicBool,
	fail_database_restore: AtomicBool,
	old: AtomicBool,
}

impl Agent {
	fn log(&self, line: impl Into<String>) {
		self.calls.lock().unwrap().push(line.into());
	}

	fn calls_with(&self, prefix: &str) -> Vec<String> {
		self.calls
			.lock()
			.unwrap()
			.iter()
			.filter(|c| c.starts_with(prefix))
			.cloned()
			.collect()
	}

	fn store(&self, path: &str, raw: &[u8]) -> Value {
		let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
		gz.write_all(raw).unwrap();
		self.files
			.lock()
			.unwrap()
			.insert(path.to_owned(), gz.finish().unwrap());
		json!(path)
	}

	fn measure(&self, path: &str) -> Value {
		let files = self.files.lock().unwrap();
		let bytes = &files[path];
		json!({ "path": path, "size": bytes.len(), "sha256": hex(&Sha256::digest(bytes)),
			"raw_bytes": inflate(bytes).len() })
	}
}

fn inflate(bytes: &[u8]) -> Vec<u8> {
	let mut out = Vec::new();
	flate2::read::GzDecoder::new(bytes)
		.read_to_end(&mut out)
		.unwrap();
	out
}

type A = State<Arc<Agent>>;

#[allow(clippy::too_many_lines, reason = "the routes of one stand-in agent")]
fn fake_agent(state: &AppState) -> Arc<Agent> {
	let agent = Arc::new(Agent::default());
	let request = |body: &Bytes| -> Value { serde_json::from_slice(body).unwrap() };
	let app = Router::new()
		.route(
			"/v1/health",
			get(|State(a): A| async move {
				let features = if a.old.load(Ordering::SeqCst) {
					vec![]
				} else {
					vec![proto::bundle::FEATURE_BUNDLE]
				};
				axum::Json(
					json!({ "version": "9.9.9", "podman_version": "5", "features": features }),
				)
			}),
		)
		.route(
			"/v1/containers/{id}/{verb}",
			post(
				|State(a): A, Path((id, verb)): Path<(String, String)>| async move {
					a.log(format!("{verb} {id}"));
					StatusCode::NO_CONTENT
				},
			),
		)
		.route(
			"/v1/volume-backups/dump",
			post(move |State(a): A, body: Bytes| async move {
				let req = request(&body);
				let volume = req["volume"].as_str().unwrap().to_owned();
				a.log(format!("dump {volume}"));
				if a.fail_dump.load(Ordering::SeqCst) {
					return ndjson(&[
						json!({ "type": "failed", "message": "reading the volume: boom" }),
					]);
				}
				let raw = a
					.volumes
					.lock()
					.unwrap()
					.get(&volume)
					.cloned()
					.unwrap_or_default();
				let path = a.store(&format!("/agent/backups/{}.tar.gz", req["backup_id"]), &raw);
				ndjson(&[json!({ "type": "volume_dumped", "path": path, "size": 1,
					"sha256": "", "entries": 1, "raw_bytes": 1 })])
			}),
		)
		.route(
			"/v1/backups/dump",
			post(move |State(a): A, body: Bytes| async move {
				let req = request(&body);
				let container = req["container"].as_str().unwrap().to_owned();
				a.log(format!("dump {container}"));
				let raw = a
					.databases
					.lock()
					.unwrap()
					.get(&container)
					.cloned()
					.unwrap_or_default();
				let path = a.store(&format!("/agent/backups/{}.gz", req["backup_id"]), &raw);
				ndjson(&[json!({ "type": "dump_written", "path": path, "size": 1,
					"sha256": "", "encrypted": false })])
			}),
		)
		.route(
			"/v1/bundle/measure",
			post(move |State(a): A, body: Bytes| async move {
				axum::Json(a.measure(request(&body)["path"].as_str().unwrap()))
			}),
		)
		.route(
			"/v1/bundle/file",
			get(
				|State(a): A, Query(q): Query<HashMap<String, String>>| async move {
					a.files.lock().unwrap()[&q["path"]].clone()
				},
			)
			.put(
				|State(a): A, Query(q): Query<HashMap<String, String>>, body: Body| async move {
					let Ok(bytes) = axum::body::to_bytes(body, usize::MAX).await else {
						return StatusCode::UNPROCESSABLE_ENTITY.into_response();
					};
					let path = format!("/agent/backups/bundle-{}", q["name"]);
					a.log(format!("put {path}"));
					a.files.lock().unwrap().insert(path.clone(), bytes.to_vec());
					axum::Json(a.measure(&path)).into_response()
				},
			)
			.delete(
				|State(a): A, Query(q): Query<HashMap<String, String>>| async move {
					a.files.lock().unwrap().remove(&q["path"]);
					StatusCode::NO_CONTENT
				},
			),
		)
		.route(
			"/v1/bundle/restore-volume",
			post(move |State(a): A, body: Bytes| async move {
				let req = request(&body);
				let volume = req["volume"].as_str().unwrap().to_owned();
				a.log(format!("restore-volume {volume}"));
				let raw = inflate(&a.files.lock().unwrap()[req["path"].as_str().unwrap()]);
				a.volumes.lock().unwrap().insert(volume, raw);
				ndjson(&[json!({ "type": "done" })])
			}),
		)
		.route(
			"/v1/bundle/restore-database",
			post(move |State(a): A, body: Bytes| async move {
				let req = request(&body);
				let container = req["container"].as_str().unwrap().to_owned();
				a.log(format!("restore-database {container}"));
				if a.fail_database_restore.load(Ordering::SeqCst) {
					return ndjson(&[json!({ "type": "failed", "message": "psql: boom" })]);
				}
				let raw = inflate(&a.files.lock().unwrap()[req["path"].as_str().unwrap()]);
				a.databases.lock().unwrap().insert(container, raw);
				ndjson(&[json!({ "type": "done" })])
			}),
		)
		.with_state(agent.clone());
	let listener = tokio::net::UnixListener::bind(&state.config.local_agent_socket).unwrap();
	tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	agent
}

struct World {
	app: Router,
	db: PgPool,
	agent: Arc<Agent>,
	token: String,
	team: i64,
	project: i64,
}

const TOML: &str = r#"version = 1

[projects.shop]
name = "shop"

[projects.shop.environments.production]
name = "production"

[projects.shop.environments.production.apps.web]
server = "local"
slug = "shopweb"
image = "docker.io/library/nginx:1.29"
port = 80
volumes = ["/data"]
domains = ["shop.example.com"]

[projects.shop.environments.production.apps.web.env]
TOKEN = "${secret:production/web/TOKEN}"

[projects.shop.environments.production.databases.main]
server = "local"
engine = "postgres"
"#;

impl World {
	async fn new(db: PgPool) -> Self {
		let state = state(db.clone());
		let agent = fake_agent(&state);
		let app = crate::routes::routes(state).await.unwrap();
		let (token, team) = user_with_team(&app, "alice").await;
		server_id(&db, team).await;
		// Stands in for the provision job: a new database runs.
		let pool = db.clone();
		tokio::spawn(async move {
			while !pool.is_closed() {
				let _ = sqlx::query(
					"UPDATE databases SET status = 'running', container_id = 'ctr-' || name
					WHERE status = 'pending'",
				)
				.execute(&pool)
				.await;
				tokio::time::sleep(std::time::Duration::from_millis(20)).await;
			}
		});
		let mut world = Self {
			app,
			db,
			agent,
			token,
			team,
			project: 0,
		};
		let (s, project) = world
			.call(
				"POST",
				"/projects",
				Some(json!({ "name": "shop", "slug": "shop" })),
			)
			.await;
		assert!(s.is_success(), "{s} {project}");
		world.project = project["id"].as_i64().unwrap();
		let (s, applied) = world
			.call(
				"POST",
				&format!("/projects/{}/apply", world.project),
				Some(json!({ "file": TOML, "secrets": { "production/web/TOKEN": SECRET } })),
			)
			.await;
		assert_eq!(s, StatusCode::OK, "{applied}");
		world
			.until("SELECT COUNT(*) FROM databases WHERE status = 'running'", 1)
			.await;
		let volume = world.volume().await;
		world
			.agent
			.volumes
			.lock()
			.unwrap()
			.insert(volume, FILE.into());
		world
			.agent
			.databases
			.lock()
			.unwrap()
			.insert("ctr-main".to_owned(), ROWS.into());
		world
	}

	async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
		let uri = format!("/api/v1/teams/{}{path}", self.team);
		call(&self.app, method, &uri, Some(&self.token), body).await
	}

	async fn until(&self, sql: &'static str, want: i64) {
		for _ in 0..500 {
			let n: i64 = sqlx::query_scalar(sql).fetch_one(&self.db).await.unwrap();
			if n == want {
				return;
			}
			tokio::time::sleep(std::time::Duration::from_millis(20)).await;
		}
		panic!("{sql} never became {want}");
	}

	async fn volume(&self) -> String {
		sqlx::query_scalar("SELECT name FROM volumes")
			.fetch_one(&self.db)
			.await
			.unwrap()
	}

	async fn send(&self, request: Request<Body>) -> (StatusCode, Vec<u8>) {
		let resp = self.app.clone().oneshot(request).await.unwrap();
		let status = resp.status();
		let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
			.await
			.unwrap();
		(status, bytes.to_vec())
	}

	async fn export(&self, token: &str, stop: bool) -> (StatusCode, Vec<u8>) {
		let uri = format!(
			"/api/v1/teams/{}/projects/{}/bundle-export",
			self.team, self.project
		);
		let request = Request::builder()
			.method(Method::POST)
			.uri(uri)
			.header(header::AUTHORIZATION, format!("Bearer {token}"))
			.header(header::CONTENT_TYPE, "application/json")
			.body(Body::from(
				json!({ "passphrase": PASSPHRASE, "stop": stop }).to_string(),
			))
			.unwrap();
		self.send(request).await
	}

	async fn bundle(&self) -> Vec<u8> {
		let (s, bytes) = self.export(&self.token, false).await;
		assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));
		bytes
	}

	/// `plan` or `apply`, with the server mapping and passphrase given.
	async fn import(&self, what: &str, bundle: Vec<u8>, passphrase: &str) -> (StatusCode, String) {
		let choices = base64::engine::general_purpose::STANDARD.encode(
			json!({ "passphrase": passphrase, "servers": { "local": "local" } }).to_string(),
		);
		let request = Request::builder()
			.method(Method::POST)
			.uri(format!("/api/v1/teams/{}/bundles/{what}", self.team))
			.header(header::AUTHORIZATION, format!("Bearer {}", self.token))
			.header("x-podkit-bundle", choices)
			.body(Body::from(bundle))
			.unwrap();
		let (s, bytes) = self.send(request).await;
		(s, String::from_utf8_lossy(&bytes).into_owned())
	}

	/// Deletes the project and forgets the data, as a move to another podkit would.
	async fn delete_project(&self) {
		let (s, body) = self
			.call(
				"POST",
				&format!("/projects/{}/apply?prune=true", self.project),
				Some(json!({ "file": "version = 1\n[projects.shop]\nname = \"shop\"\n[projects.shop.environments.production]\nname = \"production\"\n" })),
			)
			.await;
		assert_eq!(s, StatusCode::OK, "{body}");
		for sql in [
			"DELETE FROM databases",
			"DELETE FROM volumes",
			"DELETE FROM jobs",
		] {
			sqlx::query(sql).execute(&self.db).await.unwrap();
		}
		let (s, body) = self
			.call("DELETE", &format!("/projects/{}", self.project), None)
			.await;
		assert!(s.is_success(), "{s} {body}");
		self.agent.volumes.lock().unwrap().clear();
		self.agent.databases.lock().unwrap().clear();
	}

	async fn projects(&self) -> i64 {
		sqlx::query_scalar("SELECT COUNT(*) FROM projects")
			.fetch_one(&self.db)
			.await
			.unwrap()
	}

	fn restored(&self) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
		(
			self.agent
				.volumes
				.lock()
				.unwrap()
				.values()
				.cloned()
				.collect(),
			self.agent
				.databases
				.lock()
				.unwrap()
				.values()
				.cloned()
				.collect(),
		)
	}

	fn staged(&self) -> usize {
		self.agent.files.lock().unwrap().len()
	}

	/// Staged files are removed in the background.
	async fn nothing_staged(&self) {
		for _ in 0..200 {
			if self.staged() == 0 {
				return;
			}
			tokio::time::sleep(std::time::Duration::from_millis(20)).await;
		}
		panic!("{} files are still staged", self.staged());
	}
}

fn open(bundle: &[u8]) -> Vec<u8> {
	let identity = age::scrypt::Identity::new(SecretString::from(PASSPHRASE.to_owned()));
	let mut out = Vec::new();
	age::Decryptor::new(bundle)
		.unwrap()
		.decrypt(std::iter::once(&identity as &dyn age::Identity))
		.unwrap()
		.read_to_end(&mut out)
		.unwrap();
	out
}

fn seal(plain: &[u8]) -> Vec<u8> {
	let mut out = Vec::new();
	let mut writer = Seal::Passphrase(SecretString::from(PASSPHRASE.to_owned()))
		.wrap(&mut out)
		.unwrap();
	writer.write_all(plain).unwrap();
	writer.finish().unwrap();
	out
}

fn contains(haystack: &[u8], needle: &str) -> bool {
	haystack
		.windows(needle.len())
		.any(|w| w == needle.as_bytes())
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn bundle_round_trip_restores_config_and_data_and_a_second_run_does_nothing(db: PgPool) {
	let w = World::new(db).await;
	let bundle = w.bundle().await;
	for hidden in [SECRET, FILE, ROWS, "shop.example.com"] {
		assert!(
			!contains(&bundle, hidden),
			"{hidden} is readable without the key"
		);
	}
	let plain = open(&bundle);
	assert!(contains(&plain, SECRET));
	w.nothing_staged().await;
	w.delete_project().await;

	let (s, plan) = w.import("plan", bundle.clone(), PASSPHRASE).await;
	assert_eq!(s, StatusCode::OK, "{plan}");
	let plan: Value = serde_json::from_str(&plan).unwrap();
	assert_eq!(plan["state"], "new");
	assert_eq!(plan["issues"], json!([]), "{plan}");
	assert_eq!(plan["data"].as_array().unwrap().len(), 2, "{plan}");
	assert_eq!(w.projects().await, 0, "a plan changes nothing");
	assert_eq!(w.staged(), 0, "a plan stages nothing");

	let (s, lines) = w.import("apply", bundle.clone(), PASSPHRASE).await;
	assert_eq!(s, StatusCode::OK, "{lines}");
	assert!(lines.trim_end().ends_with(r#"{"type":"done"}"#), "{lines}");
	let (volumes, databases) = w.restored();
	assert_eq!(volumes, [FILE.as_bytes()]);
	assert_eq!(databases, [ROWS.as_bytes()]);
	w.nothing_staged().await;
	let new: i64 = sqlx::query_scalar("SELECT id FROM projects")
		.fetch_one(&w.db)
		.await
		.unwrap();
	let again = World {
		project: new,
		app: w.app.clone(),
		db: w.db.clone(),
		agent: w.agent.clone(),
		token: w.token.clone(),
		team: w.team,
	};
	let reopened = open(&again.bundle().await);
	assert!(contains(&reopened, SECRET), "the variable arrived");
	assert!(
		contains(&reopened, "shop.example.com"),
		"the domain arrived"
	);

	// Data written since is not written over.
	for value in w.agent.databases.lock().unwrap().values_mut() {
		*value = b"newer".to_vec();
	}
	let restores = w.agent.calls_with("restore-").len();
	let (s, lines) = w.import("apply", bundle, PASSPHRASE).await;
	assert_eq!(s, StatusCode::OK, "{lines}");
	assert!(lines.contains("already imported"), "{lines}");
	assert_eq!(w.agent.calls_with("restore-").len(), restores);
	assert_eq!(w.restored().1, [b"newer".to_vec()]);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn bundle_import_that_fails_half_way_is_finished_by_running_it_again(db: PgPool) {
	let w = World::new(db).await;
	let bundle = w.bundle().await;
	w.delete_project().await;

	w.agent.fail_database_restore.store(true, Ordering::SeqCst);
	// The volume comes first, so it is in place when the database fails.
	let (s, lines) = w.import("apply", bundle.clone(), PASSPHRASE).await;
	assert_eq!(s, StatusCode::OK, "{lines}");
	assert!(lines.contains("psql: boom"), "{lines}");
	assert_eq!(w.agent.calls_with("restore-volume").len(), 1);

	w.agent.fail_database_restore.store(false, Ordering::SeqCst);
	let (s, lines) = w.import("apply", bundle, PASSPHRASE).await;
	assert_eq!(s, StatusCode::OK, "{lines}");
	assert!(lines.trim_end().ends_with(r#"{"type":"done"}"#), "{lines}");
	assert_eq!(
		w.agent.calls_with("restore-volume").len(),
		1,
		"not written again"
	);
	assert_eq!(w.restored().1, [ROWS.as_bytes()]);
	assert_eq!(w.projects().await, 1, "not duplicated");
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn bundle_with_a_wrong_passphrase_or_a_changed_file_creates_nothing(db: PgPool) {
	let w = World::new(db).await;
	let bundle = w.bundle().await;
	w.delete_project().await;

	let (s, body) = w
		.import("apply", bundle.clone(), "not the passphrase")
		.await;
	assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
	assert!(body.contains("wrong passphrase"), "{body}");

	// One byte of the last data file, with the bundle sealed again around it.
	let mut plain = open(&bundle);
	let end = plain.iter().rposition(|&b| b != 0).unwrap();
	plain[end] ^= 1;
	let (s, body) = w.import("apply", seal(&plain), PASSPHRASE).await;
	assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
	assert!(body.contains("does not match its checksum"), "{body}");

	let cut = bundle[..bundle.len() - 40].to_vec();
	let (s, body) = w.import("apply", cut, PASSPHRASE).await;
	assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");

	assert_eq!(w.projects().await, 0);
	assert!(w.agent.calls_with("restore-").is_empty());
	w.nothing_staged().await;
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn bundle_import_refuses_a_project_with_other_content_and_an_unmapped_server(db: PgPool) {
	let w = World::new(db).await;
	let bundle = w.bundle().await;

	let (s, body) = w.import("apply", bundle.clone(), PASSPHRASE).await;
	assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
	assert!(
		body.contains("already exists here with other content"),
		"{body}"
	);

	let choices = base64::engine::general_purpose::STANDARD
		.encode(json!({ "passphrase": PASSPHRASE }).to_string());
	let request = Request::builder()
		.method(Method::POST)
		.uri(format!("/api/v1/teams/{}/bundles/plan", w.team))
		.header(header::AUTHORIZATION, format!("Bearer {}", w.token))
		.header("x-podkit-bundle", choices)
		.body(Body::from(bundle))
		.unwrap();
	let (_, plan) = w.send(request).await;
	let plan = String::from_utf8(plan).unwrap();
	assert!(plan.contains("--map-server local="), "{plan}");
	assert!(w.agent.calls_with("put ").is_empty());
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn bundle_import_leaves_a_host_name_another_project_serves(db: PgPool) {
	let w = World::new(db).await;
	let bundle = w.bundle().await;
	w.delete_project().await;
	let (_, other) = w
		.call(
			"POST",
			"/projects",
			Some(json!({ "name": "other", "slug": "other" })),
		)
		.await;
	let file = TOML
		.replace("projects.shop", "projects.other")
		.replace("shopweb", "otherweb")
		.replace("name = \"shop\"", "name = \"other\"");
	let (s, body) = w
		.call(
			"POST",
			&format!("/projects/{}/apply", other["id"]),
			Some(json!({ "file": file, "secrets": { "production/web/TOKEN": "x" } })),
		)
		.await;
	assert_eq!(s, StatusCode::OK, "{body}");

	let (s, plan) = w.import("plan", bundle, PASSPHRASE).await;
	assert_eq!(s, StatusCode::OK, "{plan}");
	let plan: Value = serde_json::from_str(&plan).unwrap();
	assert!(
		plan["left_out"]
			.as_array()
			.unwrap()
			.iter()
			.any(|n| n["what"] == "domain" && n["name"] == "shop.example.com"),
		"{plan}"
	);
	assert!(
		!plan["changes"].to_string().contains("shop.example.com"),
		"{plan}"
	);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn bundle_export_starts_what_it_stopped_when_a_read_fails(db: PgPool) {
	let w = World::new(db).await;
	sqlx::query(
		"INSERT INTO deployments (id, application_id, status, container_id)
		SELECT 1, id, 'running', 'ctr-web' FROM applications",
	)
	.execute(&w.db)
	.await
	.unwrap();
	w.agent.fail_dump.store(true, Ordering::SeqCst);

	let (s, body) = w.export(&w.token, true).await;

	assert_eq!(
		s,
		StatusCode::CONFLICT,
		"{}",
		String::from_utf8_lossy(&body)
	);
	let calls = w.agent.calls.lock().unwrap().clone();
	let order: Vec<&str> = calls.iter().map(|c| c.split(' ').next().unwrap()).collect();
	assert_eq!(order.first(), Some(&"stop"), "{calls:?}");
	assert_eq!(order.last(), Some(&"start"), "{calls:?}");
	w.nothing_staged().await;
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn bundle_export_needs_a_token_that_may_reveal_secrets_and_a_new_enough_agent(db: PgPool) {
	let w = World::new(db).await;
	let (s, made) = w
		.call(
			"POST",
			"/api-tokens",
			Some(json!({ "name": "ci", "scopes": ["read"] })),
		)
		.await;
	assert!(s.is_success(), "{s} {made}");
	let token = crate::tests::api_tokens::secret(&made).to_owned();
	let (s, body) = w.export(&token, false).await;
	assert_eq!(
		s,
		StatusCode::FORBIDDEN,
		"{}",
		String::from_utf8_lossy(&body)
	);
	assert!(contains(&body, "read:sensitive"));

	w.agent.old.store(true, Ordering::SeqCst);
	let (s, body) = w.export(&w.token, false).await;
	assert_eq!(s, StatusCode::CONFLICT);
	assert!(contains(
		&body,
		"the agent of local (version 9.9.9) is too old"
	));
	assert!(w.agent.calls_with("dump").is_empty());
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn bundle_export_needs_the_right_to_reveal_and_both_sides_are_audited(db: PgPool) {
	let w = World::new(db).await;
	let bundle = w.bundle().await;
	w.delete_project().await;
	let (s, lines) = w.import("apply", bundle, PASSPHRASE).await;
	assert_eq!(s, StatusCode::OK, "{lines}");
	let audited: Vec<String> = sqlx::query_scalar(
		"SELECT action FROM audit_events WHERE action LIKE 'bundle.%' ORDER BY action",
	)
	.fetch_all(&w.db)
	.await
	.unwrap();
	assert_eq!(audited, ["bundle.export", "bundle.import"]);

	let role = crate::tests::member_role(&w.db, w.team, "alice").await;
	crate::tests::revoke_permission(&w.db, role, "update", "env_var").await;
	let project: i64 = sqlx::query_scalar("SELECT id FROM projects")
		.fetch_one(&w.db)
		.await
		.unwrap();
	let w = World { project, ..w };
	let (s, body) = w.export(&w.token, false).await;
	assert_eq!(
		s,
		StatusCode::FORBIDDEN,
		"{}",
		String::from_utf8_lossy(&body)
	);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn bundle_import_does_not_restore_over_a_project_that_ran_since_it_stopped(db: PgPool) {
	let w = World::new(db).await;
	let bundle = w.bundle().await;
	w.delete_project().await;
	w.agent.fail_database_restore.store(true, Ordering::SeqCst);
	let (_, lines) = w.import("apply", bundle.clone(), PASSPHRASE).await;
	assert!(lines.contains("psql: boom"), "{lines}");

	sqlx::query(
		"INSERT INTO deployments (id, application_id, status)
		SELECT 1, id, 'running' FROM applications",
	)
	.execute(&w.db)
	.await
	.unwrap();
	w.agent.fail_database_restore.store(false, Ordering::SeqCst);
	let restores = w.agent.calls_with("restore-").len();
	let (s, body) = w.import("apply", bundle, PASSPHRASE).await;

	assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
	assert!(body.contains("has been deployed since"), "{body}");
	assert_eq!(w.agent.calls_with("restore-").len(), restores);
}

// ----- hostile input, read straight from the format

fn manifest(data: &[u8]) -> Manifest {
	Manifest {
		format: format::FORMAT.to_owned(),
		version: format::VERSION,
		bundle_id: "b".to_owned(),
		project: "shop".to_owned(),
		toml: Entry::of(b"t"),
		secrets: Entry::of(b""),
		data: vec![Data {
			what: DataRef::Database {
				environment: "production".to_owned(),
				name: "main".to_owned(),
			},
			size: data.len() as u64,
			sha256: Entry::of(data).sha256,
			raw_bytes: 1,
		}],
		left_out: Vec::new(),
		warnings: Vec::new(),
	}
}

fn tar_of(manifest: &Manifest, rest: &[(&str, &[u8])]) -> Vec<u8> {
	let mut out = Vec::new();
	let json = serde_json::to_vec(manifest).unwrap();
	for (name, bytes) in std::iter::once(("bundle.json", &json[..])).chain(rest.iter().copied()) {
		format::append(&mut out, name, bytes.len() as u64, bytes).unwrap();
	}
	format::end(&mut out).unwrap();
	out
}

fn read(tar: &[u8]) -> Result<(), String> {
	let sealed = seal(tar);
	let key = Key::Passphrase(SecretString::from(PASSPHRASE.to_owned()));
	let mut reader = Reader::open(&*sealed, &key).map_err(|e| e.to_string())?;
	let head = reader.head().map_err(|e| e.to_string())?;
	for (i, data) in head.manifest.data.iter().enumerate() {
		reader
			.entry(&format!("data/{i}"), (data.size, &data.sha256), |_| {
				Ok::<_, format::BundleError>(())
			})
			.map_err(|e| e.to_string())?;
	}
	reader.finish().map_err(|e| e.to_string())
}

#[test]
fn bundle_reader_refuses_what_its_manifest_does_not_say() {
	let good = manifest(b"dump");
	let files: [(&str, &[u8]); 3] = [
		("podkit.toml", b"t"),
		("secrets.toml", b""),
		("data/0", b"dump"),
	];
	read(&tar_of(&good, &files)).unwrap();

	let refused = |tar: Vec<u8>, why: &str| {
		let got = read(&tar).unwrap_err();
		assert!(got.contains(why), "{why}: {got}");
	};
	let swap = |name: &'static str| [files[0], files[1], (name, &b"dump"[..])];
	// Written by hand: the tar library will not write such a name.
	let mut climbing = tar_of(&good, &swap("data/0"));
	let at = climbing.windows(6).position(|w| w == b"data/0").unwrap();
	climbing[at..at + 16].copy_from_slice(b"../../etc/passwd");
	refused(climbing, "another entry");
	refused(tar_of(&good, &swap("data/1")), "another entry");
	refused(tar_of(&good, &files[..2]), "is missing");
	refused(
		tar_of(&good, &[files[0], files[1], files[2], files[2]]),
		"more than its manifest lists",
	);
	refused(
		tar_of(
			&good,
			&[files[0], files[1], ("data/0", b"longer than declared")],
		),
		"larger than a bundle may hold",
	);

	// A symlink where the file should be.
	let mut link = tar_of(&good, &files[..2]);
	link.truncate(link.len() - 1024);
	let mut header = tar::Header::new_gnu();
	header.set_path("data/0").unwrap();
	header.set_entry_type(tar::EntryType::Symlink);
	header.set_link_name("/etc/passwd").unwrap();
	header.set_size(4);
	header.set_cksum();
	link.extend_from_slice(header.as_bytes());
	link.extend_from_slice(&[0; 1536]);
	refused(link, "not a regular file");

	let mut twice = good.clone();
	twice.data.push(twice.data[0].clone());
	refused(tar_of(&twice, &files), "listed twice");

	let mut huge = good.clone();
	huge.data[0].size = u64::MAX;
	refused(tar_of(&huge, &files), "larger than podkit backs up");

	let mut newer = good;
	newer.version = 2;
	refused(tar_of(&newer, &files), "bundle version 2");
}
