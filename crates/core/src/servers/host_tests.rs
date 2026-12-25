//! Who reaches a server's host, what they are shown of it, and what is written down.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{Method, StatusCode, Uri, header};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::net::UnixListener;

use crate::state::AppState;
use crate::tests::{
	self, call, db_test, member_role, notifications_ui::add_member, revoke_permission,
	user_with_team,
};

const PLAIN: &str = "1111111111111111111111111111111111111111111111111111111111111111";

type Log = Arc<Mutex<Vec<String>>>;

/// An agent with one plain container and one of podkit's, which records what it is asked.
fn fake_agent(socket: &PathBuf, features: &'static str, health: &'static str, log: Log) {
	let app = Router::new().fallback(move |method: Method, uri: Uri, body: Bytes| {
		let log = log.clone();
		async move {
			let path = uri.path().to_owned();
			if path == "/v1/health" {
				return json_of(&format!(
					r#"{{"version":"0.9.0","podman_version":"5","features":[{features}]{health}}}"#
				));
			}
			log.lock()
				.unwrap()
				.push(format!("{method} {uri} {}", String::from_utf8_lossy(&body)));
			let answer = match path.as_str() {
				"/v1/host/containers" => json!({
					"user": "host-user", "rootless": true,
					"containers": [{
						"id": PLAIN, "name": "blog", "image": "docker.io/library/nginx:1",
						"state": "running", "ports": [], "created": 0,
						"cpu_percent": 1.0, "mem_used": 1024, "managed": null,
					}],
				}),
				"/v1/host/reclaimable" => json!({ "images": [], "volumes": [] }),
				"/v1/host/prune" => json!({
					"images": [{ "id": "aa", "refs": ["docker.io/library/redis:7"], "size": 5 }],
					"volumes": [{ "name": "orphan", "size": 7 }],
					"skipped": ["reused"],
				}),
				p if p == format!("/v1/host/containers/{PLAIN}") => json!({
					"id": PLAIN, "name": "blog", "image": "docker.io/library/nginx:1",
					"image_id": "sha256:aa", "state": "running", "exit_code": 0,
					"restart_policy": "no", "ports": [], "networks": [], "mounts": [],
					"env_names": ["TOKEN"], "label_names": [],
					"secrets": {
						"env": ["TOKEN=hunter2"], "entrypoint": [], "command": [],
						"healthcheck": [], "labels": [],
					},
				}),
				_ => Value::Null,
			};
			json_of(&answer.to_string())
		}
	});
	let listener = UnixListener::bind(socket).unwrap();
	tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
}

fn json_of(body: &str) -> axum::response::Response {
	axum::response::Response::builder()
		.header(header::CONTENT_TYPE, "application/json")
		.body(Body::from(body.to_owned()))
		.unwrap()
}

struct World {
	app: Router,
	db: PgPool,
	state: AppState,
	/// The instance administrator.
	admin: String,
	admin_team: i64,
	/// Owner of an ordinary team.
	bob: String,
	bob_team: i64,
	log: Log,
}

impl World {
	async fn new(db: PgPool) -> Self {
		Self::reporting(db, "").await
	}

	/// With `health` added to what the agent says of itself.
	async fn reporting(db: PgPool, health: &'static str) -> Self {
		let state = tests::state(db.clone());
		let app = crate::routes::routes(state.clone()).await.unwrap();
		let (admin, admin_team) = user_with_team(&app, "alice").await;
		let (bob, bob_team) = user_with_team(&app, "bob").await;
		sqlx::query("UPDATE users SET instance_admin = (name = 'alice')")
			.execute(&db)
			.await
			.unwrap();
		let log = Log::default();
		fake_agent(
			&state.config.local_agent_socket,
			r#""host-containers""#,
			health,
			log.clone(),
		);
		Self {
			app,
			db,
			state,
			admin,
			admin_team,
			bob,
			bob_team,
			log,
		}
	}

