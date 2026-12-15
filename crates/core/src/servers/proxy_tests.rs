//! `PUT .../servers/{id}/proxy`: the choice is stored and audited, a running proxy is
//! replaced through the agent, a bad name is refused, and the permission is the service's.

use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::service::set_ingress_proxy;
use crate::error::ServerError;
use crate::ids::{ServerId, TeamId, UserId};
use crate::tests::{call, server_id, state, user_with_team};

async fn stored(db: &PgPool, id: i64) -> Option<String> {
	sqlx::query_scalar("SELECT ingress_proxy FROM servers WHERE id = $1")
		.bind(id)
		.fetch_one(db)
		.await
		.unwrap()
}

async fn audited(db: &PgPool, id: i64) -> i64 {
	sqlx::query_scalar(
		"SELECT COUNT(*) FROM audit_events WHERE action = 'server.ingress_proxy' AND target_id = $1",
	)
	.bind(id)
	.fetch_one(db)
	.await
	.unwrap()
}

/// An agent that runs a Traefik container and keeps the ingress settings it is sent.
fn agent_with_proxy(socket: &std::path::Path) -> Arc<Mutex<Vec<Value>>> {
	let sent = Arc::new(Mutex::new(Vec::new()));
	let seen = sent.clone();
	let app = axum::Router::new()
		.route(
			"/v1/containers",
			axum::routing::get(|| async {
				axum::Json(json!([{
					"id": "abc", "name": proto::TRAEFIK_CONTAINER, "state": "running",
					"exit_code": null, "gave_up": false,
				}]))
			}),
		)
		.route(
			"/v1/ingress/ensure",
			axum::routing::post(move |axum::Json(body): axum::Json<Value>| async move {
				seen.lock().unwrap().push(body);
				StatusCode::NO_CONTENT
			}),
		);
	let listener = tokio::net::UnixListener::bind(socket).unwrap();
	tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	sent
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn proxy_is_stored_audited_validated_and_replaces_a_running_proxy(db: PgPool) {
	let s = state(db.clone());
	let app = crate::routes::routes(s.clone()).await.unwrap();
	let (token, team) = user_with_team(&app, "alice").await;
	let local = server_id(&db, team).await;
	let path = format!("/api/v1/teams/{team}/servers/{local}/proxy");
	let put = |body: Value| call(&app, "PUT", &path, Some(&token), Some(body));

	// No agent answers: the choice is saved and the server picks it up at its next deploy.
	let (status, body) = put(json!({ "proxy": "podgate" })).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(
		body,
		json!({ "proxy": "podgate", "switched": false, "switching": false })
	);
	assert_eq!(stored(&db, local).await.as_deref(), Some("podgate"));
	assert_eq!(audited(&db, local).await, 1);

	// A proxy that is running is replaced at once, with the new choice in what the agent is sent.
	let sent = agent_with_proxy(&s.config.local_agent_socket);
	let (status, body) = put(json!({ "proxy": "traefik" })).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(
		body,
		json!({ "proxy": "traefik", "switched": true, "switching": false })
	);
	assert_eq!(stored(&db, local).await.as_deref(), Some("traefik"));
	assert_eq!(sent.lock().unwrap().len(), 1);
	let (_, body) = put(json!({ "proxy": "podgate" })).await;
	assert_eq!(body["switched"], true);
	assert_eq!(sent.lock().unwrap()[1]["proxy"], "podgate");

	// `null` and "" both go back to the instance default.
	for clear in [json!({ "proxy": null }), json!({ "proxy": "" })] {
		put(json!({ "proxy": "podgate" })).await;
		let (status, body) = put(clear).await;
		assert_eq!(status, StatusCode::OK, "{body}");
		assert_eq!(body["proxy"], Value::Null);
		assert_eq!(stored(&db, local).await, None);
	}
	let audits = audited(&db, local).await;

	// A bad name is refused and changes nothing.
	put(json!({ "proxy": "podgate" })).await;
	let (status, body) = put(json!({ "proxy": "nginx" })).await;
	assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
	assert!(
		body["error"]
			.as_str()
			.unwrap()
			.contains("use traefik or podgate"),
		"{body}"
	);
	assert_eq!(stored(&db, local).await.as_deref(), Some("podgate"));
	assert_eq!(audited(&db, local).await, audits + 1, "only the good save");

	// Another team's member does not see the server.
	let (bob, _) = user_with_team(&app, "bob").await;
	let (status, _) = call(
		&app,
		"PUT",
		&path,
		Some(&bob),
		Some(json!({ "proxy": "traefik" })),
	)
	.await;
	assert_eq!(status, StatusCode::NOT_FOUND);
	assert_eq!(stored(&db, local).await.as_deref(), Some("podgate"));

	// A member who may not update servers is refused.
	let reader = UserId(crypto::generate_id());
	sqlx::query(
		"INSERT INTO users (id, name, email, password_hash) VALUES ($1, 'rita', 'rita@example.com', 'x')",
	)
	.bind(reader)
	.execute(&db)
	.await
	.unwrap();
	crate::tests::join_as_project_reader(&db, team, reader.0, crypto::generate_id()).await;
	let refused = set_ingress_proxy(
		&s,
		reader,
		TeamId(team),
		ServerId(local),
		Some(proto::Proxy::Traefik),
	)
	.await;
	assert!(
		matches!(refused, Err(ServerError::Forbidden)),
		"{refused:?}"
	);
	assert_eq!(stored(&db, local).await.as_deref(), Some("podgate"));
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn the_proxy_choice_is_the_hosts_not_one_teams_local_row(db: PgPool) {
	let s = state(db.clone());
	let app = crate::routes::routes(s.clone()).await.unwrap();
	let (alice, alice_team) = user_with_team(&app, "alice").await;
	let (_bob, bob_team) = user_with_team(&app, "bob").await;
	let alices = server_id(&db, alice_team).await;
	let bobs = server_id(&db, bob_team).await;

	let (status, body) = call(
		&app,
		"PUT",
		&format!("/api/v1/teams/{alice_team}/servers/{alices}/proxy"),
		Some(&alice),
		Some(json!({ "proxy": "podgate" })),
	)
	.await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(stored(&db, bobs).await.as_deref(), Some("podgate"));
	let row = crate::servers::find(&db, ServerId(bobs))
		.await
		.unwrap()
		.unwrap();
	assert_eq!(s.config.ingress_for(&row).proxy, proto::Proxy::Podgate);

	// A team that comes later starts on the host's proxy, not the instance default.
	let carol: i64 = sqlx::query_scalar(
		"INSERT INTO users (id, name, email, password_hash) VALUES (777, 'carol', 'c@example.com', 'x') RETURNING id",
	)
	.fetch_one(&db)
	.await
	.unwrap();
	let team = crate::teams::create_with_owner(&db, "carol", "carol", "", UserId(carol), true)
		.await
		.unwrap();
	let carols: Option<String> =
		sqlx::query_scalar("SELECT ingress_proxy FROM servers WHERE team_id = $1")
			.bind(team.id)
			.fetch_one(&db)
			.await
			.unwrap();
	assert_eq!(carols.as_deref(), Some("podgate"));

	// Clearing it clears it everywhere.
	let (status, _) = call(
		&app,
		"PUT",
		&format!("/api/v1/teams/{alice_team}/servers/{alices}/proxy"),
		Some(&alice),
		Some(json!({ "proxy": null })),
	)
	.await;
	assert_eq!(status, StatusCode::OK);
	assert_eq!(stored(&db, bobs).await, None);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn a_switch_mark_covers_the_host_and_a_sibling_rows_podgate_only_apps_guard_the_switch_to_traefik(
	db: PgPool,
) {
	let s = state(db.clone());
	let app = crate::routes::routes(s.clone()).await.unwrap();
	let (alice, alice_team) = user_with_team(&app, "alice").await;
	let (bob_token, bob_team) = user_with_team(&app, "bob").await;
	let alices = server_id(&db, alice_team).await;
	let bobs = server_id(&db, bob_team).await;
	let pending = |id: i64| {
		let db = db.clone();
		async move {
			sqlx::query_scalar::<_, bool>("SELECT ingress_proxy_pending FROM servers WHERE id = $1")
				.bind(id)
				.fetch_one(&db)
				.await
				.unwrap()
		}
	};

	super::set_ingress_proxy(&db, ServerId(alices), Some(proto::Proxy::Podgate), true)
		.await
		.unwrap();
	assert_eq!((pending(alices).await, pending(bobs).await), (true, true));
	super::clear_proxy_pending(&db, ServerId(bobs))
		.await
		.unwrap();
	assert_eq!((pending(alices).await, pending(bobs).await), (false, false));

	// Bob's application on his own row sleeps: alice cannot take the host back to Traefik.
	let (status, project) = call(
		&app,
		"POST",
		&format!("/api/v1/teams/{bob_team}/projects"),
		Some(&bob_token),
		Some(json!({ "name": "p", "slug": "p" })),
	)
	.await;
	assert!(status.is_success(), "{project}");
	sqlx::query(
		"INSERT INTO applications (id, project_id, server_id, name, slug, repo_url, container_port,
			sleep_after_s)
		VALUES (7001, $1, $2, 'S', 's', 'https://example.com/r.git', 3000, 600)",
	)
	.bind(project["id"].as_i64().unwrap())
	.bind(bobs)
	.execute(&db)
	.await
	.unwrap();
	let path = format!("/api/v1/teams/{alice_team}/servers/{alices}/proxy");
	let (status, body) = call(
		&app,
		"PUT",
		&path,
		Some(&alice),
		Some(json!({ "proxy": "traefik" })),
	)
	.await;
	assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
	assert_eq!(
		body["error"],
		"Turn off sleeping when idle on this server's applications before switching it to Traefik."
	);
	assert_eq!(stored(&db, alices).await.as_deref(), Some("podgate"));

	// The same for a canary.
	sqlx::query(
		r#"UPDATE applications SET sleep_after_s = NULL,
			canary = '{"step_percent":10,"interval_secs":30,"max_error_permille":50}' WHERE id = 7001"#,
	)
	.execute(&db)
	.await
	.unwrap();
	let (status, body) = call(
		&app,
		"PUT",
		&path,
		Some(&alice),
		Some(json!({ "proxy": "traefik" })),
	)
	.await;
	assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
	assert_eq!(
		body["error"],
		"Turn off canary rollouts on this server's applications before switching it to Traefik."
	);
}
