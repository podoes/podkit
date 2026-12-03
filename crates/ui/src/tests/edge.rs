//! The Domains tab's edge card: who may pick another server to answer the custom domains, and
//! what the page says when a server cannot take it.

use axum::http::StatusCode;
use serde_json::json;

use crate::testing::{assert_contains, assert_not_contains, get_html, post_signals, ui_login};
use crate::tests::dbs::local_server;
use crate::tests::{PgPool, app, call, db_test, user_with_team};

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn the_domains_tab_offers_another_server_as_the_edge_and_refuses_one_that_cannot(db: PgPool) {
	let app = app(db.clone()).await;
	let (token, team) = user_with_team(&app, "alice").await;
	let cookie = ui_login(&app, "alice").await;
	let local = local_server(&db, team).await;
	let other: i64 = crypto::generate_id();
	sqlx::query(
		"INSERT INTO servers (id, team_id, name, hostname, podman_socket_path, is_local, status,
			health, health_since, last_seen_at)
		VALUES ($1, $2, 'edge-box', '203.0.113.9', '/run/podman.sock', TRUE, 'active',
			'healthy', NOW(), NOW())",
	)
	.bind(other)
	.bind(team)
	.execute(&db)
	.await
	.unwrap();
	let (s, project) = call(
		&app,
		"POST",
		&format!("/api/v1/teams/{team}/projects"),
		Some(&token),
		Some(json!({ "name": "Shop", "slug": "shop" })),
	)
	.await;
	assert!(s.is_success());
	let project = project["id"].as_i64().unwrap();
	let (s, created) = call(
		&app,
		"POST",
		&format!("/api/v1/teams/{team}/projects/{project}/applications"),
		Some(&token),
		Some(json!({
			"name": "web", "slug": "web", "server_id": local,
			"image": "traefik/whoami:v1.10", "container_port": 80,
		})),
	)
	.await;
	assert_eq!(s, StatusCode::OK, "{created}");
	let application = created["id"].as_i64().unwrap();
	let base = format!("/teams/{team}/projects/{project}/apps/{application}");

	let (s, _, page) = get_html(&app, &format!("{base}/domains"), Some(&cookie)).await;
	assert_eq!(s, StatusCode::OK);
	assert_contains(&page, "Edge server");
	assert_contains(&page, "edge-box");

	let (s, _, body) = post_signals(
		&app,
		&format!("{base}/edge"),
		Some(&cookie),
		&json!({ "edge_server": other.to_string() }),
	)
	.await;
	assert_eq!(s, StatusCode::OK);
	assert_contains(&body, "has no private address, so edge-box cannot reach it");
	assert_not_contains(&body, "Saved");

	sqlx::query("UPDATE servers SET private_address = '10.0.0.7' WHERE id = $1")
		.bind(local)
		.execute(&db)
		.await
		.unwrap();
	let (s, _, body) = post_signals(
		&app,
		&format!("{base}/edge"),
		Some(&cookie),
		&json!({ "edge_server": "not-a-server" }),
	)
	.await;
	assert_eq!(s, StatusCode::OK);
	assert_contains(&body, "Unknown server.");
	let api = format!("/api/v1/teams/{team}/projects/{project}/applications/{application}/edge");
	let (_, edge) = call(&app, "GET", &api, Some(&token), None).await;
	assert_eq!(
		edge["edge_server_id"],
		serde_json::Value::Null,
		"a refused save changes nothing"
	);
	let (_, _, page) = get_html(&app, &format!("{base}/domains"), Some(&cookie)).await;
	assert_not_contains(&page, "203.0.113.9");

	let (s, _, body) = post_signals(
		&app,
		&format!("{base}/edge"),
		Some(&cookie),
		&json!({ "edge_server": other.to_string() }),
	)
	.await;
	assert_eq!(s, StatusCode::OK);
	assert_contains(&body, "Saved");
	let (_, edge) = call(&app, "GET", &api, Some(&token), None).await;
	assert_eq!(edge["edge_server_id"], other);
	let (_, _, page) = get_html(&app, &format!("{base}/domains"), Some(&cookie)).await;
	assert_contains(&page, "203.0.113.9");
}
