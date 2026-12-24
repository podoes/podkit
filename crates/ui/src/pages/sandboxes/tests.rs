use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};

use crate::testing::{
	assert_contains, assert_not_contains, get_html, page_main, post_signals, ui_session,
};
use crate::tests::{PgPool, server_id, state};

/// An agent that runs sandboxes and echoes what a command was.
fn serve_agent(state: &podkit_core::state::AppState) -> Arc<Mutex<Vec<Value>>> {
	let created: Arc<Mutex<Vec<Value>>> = Arc::default();
	let seen = created.clone();
	let app = Router::new()
		.route(
			"/v1/health",
			get(|| async {
				Json(json!({ "version": "0.3.0", "podman_version": "6",
					"features": [proto::FEATURE_SANDBOXES, proto::FEATURE_SANDBOX_ALLOWLIST],
					"runtimes": ["crun"] }))
			}),
		)
		.route(
			"/v1/sandboxes",
			post(move |Json(spec): Json<Value>| {
				let seen = seen.clone();
				async move {
					seen.lock().unwrap().push(spec);
					StatusCode::NO_CONTENT
				}
			}),
		)
		.route(
			"/v1/sandboxes/{name}/network",
			get(|| async {
				Json(json!({ "blocked": 2, "recent": [
					{ "host": "<img src=x>", "port": 443, "reason": "not a host name and port" },
					{ "host": "example.org", "port": 8443, "reason": "not on the allow list" }
				] }))
			})
			.put(|| async { StatusCode::NO_CONTENT }),
		)
		.route(
			"/v1/sandboxes/{name}/exec",
			post(|| async {
				Json(
					json!({ "stdout": "<b>out</b>", "stderr": "", "exit_code": 3,
					"timed_out": false, "truncated": false }),
				)
			}),
		)
		.route(
			"/v1/sandboxes/{name}/files",
			get(|| async {
				Json(
					json!({ "entries": [{ "name": "a b.py", "kind": "file", "size": 9 }],
					"truncated": false }),
				)
			}),
		);
	let listener = tokio::net::UnixListener::bind(&state.config.local_agent_socket).unwrap();
	tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	created
}

#[sqlx::test(migrator = "podkit_core::db::MIGRATOR")]
async fn a_sandbox_is_started_used_and_stopped_from_its_pages(db: PgPool) {
	let s = state(db.clone());
	let created = serve_agent(&s);
	let app = crate::routes(s).await.unwrap();
	let (alice, team) = ui_session(&app, "alice").await;
	let (bob, _) = ui_session(&app, "bob").await;
	server_id(&db, team).await;
	let list = format!("/teams/{team}/sandboxes");
	let (status, _, body) = get_html(&app, &list, Some(&alice)).await;
	assert_eq!(status, StatusCode::OK);
	let main = page_main(&body);
	assert_contains(main, "No sandboxes");
	assert_contains(main, "Start sandbox");
	assert_not_contains(main, "Coming later");

	let form = json!({ "sb_name": "probe", "sb_template": "alpine", "sb_image": "",
		"sb_lifetime": "900", "sb_size": "1/1024", "sb_server": "", "sb_runtime": "",
		"sb_network": "none", "sb_tmpfs": true, "sb_env": "MODE=test" });
	let (status, _, answer) = post_signals(&app, &list, Some(&alice), &form).await;
	assert_eq!(status, StatusCode::OK, "{answer}");
	let spec = created
		.lock()
		.unwrap()
		.first()
		.cloned()
		.unwrap_or_else(|| panic!("nothing was created: {answer}"));
	assert_eq!(spec["lifetime_s"], 900);
	assert_eq!(spec["memory_bytes"], 1_073_741_824);
	assert_eq!(spec["env"], json!([["MODE", "test"]]));
	let id: i64 = spec["name"].as_str().unwrap()["podkit-sbx-".len()..]
		.parse()
		.unwrap();
	let one = format!("{list}/{id}");
	assert_contains(&answer, &one);

	let (status, _, body) = get_html(&app, &one, Some(&alice)).await;
	assert_eq!(status, StatusCode::OK);
	let main = page_main(&body);
	for shown in [
		"probe",
		"1 vCPU",
		"1 GB",
		"no network",
		"shares the server",
		"Run a command",
		"Stop now",
	] {
		assert_contains(main, shown);
	}
	let (status, _, output) = post_signals(
		&app,
		&format!("{one}/run"),
		Some(&alice),
		&json!({ "sb_cmd": "ls" }),
	)
	.await;
	assert_eq!(status, StatusCode::OK, "{output}");
	assert_contains(&output, "exit 3");
	assert_contains(&output, "&lt;b&gt;out&lt;/b&gt;");
	let (_, _, listed) = post_signals(
		&app,
		&format!("{one}/files"),
		Some(&alice),
		&json!({ "sb_dir": "/workspace" }),
	)
	.await;
	assert_contains(&listed, "path=%2Fworkspace%2Fa+b.py");

	// Another team's sandbox is not there.
	let (status, _, _) = get_html(&app, &one, Some(&bob)).await;
	assert_eq!(status, StatusCode::NOT_FOUND);
}

#[sqlx::test(migrator = "podkit_core::db::MIGRATOR")]
async fn a_refused_host_is_shown_as_text_and_allowed_from_its_page(db: PgPool) {
	let s = state(db.clone());
	let created = serve_agent(&s);
	let app = crate::routes(s).await.unwrap();
	let (alice, team) = ui_session(&app, "alice").await;
	server_id(&db, team).await;
	let list = format!("/teams/{team}/sandboxes");
	let form = json!({ "sb_name": "probe", "sb_template": "alpine", "sb_image": "",
		"sb_lifetime": "900", "sb_size": "1/1024", "sb_server": "", "sb_runtime": "",
		"sb_network": "allowlist", "sb_tmpfs": false, "sb_env": "",
		"sb_allow": "PyPI.org\n\n*.npmjs.org\n", "sb_inject": "" });
	let (status, _, answer) = post_signals(&app, &list, Some(&alice), &form).await;
	assert_eq!(status, StatusCode::OK, "{answer}");
	assert_eq!(
		created.lock().unwrap()[0]["proxy"]["allow"],
		json!(["pypi.org", "*.npmjs.org"])
	);
	let id: i64 = sqlx::query_scalar("SELECT id FROM sandboxes")
		.fetch_one(&db)
		.await
		.unwrap();
	let one = format!("{list}/{id}");
	let (status, _, body) = get_html(&app, &one, Some(&alice)).await;
	assert_eq!(status, StatusCode::OK);
	let main = page_main(&body);
	assert_contains(main, "listed hosts only");
	assert_contains(main, "&lt;img src=x&gt;");
	assert_not_contains(main, "<img src=x>");
	assert_contains(main, "Allow example.org:8443");
	assert_not_contains(main, "Allow &lt;img");

	let (status, _, answer) = post_signals(
		&app,
		&format!("{one}/allow-blocked"),
		Some(&alice),
		&json!({ "sb_host": "example.org:8443" }),
	)
	.await;
	assert_eq!(status, StatusCode::OK, "{answer}");
	let allow: Vec<String> = sqlx::query_scalar("SELECT allow FROM sandboxes")
		.fetch_one(&db)
		.await
		.unwrap();
	assert_eq!(allow, ["pypi.org", "*.npmjs.org", "example.org:8443"]);
}
