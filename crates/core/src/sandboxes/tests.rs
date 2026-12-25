//! `cargo test -p podkit-core --lib -- sandboxes`. The agent is a fake that records what it was
//! asked and plays what a test tells it to.

mod network;

use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{choose_runtime, sweeper};
use crate::secret_providers::tests::{VALUE, fake_vault};
use crate::state::AppState;
use crate::tests::{
	call, db_test, join_by_invite, revoke_permission, server_id, signup, state, user_with_team,
};

#[derive(Default)]
struct Agent {
	/// `("create", spec)`, `("delete", name)`, `("exec", request)`.
	asked: Mutex<Vec<(&'static str, Value)>>,
	features: Mutex<Vec<String>>,
	/// What the next commands answer.
	exec: Mutex<Value>,
	/// Whether the next create fails, with this reason.
	refuses: Mutex<Option<String>>,
	/// Whether it answers removals at all.
	unreachable: Mutex<bool>,
	containers: Mutex<Vec<String>>,
	/// The control plane that made each, by container name.
	owners: Mutex<std::collections::BTreeMap<String, String>>,
}

impl Agent {
	fn asked(&self, what: &str) -> Vec<Value> {
		self.asked
			.lock()
			.unwrap()
			.iter()
			.filter(|(w, _)| *w == what)
			.map(|(_, v)| v.clone())
			.collect()
	}

	fn record(&self, what: &'static str, value: Value) {
		self.asked.lock().unwrap().push((what, value));
	}
}

#[allow(
	clippy::too_many_lines,
	reason = "one stub agent, one route after another"
)]
fn serve_agent(state: &AppState) -> Arc<Agent> {
	let agent = Arc::new(Agent::default());
	agent
		.features
		.lock()
		.unwrap()
		.extend([proto::FEATURE_SANDBOXES, proto::FEATURE_SANDBOX_ALLOWLIST].map(str::to_owned));
	*agent.exec.lock().unwrap() = json!({
		"stdout": "", "stderr": "", "exit_code": 0, "timed_out": false, "truncated": false
	});
	let app = Router::new()
		.route(
			"/v1/health",
			get(|State(a): State<Arc<Agent>>| async move {
				Json(json!({
					"version": "0.1.9", "podman_version": "6",
					"features": *a.features.lock().unwrap(),
					"runtimes": ["crun", "runc"], "default_runtime": "crun",
				}))
			}),
		)
		.route(
			"/v1/sandboxes",
			post(|State(a): State<Arc<Agent>>, body: Bytes| async move {
				let spec: Value = serde_json::from_slice(&body).unwrap();
				if let Some(why) = a.refuses.lock().unwrap().clone() {
					return (
						StatusCode::INTERNAL_SERVER_ERROR,
						Json(json!({ "error": why })),
					)
						.into_response();
				}
				let name = spec["name"].as_str().unwrap().to_owned();
				let owner = spec["owner"].as_str().unwrap().to_owned();
				a.owners.lock().unwrap().insert(name.clone(), owner);
				a.containers.lock().unwrap().push(name);
				a.record("create", spec);
				StatusCode::NO_CONTENT.into_response()
			}),
		)
		.route(
			"/v1/sandboxes/{name}",
			get(
				|State(a): State<Arc<Agent>>, Path(name): Path<String>| async move {
					let running = a.containers.lock().unwrap().contains(&name);
					Json(json!({ "running": running }))
				},
			)
			.delete(
				|State(a): State<Arc<Agent>>, Path(name): Path<String>| async move {
					if *a.unreachable.lock().unwrap() {
						return StatusCode::BAD_GATEWAY;
					}
					a.containers.lock().unwrap().retain(|c| *c != name);
					a.record("delete", json!(name));
					StatusCode::NO_CONTENT
				},
			),
		)
		.route(
			"/v1/sandboxes/{name}/exec",
			post(
				|State(a): State<Arc<Agent>>, Json(request): Json<Value>| async move {
					a.record("exec", request);
					Json(a.exec.lock().unwrap().clone())
				},
			),
		)
		.route(
			"/v1/sandboxes/{name}/file",
			get(|| async { "content" }).put(|| async { StatusCode::NO_CONTENT }),
		)
		.route(
			"/v1/sandbox-owners/{owner}",
			get(
				|State(a): State<Arc<Agent>>, Path(owner): Path<String>| async move {
					let owners = a.owners.lock().unwrap();
					let list: Vec<String> = a
						.containers
						.lock()
						.unwrap()
						.iter()
						.filter(|name| owners.get(*name) == Some(&owner))
						.cloned()
						.collect();
					Json(list)
				},
			),
		)
		.route(
			"/v1/sandboxes/{name}/network",
			get(|| async {
				Json(json!({ "blocked": 3, "recent": [
					{ "host": "registry.npmjs.org", "port": 443, "reason": "not on the allow list" }
				] }))
			})
			.put(
				|State(a): State<Arc<Agent>>, Json(body): Json<Value>| async move {
					a.record("allow", body);
					StatusCode::NO_CONTENT
				},
			),
		)
		.route(
			"/v1/sandboxes/{name}/exec/stream",
			get(
				|State(a): State<Arc<Agent>>, ws: axum::extract::WebSocketUpgrade| async move {
					ws.on_upgrade(move |mut socket| async move {
						use axum::extract::ws::Message;
						let Some(Ok(Message::Text(command))) = socket.recv().await else {
							return;
						};
						a.record("stream", serde_json::from_str(command.as_str()).unwrap());
						let played = a.exec.lock().unwrap().clone();
						for chunk in played["chunks"].as_array().into_iter().flatten() {
							let mut bytes = vec![1];
							bytes.extend(chunk.as_str().unwrap().as_bytes());
							let _ = socket.send(Message::Binary(bytes.into())).await;
						}
						// A command that runs on until its caller closes.
						if played["runs"] == true {
							while let Some(Ok(_)) = socket.recv().await {}
							return;
						}
						let end = json!({ "exit_code": 3, "timed_out": false, "truncated": false });
						let _ = socket.send(Message::Text(end.to_string().into())).await;
					})
				},
			),
		)
		.with_state(agent.clone());
	let listener = tokio::net::UnixListener::bind(&state.config.local_agent_socket).unwrap();
	tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	agent
}

