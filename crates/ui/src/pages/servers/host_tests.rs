//! The Containers tab over the whole router, against an agent with one container podkit did not
//! make, one of the team's applications and one nobody's label names.

use axum::Router;
use axum::http::{Method, StatusCode, Uri, header};
use axum::response::IntoResponse;
use serde_json::{Value, json};

use crate::testing::{assert_contains, assert_not_contains, get_html, page_main, ui_session};
use crate::tests::infrastructure_ui::seed_estate;
use crate::tests::{PgPool, db_test, member_role, revoke_permission, server_id, state};

const PLAIN: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const APP: &str = "2222222222222222222222222222222222222222222222222222222222222222";

fn fake_agent(socket: &std::path::Path, application: i64) {
	let app = Router::new().fallback(move |method: Method, uri: Uri| async move {
		let path = uri.path().to_owned();
		let answer = match path.as_str() {
			"/v1/health" => json!({
				"version": "0.9.0", "podman_version": "5", "features": ["host-containers"],
			}),
			"/v1/host/containers" => {
				let container = |id: &str, name: &str, state: &str, managed: Value| {
					json!({
						"id": id, "name": name, "image": "docker.io/library/nginx:1", "state": state,
						"ports": ["0.0.0.0:8081->80/tcp"], "created": 0, "cpu_percent": 2.0,
						"mem_used": 1024, "managed": managed,
					})
				};
				json!({
					"user": "host-user", "rootless": true,
					"containers": [
						container(PLAIN, "blog", "exited", Value::Null),
						container(APP, "podkit-app-1-9", "running", json!({
							"resource": { "kind": "application", "id": application, "service": null },
						})),
					],
				})
			}
			"/v1/host/reclaimable" => json!({
				"images": [{ "id": "ab".repeat(32), "refs": ["docker.io/library/redis:7"], "size": 2_097_152 }],
				"volumes": [{ "name": "old-notes", "size": null }],
			}),
			p if p == format!("/v1/host/containers/{PLAIN}") && method == Method::GET => json!({
				"id": PLAIN, "name": "blog", "image": "docker.io/library/nginx:1",
				"image_id": "sha256:aa", "state": "running", "exit_code": 0,
				"restart_policy": "no", "ports": [], "networks": ["podman"],
				"mounts": [{ "kind": "volume", "source": "blog-data", "destination": "/srv", "read_only": false }],
				"env_names": ["TOKEN"], "label_names": [],
				"secrets": uri.query().filter(|q| q.contains("reveal=true")).map(|_| json!({
					"env": ["TOKEN=hunter2"], "entrypoint": [], "command": [], "healthcheck": [], "labels": [],
				})),
			}),
			_ => {
				return (
					StatusCode::CONFLICT,
					[(header::CONTENT_TYPE, "application/json")],
					json!({ "error": "podkit manages this container" }).to_string(),
				)
					.into_response();
			}
		};
		(
			[(header::CONTENT_TYPE, "application/json")],
			answer.to_string(),
		)
			.into_response()
	});
	let listener = tokio::net::UnixListener::bind(socket).unwrap();
	tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
}

struct World {
	app: Router,
	db: PgPool,
	cookie: String,
	team: i64,
	/// `/teams/{team}/servers/{server}`
	base: String,
}

/// alice, the instance administrator, on her team's `local` server.
async fn world(db: PgPool) -> World {
	let state = state(db.clone());
	let socket = state.config.local_agent_socket.clone();
	let app = crate::routes(state).await.unwrap();
	let (cookie, team) = ui_session(&app, "alice").await;
	let estate = seed_estate(&db, team).await;
	fake_agent(&socket, estate.storefront);
	let base = format!("/teams/{team}/servers/{}", estate.server);
	World {
		app,
		db,
		cookie,
		team,
		base,
	}
}

