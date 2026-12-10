//! Settings → Usage & limits → Outbound limits: who sees and saves the policy, and that each
//! server's state is on the page.

use axum::http::StatusCode;
use serde_json::{Value, json};

use crate::testing::{assert_contains, get_html, page_main, post_signals, ui_session};
use crate::tests::{PgPool, app, db_test, scalar};

fn form(over: &Value) -> Value {
	let mut form = json!({
		"e_enabled": true, "e_enforcement": "required", "e_ports": "25, 3333",
		"e_cidrs": "169.254.0.0/16\nfc00::/7", "e_max": "100", "e_rate": "10",
	});
	form.as_object_mut()
		.unwrap()
		.extend(over.as_object().unwrap().clone());
	form
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn only_the_administrator_sees_the_outbound_limits_and_each_server_says_its_state(
	db: PgPool,
) {
	let app = app(db.clone()).await;
	let (alice, alice_team) = ui_session(&app, "alice").await;
	let (bob, bob_team) = ui_session(&app, "bob").await;

	let (s, _, body) = get_html(
		&app,
		&format!("/teams/{alice_team}/settings/usage"),
		Some(&alice),
	)
	.await;
	assert_eq!(s, StatusCode::OK);
	assert_contains(&body, "Outbound limits for limited teams");
	assert_contains(&body, "Builds");
	assert_contains(&body, "Unknown");

	sqlx::query(
		"INSERT INTO server_egress (server_id, status)
		SELECT id, '{\"state\":\"not_enforced\",\"backend\":\"none\",\"reason\":\"nft is not installed\"}'::jsonb FROM servers",
	)
	.execute(&db)
	.await
	.unwrap();
	let (_, _, body) = get_html(
		&app,
		&format!("/teams/{alice_team}/settings/usage"),
		Some(&alice),
	)
	.await;
	assert_contains(&body, "Not enforced");
	assert_contains(&body, "nft is not installed");

	let (s, _, body) = get_html(
		&app,
		&format!("/teams/{bob_team}/settings/usage"),
		Some(&bob),
	)
	.await;
	assert_eq!(s, StatusCode::OK);
	assert!(
		!page_main(&body).contains("Outbound limits"),
		"{}",
		page_main(&body)
	);
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn a_server_that_says_idle_shows_nothing_limited_and_no_warning(db: PgPool) {
	let app = app(db.clone()).await;
	let (alice, alice_team) = ui_session(&app, "alice").await;
	sqlx::query(
		"INSERT INTO server_egress (server_id, status)
		SELECT id, '{\"state\":\"idle\",\"backend\":\"rootless nft\"}'::jsonb FROM servers",
	)
	.execute(&db)
	.await
	.unwrap();
	let (_, _, body) = get_html(
		&app,
		&format!("/teams/{alice_team}/settings/usage"),
		Some(&alice),
	)
	.await;
	assert_contains(&body, "Nothing limited here");
	assert!(!body.contains("Not enforced"), "{}", page_main(&body));
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn the_administrator_saves_the_policy_and_a_member_changes_nothing(db: PgPool) {
	let app = app(db.clone()).await;
	let (alice, alice_team) = ui_session(&app, "alice").await;
	let (bob, bob_team) = ui_session(&app, "bob").await;
	let url = |team: i64| format!("/teams/{team}/settings/usage/egress");

	let (_, _, _) = post_signals(
		&app,
		&url(bob_team),
		Some(&bob),
		&form(&json!({ "e_ports": "1" })),
	)
	.await;
	let rows = scalar(
		&db,
		"SELECT COUNT(*) FROM instance_settings WHERE key LIKE 'egress.%'",
		None,
	)
	.await;
	assert_eq!(rows, 0, "a member's post stores nothing");

	let (s, _, body) = post_signals(
		&app,
		&url(alice_team),
		Some(&alice),
		&form(&json!({ "e_enforcement": "best_effort" })),
	)
	.await;
	assert_eq!(s, StatusCode::OK);
	assert_contains(&body, "window.location.assign(");
	let ports: String = sqlx::query_scalar(
		"SELECT value FROM instance_settings WHERE key = 'egress.blocked_ports'",
	)
	.fetch_one(&db)
	.await
	.unwrap();
	assert_eq!(ports, "25,3333");

	for bad in [
		json!({ "e_ports": "25, x" }),
		json!({ "e_ports": "0" }),
		json!({ "e_max": "-1" }),
	] {
		let (_, _, body) = post_signals(&app, &url(alice_team), Some(&alice), &form(&bad)).await;
		assert_contains(&body, "_egress_error");
	}
	let ports: String = sqlx::query_scalar(
		"SELECT value FROM instance_settings WHERE key = 'egress.blocked_ports'",
	)
	.fetch_one(&db)
	.await
	.unwrap();
	assert_eq!(ports, "25,3333", "bad input changed nothing");
}