struct Fx {
	db: PgPool,
	state: AppState,
	app: Router,
	agent: Arc<Agent>,
	/// The instance administrator, Owner of `team`.
	token: String,
	team: i64,
}

impl Fx {
	async fn new(db: PgPool) -> Self {
		let state = state(db.clone());
		let agent = serve_agent(&state);
		let app = crate::routes::routes(state.clone()).await.unwrap();
		let (token, team) = user_with_team(&app, "alice").await;
		server_id(&db, team).await;
		Self {
			db,
			state,
			app,
			agent,
			token,
			team,
		}
	}

	async fn call(
		&self,
		token: &str,
		method: &str,
		rest: &str,
		body: Option<Value>,
	) -> (StatusCode, Value) {
		let uri = format!("/api/v1/teams/{}/sandboxes{rest}", self.team);
		call(&self.app, method, &uri, Some(token), body).await
	}

	async fn send(&self, method: &str, rest: &str, body: Option<Value>) -> (StatusCode, Value) {
		self.call(&self.token, method, rest, body).await
	}

	async fn create(&self, body: Value) -> i64 {
		let (s, made) = self.send("POST", "", Some(body)).await;
		assert_eq!(s, StatusCode::CREATED, "{made}");
		made["id"].as_i64().unwrap()
	}

	async fn status(&self, id: i64) -> Value {
		let (s, body) = self.send("GET", &format!("/{id}"), None).await;
		assert_eq!(s, StatusCode::OK, "{body}");
		body["status"].clone()
	}

	async fn api_token(&self, scopes: &[&str]) -> String {
		let (s, body) = call(
			&self.app,
			"POST",
			&format!("/api/v1/teams/{}/api-tokens", self.team),
			Some(&self.token),
			Some(json!({ "name": scopes.join("-"), "scopes": scopes })),
		)
		.await;
		assert!(s.is_success(), "{body}");
		body["secret"].as_str().unwrap().to_owned()
	}

	async fn quota(&self, kind: &str, limit: i64) {
		sqlx::query(
			"INSERT INTO team_quotas (team_id, kind, hard_limit, source) VALUES ($1, $2, $3, 'admin')
			ON CONFLICT (team_id, kind) DO UPDATE SET hard_limit = $3",
		)
		.bind(self.team)
		.bind(kind)
		.bind(limit)
		.execute(&self.db)
		.await
		.unwrap();
	}

	async fn audited(&self, action: &str) -> Vec<Value> {
		sqlx::query_scalar("SELECT diff FROM audit_events WHERE action = $1 ORDER BY id")
			.bind(action)
			.fetch_all(&self.db)
			.await
			.unwrap()
	}
}