impl World {
	async fn page(&self, path: &str, cookie: &str) -> (StatusCode, String) {
		let (s, _, body) = get_html(&self.app, &format!("{}{path}", self.base), Some(cookie)).await;
		(s, body)
	}
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn a_managed_container_offers_no_action_and_an_unmanaged_one_does(db: PgPool) {
	let w = world(db).await;
	let (s, body) = w.page("/containers", &w.cookie).await;
	assert_eq!(s, StatusCode::OK);
	let main = page_main(&body);
	for shown in [
		"host-user",
		"rootless",
		"0.0.0.0:8081-&gt;80/tcp",
		"Storefront",
		"podkit-app-1-9",
		&format!("/containers/{PLAIN}\""),
	] {
		assert_contains(main, shown);
	}
	assert_not_contains(main, &format!("/containers/{APP}"));

	let (_, body) = w.page("/containers?show=unmanaged", &w.cookie).await;
	assert_contains(page_main(&body), "blog");
	assert_not_contains(page_main(&body), "podkit-app-1-9");
	let (_, body) = w.page("/containers?show=running", &w.cookie).await;
	assert_contains(page_main(&body), "podkit-app-1-9");
	assert_not_contains(page_main(&body), "blog");

	// Its own page is refused by the agent, so no action is ever offered for it.
	let (s, body) = w.page(&format!("/containers/{APP}"), &w.cookie).await;
	assert_eq!(s, StatusCode::CONFLICT);
	assert_not_contains(&body, "/remove");

	let (s, body) = w.page(&format!("/containers/{PLAIN}"), &w.cookie).await;
	assert_eq!(s, StatusCode::OK);
	let main = page_main(&body);
	for shown in [
		&format!("{PLAIN}/stop"),
		&format!("{PLAIN}/restart"),
		&format!("{PLAIN}/remove"),
		&format!("{PLAIN}/terminal"),
		&format!("{PLAIN}/logs"),
		"Its volumes are kept, anonymous ones too",
		"blog-data",
		"TOKEN",
		"Show values",
	] {
		assert_contains(main, shown);
	}
	assert_not_contains(&body, "hunter2");
	let (_, body) = w
		.page(&format!("/containers/{PLAIN}?reveal=true"), &w.cookie)
		.await;
	assert_contains(page_main(&body), "TOKEN=hunter2");

	let (s, body) = w
		.page(&format!("/containers/{PLAIN}/terminal"), &w.cookie)
		.await;
	assert_eq!(s, StatusCode::OK);
	assert_contains(
		page_main(&body),
		&format!(
			"data-socket=\"/ws/terminal/host-{}-{PLAIN}?team={}\"",
			w.base.rsplit('/').next().unwrap(),
			w.team
		),
	);
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn without_the_reveal_permission_no_value_is_offered(db: PgPool) {
	let w = world(db).await;
	let role = member_role(&w.db, w.team, "alice").await;
	revoke_permission(&w.db, role, "read", "env_var").await;
	let (_, body) = w.page(&format!("/containers/{PLAIN}"), &w.cookie).await;
	assert_not_contains(page_main(&body), "Show values");
	let (s, body) = w
		.page(&format!("/containers/{PLAIN}?reveal=true"), &w.cookie)
		.await;
	assert_eq!(s, StatusCode::FORBIDDEN);
	assert_not_contains(&body, "hunter2");
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn an_ordinary_team_on_the_shared_host_sees_no_name_of_it(db: PgPool) {
	let w = world(db).await;
	let (bob, team) = ui_session(&w.app, "bob").await;
	sqlx::query("UPDATE users SET instance_admin = (name = 'alice')")
		.execute(&w.db)
		.await
		.unwrap();
	let server = server_id(&w.db, team).await;
	let base = format!("/teams/{team}/servers/{server}");
	let get = |path: String| {
		let (app, bob, base) = (w.app.clone(), bob.clone(), base.clone());
		async move {
			let (s, _, body) = get_html(&app, &format!("{base}{path}"), Some(&bob)).await;
			(s, body)
		}
	};
	let (s, body) = get("/containers".to_owned()).await;
	assert_eq!(s, StatusCode::OK);
	assert_contains(page_main(&body), "only to the instance administrator");
	assert_not_contains(&body, "blog");
	assert_not_contains(&body, "host-user");
	for path in [
		format!("/containers/{PLAIN}"),
		format!("/containers/{PLAIN}/terminal"),
		"/unused".to_owned(),
	] {
		let (s, body) = get(path.clone()).await;
		assert_eq!(s, StatusCode::FORBIDDEN, "{path}");
		assert_not_contains(&body, "blog");
		assert_not_contains(&body, "old-notes");
	}
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn a_prune_is_previewed_with_its_size_before_it_is_offered(db: PgPool) {
	let w = world(db).await;
	let (s, body) = w.page("/unused", &w.cookie).await;
	assert_eq!(s, StatusCode::OK);
	let main = page_main(&body);
	for shown in [
		"docker.io/library/redis:7",
		"old-notes",
		"Not measured",
		"1 image and 1 volume, up to 2 MB",
		"Remove these",
		"old-notes&quot;]",
	] {
		assert_contains(main, shown);
	}
}
