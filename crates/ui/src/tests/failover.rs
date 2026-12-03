//! The Settings tab's failover card: what it says while `auto` cannot be turned on, that a
//! refused save changes nothing, and that an accepted one shows.

use axum::http::StatusCode;
use serde_json::json;

use crate::testing::{assert_contains, assert_not_contains, get_html, post_signals, ui_login};
use crate::tests::dbs::local_server;
use crate::tests::{PgPool, app, call, db_test, user_with_team};

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn the_settings_tab_says_why_failover_cannot_be_on_and_shows_it_once_it_is(db: PgPool) {
	let app = app(db.clone()).await;
	let (token, team) = user_with_team(&app, "alice").await;
	let cookie = ui_login(&app, "alice").await;
	let local = local_server(&db, team).await;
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

	let (s, _, page) = get_html(&app, &format!("{base}/settings"), Some(&cookie)).await;
	assert_eq!(s, StatusCode::OK);
	assert_contains(&page, "Failover");
	assert_contains(&page, "It cannot be turned on yet");
	assert_contains(&page, "at least two healthy servers");

	let (s, _, body) = post_signals(
		&app,
		&format!("{base}/failover"),
		Some(&cookie),
		&json!({ "failover_mode": "auto" }),
	)
	.await;
	assert_eq!(s, StatusCode::OK);
	assert_contains(&body, "at least two healthy servers");
	assert_not_contains(&body, "Saved");
	let api =
		format!("/api/v1/teams/{team}/projects/{project}/applications/{application}/failover");
	let (_, view) = call(&app, "GET", &api, Some(&token), None).await;
	assert_eq!(view["mode"], "off", "a refused save changes nothing");

	// A second healthy server in the pool whose agent holds a lease: it can be turned on.
	let other: i64 = crypto::generate_id();
	sqlx::query(
		"INSERT INTO servers (id, team_id, name, hostname, podman_socket_path, is_local, status,
			health, health_since, last_seen_at)
		VALUES ($1, $2, 'second', '203.0.113.9', '/run/podman.sock', TRUE, 'active',
			'healthy', NOW(), NOW())",
	)
	.bind(other)
	.bind(team)
	.execute(&db)
	.await
	.unwrap();
	sqlx::query(
		"UPDATE servers SET health = 'healthy', lease_renewed_at = NOW(), lease_listed_at = NOW()
		WHERE team_id = $1",
	)
	.bind(team)
	.execute(&db)
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO environment_servers (environment_id, server_id)
		SELECT environment_id, s FROM applications, unnest($2::BIGINT[]) s WHERE id = $1",
	)
	.bind(application)
	.bind(vec![local, other])
	.execute(&db)
	.await
	.unwrap();
	let (s, _, body) = post_signals(
		&app,
		&format!("{base}/failover"),
		Some(&cookie),
		&json!({ "failover_mode": "auto" }),
	)
	.await;
	assert_eq!(s, StatusCode::OK);
	assert_contains(&body, "Saved");
	let (_, view) = call(&app, "GET", &api, Some(&token), None).await;
	assert_eq!(view["mode"], "auto");
	let (_, _, page) = get_html(&app, &format!("{base}/settings"), Some(&cookie)).await;
	assert_not_contains(&page, "It cannot be turned on yet");
}