	/// A server `team` owns, answered by the same fake agent.
	async fn remote(&self, team: i64) -> i64 {
		let id = crypto::generate_id();
		let key = tests::seed_key(&self.db, team, &format!("key-{id}")).await;
		sqlx::query(
			"INSERT INTO servers (id, team_id, name, hostname, ssh_user, ssh_key_id,
				podman_socket_path, is_local, status)
			VALUES ($1, $2, $3, 'node.example.com', 'root', $4, '/run/podman.sock', FALSE, 'active')",
		)
		.bind(id)
		.bind(team)
		.bind(format!("node-{id}"))
		.bind(key)
		.execute(&self.db)
		.await
		.unwrap();
		self.state.agents.route_to(
			crate::ids::ServerId(id),
			self.state.config.local_agent_socket.clone(),
		);
		id
	}

	fn url(team: i64, server: i64, rest: &str) -> String {
		format!("/api/v1/teams/{team}/servers/{server}/host{rest}")
	}

	async fn call(
		&self,
		method: &str,
		uri: &str,
		bearer: &str,
		body: Option<Value>,
	) -> (StatusCode, Value) {
		call(&self.app, method, uri, Some(bearer), body).await
	}

	fn asked(&self) -> Vec<String> {
		self.log.lock().unwrap().clone()
	}

	async fn token(&self, team: i64, session: &str, scopes: &[&str]) -> String {
		let (s, body) = self
			.call(
				"POST",
				&format!("/api/v1/teams/{team}/api-tokens"),
				session,
				Some(json!({ "name": scopes.join(" "), "scopes": scopes })),
			)
			.await;
		assert!(s.is_success(), "token: {s} {body}");
		body["secret"].as_str().unwrap().to_owned()
	}
}