fn alpine() -> Value {
	json!({ "template": "alpine" })
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_sandbox_is_created_locked_down_and_with_the_defaults(db: PgPool) {
	let f = Fx::new(db).await;
	let id = f.create(alpine()).await;
	assert_eq!(f.status(id).await, "running");
	let spec = f.agent.asked("create").remove(0);
	assert_eq!(spec["name"], format!("podkit-sbx-{id}"));
	assert_eq!(spec["network"], "none");
	assert_eq!(spec["runtime"], "crun");
	assert_eq!(spec["memory_bytes"], 512 << 20);
	assert_eq!(spec["cpu_cores"], 0.5);
	assert_eq!(spec["pids_limit"], 256);
	assert_eq!(spec["lifetime_s"], 3600);
	assert!(spec.get("egress").is_none(), "{spec}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_quota_refuses_at_the_limit_and_frees_when_a_sandbox_ends(db: PgPool) {
	let f = Fx::new(db).await;
	f.quota("sandboxes", 1).await;
	let first = f.create(alpine()).await;
	let (s, body) = f.send("POST", "", Some(alpine())).await;
	assert_eq!(s, StatusCode::PAYMENT_REQUIRED, "{body}");
	assert!(
		body["error"]
			.as_str()
			.unwrap()
			.starts_with("Sandboxes limit reached"),
		"{body}"
	);
	let (s, body) = f.send("POST", &format!("/{first}/kill"), None).await;
	assert_eq!(s, StatusCode::OK, "{body}");
	assert_eq!(body["status"], "killed");
	f.create(alpine()).await;

	// CPU and memory of a live sandbox are reserved like an application's.
	f.quota("sandboxes", 5).await;
	f.quota("memory_mb", 1000).await;
	let (s, body) = f.send("POST", "", Some(alpine())).await;
	assert_eq!(s, StatusCode::PAYMENT_REQUIRED, "{body}");
	assert!(
		body["error"].as_str().unwrap().starts_with("Memory"),
		"{body}"
	);
	f.quota("memory_mb", 100_000).await;
	f.quota("cpu_millis", 900).await;
	let (s, body) = f.send("POST", "", Some(alpine())).await;
	assert_eq!(s, StatusCode::PAYMENT_REQUIRED, "{body}");
	assert!(body["error"].as_str().unwrap().starts_with("CPU"), "{body}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_class_the_server_lacks_or_the_team_may_not_use_is_refused(db: PgPool) {
	let f = Fx::new(db).await;
	let (s, body) = f
		.send(
			"POST",
			"",
			Some(json!({ "template": "alpine", "runtime": "runsc" })),
		)
		.await;
	assert_eq!(s, StatusCode::CONFLICT, "{body}");
	assert_eq!(
		body["error"],
		"server local does not have the runsc runtime class"
	);

	let (s, body) = f
		.send(
			"PUT",
			"/runtimes",
			Some(json!({ "runtimes": ["runsc", "runc"] })),
		)
		.await;
	assert_eq!(s, StatusCode::OK, "{body}");
	let (s, body) = f
		.send(
			"POST",
			"",
			Some(json!({ "template": "alpine", "runtime": "crun" })),
		)
		.await;
	assert_eq!(s, StatusCode::CONFLICT, "{body}");
	assert_eq!(
		body["error"],
		"this team may not use the crun runtime class"
	);
	// With no class asked for, one the team may use and the server has.
	f.create(alpine()).await;
	assert_eq!(f.agent.asked("create")[0]["runtime"], "runc");
}

#[test]
fn krun_is_never_offered() {
	let health: proto::Health = serde_json::from_value(json!({
		"version": "1", "podman_version": "6",
		"runtimes": ["krun"], "default_runtime": "krun"
	}))
	.unwrap();
	assert_eq!(
		choose_runtime("edge", Some("krun"), &health, None),
		Err("a sandbox cannot use krun: it has no exec".to_owned())
	);
	assert_eq!(
		choose_runtime("edge", None, &health, None),
		Err("server edge has no runtime class this team's sandboxes can use".to_owned())
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn an_old_agent_is_refused_by_name_and_version(db: PgPool) {
	let f = Fx::new(db).await;
	f.agent.features.lock().unwrap().clear();
	let (s, body) = f.send("POST", "", Some(alpine())).await;
	assert_eq!(s, StatusCode::CONFLICT, "{body}");
	assert_eq!(
		body["error"],
		"the agent on server local (version 0.1.9) is too old for sandboxes: update podkit-agent"
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_failed_create_says_why_and_leaves_no_live_record(db: PgPool) {
	let f = Fx::new(db).await;
	*f.agent.refuses.lock().unwrap() = Some("cannot pull alpine: no route".to_owned());
	let (s, body) = f.send("POST", "", Some(alpine())).await;
	assert!(!s.is_success(), "{body}");
	assert!(
		body["error"]
			.as_str()
			.unwrap()
			.contains("cannot pull alpine"),
		"{body}"
	);
	let (_, list) = f.send("GET", "", None).await;
	assert_eq!(list[0]["status"], "failed");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn expiry_and_idleness_update_the_record_and_remove_the_container(db: PgPool) {
	let f = Fx::new(db).await;
	let old = f.create(alpine()).await;
	let idle = f.create(alpine()).await;
	let busy = f.create(alpine()).await;
	sqlx::query("UPDATE sandboxes SET expires_at = NOW() - INTERVAL '1 second' WHERE id = $1")
		.bind(old)
		.execute(&f.db)
		.await
		.unwrap();
	sqlx::query(
		"UPDATE sandboxes SET last_activity_at = NOW() - INTERVAL '301 seconds' WHERE id = $1",
	)
	.bind(idle)
	.execute(&f.db)
	.await
	.unwrap();

	// The server cannot remove anything yet: the records are written all the same.
	*f.agent.unreachable.lock().unwrap() = true;
	sweeper::sweep(&f.state).await.unwrap();
	assert_eq!(f.status(old).await, "expired");
	assert_eq!(f.status(idle).await, "expired");
	assert_eq!(f.status(busy).await, "running");
	let (s, body) = f.send("DELETE", &format!("/{old}"), None).await;
	assert_eq!(s, StatusCode::CONFLICT, "{body}");

	*f.agent.unreachable.lock().unwrap() = false;
	sweeper::sweep(&f.state).await.unwrap();
	let mut removed = f.agent.asked("delete");
	removed.sort_by_key(ToString::to_string);
	let mut expected = vec![
		json!(format!("podkit-sbx-{old}")),
		json!(format!("podkit-sbx-{idle}")),
	];
	expected.sort_by_key(ToString::to_string);
	assert_eq!(removed, expected);
	let (s, body) = f
		.send(
			"POST",
			&format!("/{old}/exec"),
			Some(json!({ "cmd": "true" })),
		)
		.await;
	assert_eq!(s, StatusCode::CONFLICT, "{body}");
	assert_eq!(body["error"], "the sandbox has expired");
	let (s, _) = f.send("DELETE", &format!("/{old}"), None).await;
	assert_eq!(s, StatusCode::NO_CONTENT);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_command_passes_the_timeout_exit_on_and_masks_secrets(db: PgPool) {
	let f = Fx::new(db).await;
	let (url, _vault) = fake_vault().await;
	let base = format!("/api/v1/teams/{}", f.team);
	let (_, project) = call(
		&f.app,
		"POST",
		&format!("{base}/projects"),
		Some(&f.token),
		Some(json!({ "name": "shop", "slug": "shop" })),
	)
	.await;
	let project = project["id"].as_i64().unwrap();
	let environment: i64 = sqlx::query_scalar("SELECT id FROM environments WHERE project_id = $1")
		.bind(project)
		.fetch_one(&f.db)
		.await
		.unwrap();
	let (_, provider) = call(
		&f.app,
		"POST",
		&format!("{base}/secret-providers"),
		Some(&f.token),
		Some(
			json!({ "name": "vault", "kind": "vault", "url": url, "credential": "root",
			"assignments": [{ "project_id": project }] }),
		),
	)
	.await;
	assert_eq!(provider["ok"], true, "{provider}");
	let with_secret = json!({
		"template": "alpine",
		"env": [{ "key": "API_KEY", "value": "${{ secret.vault.team/app:key }}" }],
		"secrets_environment_id": environment,
	});

	// A token that cannot reveal secrets cannot put one where it could print it.
	let writer = f.api_token(&["read", "write"]).await;
	let (s, body) = f.call(&writer, "POST", "", Some(with_secret.clone())).await;
	assert_eq!(s, StatusCode::FORBIDDEN, "{body}");
	// Variables that are not secrets have nothing to resolve against.
	let (s, body) = f
		.send(
			"POST",
			"",
			Some(
				json!({ "template": "alpine", "env": [{ "key": "A", "value": "${{shared.B}}" }] }),
			),
		)
		.await;
	assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");

	// Nor can a member who could not refer to the provider from an application.
	let developer = signup(&f.app, "dev").await;
	join_by_invite(&f.app, &f.token, f.team, &developer, "dev@example.com", 3).await;
	revoke_permission(&f.db, 3, "read", "secret_provider").await;
	let (s, body) = f
		.call(&developer, "POST", "", Some(with_secret.clone()))
		.await;
	assert_eq!(s, StatusCode::FORBIDDEN, "{body}");

	let id = f.create(with_secret).await;
	assert_eq!(
		f.agent.asked("create")[0]["env"],
		json!([["API_KEY", VALUE]])
	);
	let (_, record) = f.send("GET", &format!("/{id}"), None).await;
	assert_eq!(record["variables"], json!(["API_KEY"]));
	assert!(!record.to_string().contains(VALUE), "{record}");

	*f.agent.exec.lock().unwrap() = json!({
		"stdout": format!("key={VALUE}\n"), "stderr": VALUE,
		"exit_code": 124, "timed_out": true, "truncated": false
	});
	let (s, out) = f
		.send(
			"POST",
			&format!("/{id}/exec"),
			Some(json!({ "cmd": format!("curl -H '{VALUE}' x"), "timeout": 5 })),
		)
		.await;
	assert_eq!(s, StatusCode::OK, "{out}");
	assert_eq!(out["exit_code"], 124);
	assert_eq!(out["timed_out"], true);
	assert!(!out.to_string().contains(VALUE), "{out}");
	let audited = f.audited("sandbox.exec").await.remove(0);
	assert!(!audited.to_string().contains(VALUE), "{audited}");
	assert!(
		audited["cmd"].as_str().unwrap().starts_with("curl -H '"),
		"{audited}"
	);
	assert_eq!(audited["exit_code"], 124);
	assert!(
		!f.audited("sandbox.create").await[0]
			.to_string()
			.contains(VALUE),
		"the create's audit entry holds the value"
	);

	let (s, body) = f
		.send(
			"POST",
			&format!("/{id}/exec"),
			Some(json!({ "cmd": "true", "timeout": 601 })),
		)
		.await;
	assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn tokens_and_roles_reach_only_what_they_may(db: PgPool) {
	let f = Fx::new(db).await;
	let id = f.create(alpine()).await;
	let exec = json!({ "cmd": "true" });
	let file = format!("/{id}/file?path=/proc/self/environ");

	let reader = f.api_token(&["read"]).await;
	let (s, _) = f.call(&reader, "GET", "", None).await;
	assert_eq!(s, StatusCode::OK);
	for (method, rest, body) in [
		("POST", String::new(), Some(alpine())),
		("POST", format!("/{id}/exec"), Some(exec.clone())),
		("POST", format!("/{id}/kill"), None),
		// The process environment is a file: reading it is reading the secrets.
		("GET", file.clone(), None),
	] {
		let (s, body) = f.call(&reader, method, &rest, body).await;
		assert_eq!(s, StatusCode::FORBIDDEN, "{method} {rest}: {body}");
	}
	let writer = f.api_token(&["write"]).await;
	let (s, body) = f
		.call(&writer, "POST", &format!("/{id}/exec"), Some(exec.clone()))
		.await;
	assert_eq!(s, StatusCode::FORBIDDEN, "a command needs deploy: {body}");

	let sandboxed = f.api_token(&["sandbox"]).await;
	let (s, body) = f.call(&sandboxed, "POST", "", Some(alpine())).await;
	assert_eq!(s, StatusCode::CREATED, "{body}");
	let (s, body) = f
		.call(
			&sandboxed,
			"POST",
			&format!("/{id}/exec"),
			Some(exec.clone()),
		)
		.await;
	assert_eq!(s, StatusCode::OK, "{body}");
	let uri = format!("/api/v1/teams/{}/sandboxes{file}", f.team);
	let request = axum::http::Request::get(uri)
		.header("authorization", format!("Bearer {sandboxed}"))
		.body(axum::body::Body::empty())
		.unwrap();
	let response: Response = tower::ServiceExt::oneshot(f.app.clone(), request)
		.await
		.unwrap();
	assert_eq!(response.status(), StatusCode::OK);
	for path in ["projects", "servers", "api-tokens", "members"] {
		let (s, body) = call(
			&f.app,
			"GET",
			&format!("/api/v1/teams/{}/{path}", f.team),
			Some(&sandboxed),
			None,
		)
		.await;
		assert_eq!(s, StatusCode::FORBIDDEN, "{path}: {body}");
	}
	// Nor another team's limits of classes.
	let (s, body) = f
		.call(
			&sandboxed,
			"PUT",
			"/runtimes",
			Some(json!({ "runtimes": [] })),
		)
		.await;
	assert_eq!(s, StatusCode::FORBIDDEN, "{body}");
	// A sandbox token does not mount the team's volumes into code nobody trusts.
	let (s, body) = f
		.call(
			&sandboxed,
			"POST",
			"",
			Some(
				json!({ "template": "alpine", "workspace": { "kind": "volume", "volume_id": 1 } }),
			),
		)
		.await;
	assert_eq!(s, StatusCode::FORBIDDEN, "{body}");

	// A Viewer sees them and runs nothing; a stranger learns nothing.
	let viewer = signup(&f.app, "vera").await;
	join_by_invite(&f.app, &f.token, f.team, &viewer, "vera@example.com", 5).await;
	let (s, _) = f.call(&viewer, "GET", &format!("/{id}"), None).await;
	assert_eq!(s, StatusCode::OK);
	for (method, rest, body) in [
		("POST", String::new(), Some(alpine())),
		("POST", format!("/{id}/exec"), Some(exec.clone())),
		("GET", file, None),
		("POST", format!("/{id}/kill"), None),
	] {
		let (s, body) = f.call(&viewer, method, &rest, body).await;
		assert_eq!(s, StatusCode::FORBIDDEN, "{method} {rest}: {body}");
	}
	let (stranger, _) = user_with_team(&f.app, "mallory").await;
	let (s, _) = f.call(&stranger, "GET", &format!("/{id}"), None).await;
	assert_eq!(s, StatusCode::NOT_FOUND);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_server_with_a_live_sandbox_is_kept_and_a_deleted_team_takes_its_containers(db: PgPool) {
	let f = Fx::new(db).await;
	let (bob, team) = user_with_team(&f.app, "bob").await;
	server_id(&f.db, team).await;
	let server = crate::ids::ServerId::generate().0;
	sqlx::query(
		"INSERT INTO ssh_keys (id, team_id, name, algorithm, private_key)
		VALUES (1, $1, 'k', 'ed25519', ''::bytea)",
	)
	.bind(team)
	.execute(&f.db)
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO servers
			(id, team_id, name, hostname, ssh_user, ssh_key_id, podman_socket_path, is_local, status)
		VALUES ($1, $2, 'edge', '198.51.100.7', 'root', 1, '/run/podman.sock', FALSE, 'active')",
	)
	.bind(server)
	.bind(team)
	.execute(&f.db)
	.await
	.unwrap();
	f.state.agents.route_to(
		crate::ids::ServerId(server),
		f.state.config.local_agent_socket.clone(),
	);
	let uri = format!("/api/v1/teams/{team}/sandboxes");
	let (s, made) = call(
		&f.app,
		"POST",
		&uri,
		Some(&bob),
		Some(json!({ "template": "alpine", "server_id": server })),
	)
	.await;
	assert_eq!(s, StatusCode::CREATED, "{made}");

	let (s, body) = call(
		&f.app,
		"DELETE",
		&format!("/api/v1/teams/{team}/servers/{server}"),
		Some(&bob),
		None,
	)
	.await;
	assert_eq!(s, StatusCode::CONFLICT, "{body}");
	assert!(
		body["error"].as_str().unwrap().contains("sandboxes"),
		"{body}"
	);

	// Once it is stopped the server can go; its record goes with it.
	let (s, body) = call(
		&f.app,
		"POST",
		&format!("{uri}/{}/kill", made["id"]),
		Some(&bob),
		None,
	)
	.await;
	assert_eq!(s, StatusCode::OK, "{body}");
	let (s, body) = call(
		&f.app,
		"DELETE",
		&format!("/api/v1/teams/{team}/servers/{server}"),
		Some(&bob),
		None,
	)
	.await;
	assert!(s.is_success(), "{body}");

	let (s, made) = call(&f.app, "POST", &uri, Some(&bob), Some(alpine())).await;
	assert_eq!(s, StatusCode::CREATED, "{made}");
	let (s, body) = call(
		&f.app,
		"DELETE",
		&format!("/api/v1/teams/{team}"),
		Some(&bob),
		Some(json!({ "confirm": "bob" })),
	)
	.await;
	assert_eq!(s, StatusCode::NO_CONTENT, "{body}");
	let name = json!(format!("podkit-sbx-{}", made["id"]));
	tokio::time::timeout(std::time::Duration::from_secs(5), async {
		while !f.agent.asked("delete").contains(&name) {
			tokio::time::sleep(std::time::Duration::from_millis(20)).await;
		}
	})
	.await
	.expect("the container of a deleted team's sandbox was not removed");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_container_without_a_record_is_removed(db: PgPool) {
	let f = Fx::new(db).await;
	let kept = f.create(alpine()).await;
	let owner = super::instance_id(&f.db).await.unwrap();
	// One of this control plane's without a record, one of another's and one without a label.
	for (name, owner) in [
		("podkit-sbx-1", Some(owner)),
		("podkit-sbx-2", Some("another".to_owned())),
		("podkit-sbx-3", None),
	] {
		f.agent.containers.lock().unwrap().push(name.to_owned());
		if let Some(owner) = owner {
			f.agent
				.owners
				.lock()
				.unwrap()
				.insert(name.to_owned(), owner);
		}
	}
	sweeper::orphans(&f.state).await.unwrap();
	assert_eq!(f.agent.asked("delete"), [json!("podkit-sbx-1")]);
	assert_eq!(f.status(kept).await, "running");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_container_of_a_removed_or_ended_record_is_removed(db: PgPool) {
	let f = Fx::new(db).await;
	let removed = f.create(alpine()).await;
	let ended = f.create(alpine()).await;
	sqlx::query("UPDATE sandboxes SET status = 'failed', removed = id = $1 WHERE id IN ($1, $2)")
		.bind(removed)
		.bind(ended)
		.execute(&f.db)
		.await
		.unwrap();
	sweeper::orphans(&f.state).await.unwrap();
	let mut asked = f.agent.asked("delete");
	asked.sort_by_key(Value::to_string);
	let mut both = [removed, ended].map(|id| json!(format!("podkit-sbx-{id}")));
	both.sort_by_key(Value::to_string);
	assert_eq!(asked, both);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn mcp_tools_hold_to_the_tokens_scope(db: PgPool) {
	let f = Fx::new(db).await;
	let rpc = async |token: &str, method: &str, params: Value| {
		let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
		let (s, answer) = call(&f.app, "POST", "/mcp", Some(token), Some(body)).await;
		assert_eq!(s, StatusCode::OK, "{answer}");
		answer["result"].clone()
	};
	let tool = async |token: &str, name: &str, args: Value| {
		let result = rpc(
			token,
			"tools/call",
			json!({ "name": name, "arguments": args }),
		)
		.await;
		let text = result["content"][0]["text"].as_str().unwrap().to_owned();
		if result["isError"] == true {
			Err(text)
		} else {
			Ok(text)
		}
	};

	let sandboxed = f.api_token(&["sandbox"]).await;
	let listed = rpc(&sandboxed, "tools/list", json!({})).await;
	let names: Vec<&str> = listed["tools"]
		.as_array()
		.unwrap()
		.iter()
		.map(|t| t["name"].as_str().unwrap())
		.collect();
	assert_eq!(
		names,
		[
			"sandbox_create",
			"sandbox_exec",
			"sandbox_write_file",
			"sandbox_read_file",
			"sandbox_list_files",
			"sandbox_network",
			"sandbox_set_allow",
			"sandbox_extend",
			"sandbox_kill"
		]
	);
	let made = tool(&sandboxed, "sandbox_create", alpine()).await.unwrap();
	let id = serde_json::from_str::<Value>(&made).unwrap()["id"].clone();
	tool(
		&sandboxed,
		"sandbox_exec",
		json!({ "sandbox_id": id, "cmd": "true" }),
	)
	.await
	.unwrap();
	assert_eq!(f.agent.asked("exec")[0]["cmd"], "true");
	assert_eq!(
		tool(
			&sandboxed,
			"sandbox_read_file",
			json!({ "sandbox_id": id, "path": "/tmp/a" })
		)
		.await,
		Ok("content".to_owned())
	);
	let refused = tool(&sandboxed, "list_projects", json!({}))
		.await
		.unwrap_err();
	assert!(refused.starts_with("403"), "{refused}");

	let reader = f.api_token(&["read"]).await;
	for (name, args) in [
		("sandbox_exec", json!({ "sandbox_id": id, "cmd": "true" })),
		(
			"sandbox_read_file",
			json!({ "sandbox_id": id, "path": "/tmp/a" }),
		),
		("sandbox_kill", json!({ "sandbox_id": id })),
	] {
		let refused = tool(&reader, name, args).await.unwrap_err();
		assert!(refused.starts_with("403"), "{name}: {refused}");
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_token_needs_more_to_reach_into_a_sandbox_that_holds_more(db: PgPool) {
	let f = Fx::new(db).await;
	let id = f.create(alpine()).await;
	let narrow = f.api_token(&["sandbox"]).await;
	let reader = f.api_token(&["sandbox", "read:sensitive"]).await;
	let writer = f.api_token(&["sandbox", "write"]).await;
	// What a command, a file read and a file write answer `token`.
	let reach = async |token: &str| {
		let exec = json!({ "cmd": "true" });
		let file = format!("/{id}/file?path=/tmp/a");
		[
			f.call(token, "POST", &format!("/{id}/exec"), Some(exec))
				.await
				.0,
			f.call(token, "GET", &file, None).await.0,
			f.call(token, "PUT", &file, Some(json!("x"))).await.0,
		]
		.map(|status| status != StatusCode::FORBIDDEN)
	};
	assert_eq!(reach(&narrow).await, [true, true, true]);

	sqlx::query("UPDATE sandboxes SET reads_secrets = TRUE")
		.execute(&f.db)
		.await
		.unwrap();
	assert_eq!(reach(&narrow).await, [false, false, true]);
	assert_eq!(reach(&reader).await, [true, true, true]);

	sqlx::query(
		"UPDATE sandboxes SET reads_secrets = FALSE, workspace =
			'{\"kind\":\"source\",\"source_id\":1,\"path\":\"/w\",\"writable\":true}'",
	)
	.execute(&f.db)
	.await
	.unwrap();
	assert_eq!(reach(&narrow).await, [false, true, false]);
	assert_eq!(reach(&writer).await, [true, true, true]);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn stopping_everything_of_a_suspended_team_ends_its_sandboxes(db: PgPool) {
	let f = Fx::new(db).await;
	let id = f.create(alpine()).await;
	let (s, body) = call(
		&f.app,
		"POST",
		&format!("/api/v1/instance/teams/{}/suspend", f.team),
		Some(&f.token),
		Some(json!({ "stop": true })),
	)
	.await;
	assert_eq!(s, StatusCode::OK, "{body}");
	assert_eq!(body["stopped"]["sandboxes"], 1, "{body}");
	assert_eq!(f.status(id).await, "killed");
	assert!(f.agent.containers.lock().unwrap().is_empty());
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_token_that_cannot_read_secrets_cannot_copy_a_file_volume_into_a_sandbox(db: PgPool) {
	let f = Fx::new(db).await;
	let teams = format!("/api/v1/teams/{}", f.team);
	let (s, project) = call(
		&f.app,
		"POST",
		&format!("{teams}/projects"),
		Some(&f.token),
		Some(json!({ "name": "shop", "slug": "shop" })),
	)
	.await;
	assert!(s.is_success(), "{project}");
	let (s, volume) = call(
		&f.app,
		"POST",
		&format!("{teams}/projects/{}/volumes", project["id"]),
		Some(&f.token),
		Some(json!({ "name": "app.conf", "kind": "file", "content": "password=hunter2" })),
	)
	.await;
	assert!(s.is_success(), "{volume}");
	// A data volume a bucket keeps its data on holds the engine's keys.
	let (s, held) = call(
		&f.app,
		"POST",
		&format!("{teams}/projects/{}/volumes", project["id"]),
		Some(&f.token),
		Some(json!({ "name": "media-data", "kind": "data",
			"server_id": server_id(&f.db, f.team).await })),
	)
	.await;
	assert!(s.is_success(), "{held}");
	sqlx::query(
		"INSERT INTO buckets (id, environment_id, server_id, volume_id, name, size_limit_mb,
			access_key_id, secret_key, rpc_secret, web_alias)
		SELECT 1, environment_id, server_id, id, 'media', 10, 'GK', ''::bytea, ''::bytea, 'web'
		FROM volumes WHERE id = $1",
	)
	.bind(held["id"].as_i64().unwrap())
	.execute(&f.db)
	.await
	.unwrap();
	let (s, refused) = f
		.send(
			"POST",
			"",
			Some(json!({
				"template": "alpine",
				"workspace": { "kind": "volume", "volume_id": held["id"], "path": "/data" },
			})),
		)
		.await;
	assert_eq!(s, StatusCode::CONFLICT, "{refused}");
	assert!(
		refused.to_string().contains("storage bucket media"),
		"{refused}"
	);
	let body = json!({
		"template": "alpine",
		"workspace": { "kind": "volume", "volume_id": volume["id"], "path": "/tmp/app.conf" },
	});
	let writer = f.api_token(&["write", "deploy"]).await;
	let (s, refused) = f.call(&writer, "POST", "", Some(body.clone())).await;
	assert_eq!(s, StatusCode::FORBIDDEN, "{refused}");
	assert!(refused.to_string().contains("read:sensitive"), "{refused}");
	let trusted = f.api_token(&["write", "read:sensitive"]).await;
	let (s, made) = f.call(&trusted, "POST", "", Some(body)).await;
	assert_eq!(s, StatusCode::CREATED, "{made}");
}