/// Every way to the host, on `server` as `bearer` of `team`.
async fn every_route(world: &World, team: i64, server: i64, bearer: &str) -> Vec<(u16, String)> {
	let container = format!("/containers/{PLAIN}");
	let routes = [
		("GET", "/containers".to_owned(), None),
		("GET", container.clone(), None),
		("GET", format!("{container}/logs"), None),
		("POST", format!("{container}/start"), None),
		("POST", format!("{container}/stop"), None),
		("POST", format!("{container}/restart"), None),
		("DELETE", container.clone(), None),
		("GET", "/reclaimable".to_owned(), None),
		(
			"POST",
			"/prune".to_owned(),
			Some(json!({ "volumes": ["orphan"] })),
		),
	];
	let mut answers = Vec::new();
	for (method, rest, body) in routes {
		let (s, answer) = world
			.call(method, &World::url(team, server, &rest), bearer, body)
			.await;
		answers.push((s.as_u16(), answer.to_string()));
	}
	answers
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_borrower_and_an_ordinary_team_on_the_shared_host_get_nothing(db: PgPool) {
	let w = World::new(db).await;
	let shared = tests::server_id(&w.db, w.bob_team).await;
	for (status, body) in every_route(&w, w.bob_team, shared, &w.bob).await {
		assert_eq!(status, 403, "{body}");
		assert!(!body.contains("blog"), "{body}");
	}

	let lent = w.remote(w.admin_team).await;
	sqlx::query("INSERT INTO server_grants (server_id, team_id) VALUES ($1, $2)")
		.bind(lent)
		.bind(w.bob_team)
		.execute(&w.db)
		.await
		.unwrap();
	for (status, body) in every_route(&w, w.bob_team, lent, &w.bob).await {
		assert_eq!(status, 404, "{body}");
	}
	assert_eq!(w.asked(), Vec::<String>::new());

	// The same owner on a server of their own, and the administrator on the shared host.
	let own = w.remote(w.bob_team).await;
	let (s, body) = w
		.call(
			"GET",
			&World::url(w.bob_team, own, "/containers"),
			&w.bob,
			None,
		)
		.await;
	assert_eq!(s, StatusCode::OK, "{body}");
	assert_eq!(body["containers"][0]["name"], "blog");
	let local = tests::server_id(&w.db, w.admin_team).await;
	let (s, body) = w
		.call(
			"GET",
			&World::url(w.admin_team, local, "/containers"),
			&w.admin,
			None,
		)
		.await;
	assert_eq!(s, StatusCode::OK, "{body}");

	// The administrator's token is one team's, not the instance's.
	let token = w.token(w.admin_team, &w.admin, &["root"]).await;
	for (status, body) in every_route(&w, w.admin_team, local, &token).await {
		assert_eq!(status, 403, "{body}");
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_project_limited_token_reaches_no_host_container_by_naming_its_project(db: PgPool) {
	let w = World::new(db).await;
	let server = w.remote(w.bob_team).await;
	let (s, project) = call(
		&w.app,
		"POST",
		&format!("/api/v1/teams/{}/projects", w.bob_team),
		Some(&w.bob),
		Some(json!({ "name": "Web", "slug": "web" })),
	)
	.await;
	assert!(s.is_success(), "{project}");
	let (s, made) = call(
		&w.app,
		"POST",
		&format!("/api/v1/teams/{}/api-tokens", w.bob_team),
		Some(&w.bob),
		Some(json!({ "name": "limited", "scopes": ["root"], "project_ids": [project["id"]] })),
	)
	.await;
	assert!(s.is_success(), "{made}");
	let uri = format!(
		"/ws/terminal/host-{server}-{PLAIN}?team={}&project={}",
		w.bob_team, project["id"]
	);
	let refused =
		crate::terminal::tests::handshake(&w.app, &uri, made["secret"].as_str().unwrap()).await;
	assert!(
		matches!(&refused, Err(tokio_tungstenite::tungstenite::Error::Http(r))
			if r.status() == StatusCode::NOT_FOUND),
		"{:?}",
		refused.map(drop)
	);
	assert!(w.asked().is_empty(), "the agent was asked: {:?}", w.asked());
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_developer_does_not_get_the_permission_by_default(db: PgPool) {
	let w = World::new(db).await;
	let server = w.remote(w.bob_team).await;
	let (carol, _) = user_with_team(&w.app, "carol").await;
	add_member(&w.db, w.bob_team, "carol").await;
	for role in ["Developer", "Viewer", "Member"] {
		sqlx::query(
			"UPDATE team_members SET role_id = (SELECT id FROM roles WHERE name = $2 AND team_id IS NULL)
			WHERE team_id = $1 AND user_id = (SELECT id FROM users WHERE name = 'carol')",
		)
		.bind(w.bob_team)
		.bind(role)
		.execute(&w.db)
		.await
		.unwrap();
		for (status, body) in every_route(&w, w.bob_team, server, &carol).await {
			assert_eq!(status, 403, "{role}: {body}");
		}
	}
	assert_eq!(w.asked(), Vec::<String>::new());
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn environment_values_need_the_reveal_permission_and_scope(db: PgPool) {
	let w = World::new(db).await;
	let server = w.remote(w.bob_team).await;
	let url = World::url(w.bob_team, server, &format!("/containers/{PLAIN}"));
	let reveal = format!("{url}?reveal=true");

	// Asked without `reveal`, nothing comes back even if the agent sends it.
	let (s, body) = w.call("GET", &url, &w.bob, None).await;
	assert_eq!(s, StatusCode::OK, "{body}");
	assert_eq!(body["env_names"], json!(["TOKEN"]));
	assert_eq!(body["secrets"], Value::Null);
	let (s, body) = w.call("GET", &reveal, &w.bob, None).await;
	assert_eq!(s, StatusCode::OK, "{body}");
	assert_eq!(body["secrets"]["env"], json!(["TOKEN=hunter2"]));

	let read = w.token(w.bob_team, &w.bob, &["read"]).await;
	let (s, body) = w.call("GET", &reveal, &read, None).await;
	assert_eq!(s, StatusCode::FORBIDDEN, "{body}");
	assert!(!body.to_string().contains("hunter2"));
	let sensitive = w.token(w.bob_team, &w.bob, &["read:sensitive"]).await;
	let (s, _) = w.call("GET", &reveal, &sensitive, None).await;
	assert_eq!(s, StatusCode::OK);

	let role = member_role(&w.db, w.bob_team, "bob").await;
	revoke_permission(&w.db, role, "read", "env_var").await;
	let (s, body) = w.call("GET", &reveal, &w.bob, None).await;
	assert_eq!(s, StatusCode::FORBIDDEN, "{body}");
	let (s, body) = w.call("GET", &url, &w.bob, None).await;
	assert_eq!(s, StatusCode::OK);
	assert!(!body.to_string().contains("hunter2"), "{body}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_prune_sends_what_was_chosen_keeps_rollback_images_and_is_recorded(db: PgPool) {
	let w = World::new(db).await;
	let server = w.remote(w.bob_team).await;
	let (_, project) = w
		.call(
			"POST",
			&format!("/api/v1/teams/{}/projects", w.bob_team),
			&w.bob,
			Some(json!({ "name": "Web", "slug": "web" })),
		)
		.await;
	tests::seed_application_on(&w.db, project["id"].as_i64().unwrap(), server).await;
	tests::insert_deployment(
		&w.db,
		5002,
		9001,
		"stopped",
		Some("ghcr.io/a/b@sha256:d1"),
		None,
	)
	.await;

	let token = w.token(w.bob_team, &w.bob, &["write"]).await;
	let url = World::url(w.bob_team, server, "/prune");
	let chosen = json!({ "images": ["aa"], "volumes": ["orphan", "reused"] });
	let (s, _) = w.call("POST", &url, &token, Some(chosen.clone())).await;
	assert_eq!(s, StatusCode::FORBIDDEN, "a prune is a delete");
	let (s, body) = w.call("POST", &url, &w.bob, Some(chosen)).await;
	assert_eq!(s, StatusCode::OK, "{body}");

	let asked = w.asked();
	let sent: Value = serde_json::from_str(
		asked
			.last()
			.unwrap()
			.strip_prefix("POST /v1/host/prune ")
			.unwrap(),
	)
	.unwrap();
	assert_eq!(sent["images"], json!(["aa"]));
	let mut volumes: Vec<&str> = sent["volumes"]
		.as_array()
		.unwrap()
		.iter()
		.filter_map(Value::as_str)
		.collect();
	volumes.sort_unstable();
	assert_eq!(volumes, ["orphan", "reused"]);
	assert!(
		sent["keep_images"]
			.as_array()
			.unwrap()
			.contains(&json!("ghcr.io/a/b@sha256:d1")),
		"{sent}"
	);

	let diff: Value =
		sqlx::query_scalar("SELECT diff FROM audit_events WHERE action = 'server.prune'")
			.fetch_one(&w.db)
			.await
			.unwrap();
	assert_eq!(diff["images"], json!(["docker.io/library/redis:7"]));
	assert_eq!(diff["volumes"], json!(["orphan"]));
}

/// The agent is told only about images that can run on its host: what is placed there, and what
/// the teams that own or borrow it could bring there.
#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_server_is_not_told_another_teams_images(db: PgPool) {
	let w = World::new(db).await;
	let server = w.remote(w.bob_team).await;
	let (carol, carol_team) = user_with_team(&w.app, "carol").await;
	sqlx::query("INSERT INTO server_grants (server_id, team_id) VALUES ($1, $2)")
		.bind(server)
		.bind(carol_team)
		.execute(&w.db)
		.await
		.unwrap();

	// Every team's resources are on its `local` server, which is not this host.
	for (id, team, session, name) in [
		(6101, w.admin_team, &w.admin, "alice"),
		(6102, w.bob_team, &w.bob, "bob"),
		(6103, carol_team, &carol, "carol"),
	] {
		let (s, project) = w
			.call(
				"POST",
				&format!("/api/v1/teams/{team}/projects"),
				session,
				Some(json!({ "name": name, "slug": name })),
			)
			.await;
		assert!(s.is_success(), "{project}");
		let project = project["id"].as_i64().unwrap();
		sqlx::query(
			"INSERT INTO applications
				(id, project_id, server_id, name, slug, repo_url, source_kind, image, container_port)
			VALUES ($1, $2, $3, $4, $4, NULL, 'image', $4 || '/app:1', 3000)",
		)
		.bind(id)
		.bind(project)
		.bind(tests::server_id(&w.db, team).await)
		.bind(name)
		.execute(&w.db)
		.await
		.unwrap();
		tests::insert_deployment(
			&w.db,
			id,
			id + 1000,
			"stopped",
			Some(&format!("{name}/rollback:1")),
			None,
		)
		.await;
		let (s, stack) = w
			.call(
				"POST",
				&format!("/api/v1/teams/{team}/projects/{project}/stacks"),
				session,
				Some(json!({
					"name": "shop", "server_id": tests::server_id(&w.db, team).await,
					"compose_yaml": format!("services:\n  web:\n    image: {name}/stack:1\n"),
				})),
			)
			.await;
		assert!(s.is_success(), "{stack}");
	}

	let url = World::url(w.bob_team, server, "/reclaimable");
	let (s, body) = w.call("GET", &url, &w.bob, None).await;
	assert_eq!(s, StatusCode::OK, "{body}");
	let asked = w.asked();
	let sent: Value = serde_json::from_str(
		asked
			.last()
			.unwrap()
			.split_once("/v1/host/reclaimable ")
			.unwrap()
			.1,
	)
	.unwrap();
	let mut kept: Vec<&str> = sent["keep_images"]
		.as_array()
		.unwrap()
		.iter()
		.filter_map(Value::as_str)
		.collect();
	kept.sort_unstable();
	assert_eq!(
		kept,
		[
			"bob/app:1",
			"bob/rollback:1",
			"bob/stack:1",
			"carol/app:1",
			"carol/rollback:1",
			"carol/stack:1",
		]
	);
}

/// The server's page names what Traefik routes that podkit did not make, and stops once the agent
/// no longer reports it. Another team's row of this machine learns no names.
#[db_test(migrator = "crate::db::MIGRATOR")]
async fn the_server_page_says_which_routed_containers_podkit_did_not_make(db: PgPool) {
	let w = World::reporting(db, r#","unfiltered_routes":["podkit-dash","whoami"]"#).await;
	// Bob's row of this machine, made before the remote one so the lookup finds it.
	let bobs = tests::server_id(&w.db, w.bob_team).await;
	let remote = w.remote(w.bob_team).await;
	crate::servers::sync::sweep(&w.state).await;
	let message = async |id: i64| -> Option<String> {
		sqlx::query_scalar("SELECT status_message FROM servers WHERE id = $1")
			.bind(id)
			.fetch_one(&w.db)
			.await
			.unwrap()
	};
	let expected = "Traefik also routes containers podkit did not make: podkit-dash, whoami. Their \
		labels could take an application's route. Remove each and run it again with the label \
		podkit.service=<its name>, then deploy an application that has a domain: podkit then limits \
		Traefik to its own containers.";
	assert_eq!(message(remote).await.as_deref(), Some(expected));
	let admins = tests::server_id(&w.db, w.admin_team).await;
	assert_eq!(message(admins).await.as_deref(), Some(expected));
	assert_eq!(message(bobs).await, None);

	// An agent that reports nothing any more takes the message off.
	crate::servers::mark_active(&w.db, crate::ids::ServerId(remote), None)
		.await
		.unwrap();
	assert_eq!(message(remote).await, None);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn an_action_names_a_full_id_is_recorded_and_an_old_agent_is_named(db: PgPool) {
	let w = World::new(db).await;
	let server = w.remote(w.bob_team).await;
	let (s, _) = w
		.call(
			"POST",
			&World::url(w.bob_team, server, "/containers/blog/stop"),
			&w.bob,
			None,
		)
		.await;
	assert_eq!(s, StatusCode::BAD_REQUEST);
	assert_eq!(w.asked(), Vec::<String>::new());

	let url = World::url(w.bob_team, server, &format!("/containers/{PLAIN}"));
	let (s, body) = w.call("DELETE", &url, &w.bob, None).await;
	assert_eq!(s, StatusCode::NO_CONTENT, "{body}");
	assert_eq!(
		w.asked().last().unwrap(),
		&format!("POST /v1/host/containers/{PLAIN}/remove ")
	);
	let diff: Value = sqlx::query_scalar(
		"SELECT diff FROM audit_events WHERE action = 'server.container.remove'",
	)
	.fetch_one(&w.db)
	.await
	.unwrap();
	assert_eq!(diff["container"], "blog");
	assert_eq!(diff["id"], PLAIN);

	let old = w.remote(w.bob_team).await;
	let socket = w.state.config.local_agent_socket.with_file_name("old.sock");
	fake_agent(&socket, r#""canary""#, "", Log::default());
	w.state.agents.route_to(crate::ids::ServerId(old), socket);
	let (s, body) = w
		.call(
			"GET",
			&World::url(w.bob_team, old, "/containers"),
			&w.bob,
			None,
		)
		.await;
	assert_eq!(s, StatusCode::CONFLICT);
	let error = body["error"].as_str().unwrap();
	assert!(
		error.contains(&format!("node-{old}")) && error.contains("(version 0.9.0)"),
		"{error}"
	);
}
