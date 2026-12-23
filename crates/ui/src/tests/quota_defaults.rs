//! Settings → Usage & limits: the defaults for new teams, who sees and sets them, and what a
//! new team's creator is told.

use axum::http::{StatusCode, header};
use serde_json::{Value, json};

use crate::testing::{assert_contains, get_html, page_main, post_signals, ui_session};
use crate::tests::{PgPool, app, db_test, scalar};

/// Every signal the defaults form sends, as the administrator would leave it except for what
/// `over` changes.
fn defaults_form(over: &Value) -> Value {
	let mut form = json!({
		"d_applications": "10", "d_databases": "3", "d_models": "0", "d_stacks": "", "d_previews": "",
		"d_cpu_millis": "2", "d_memory_mb": "4", "d_disk_mb": "20", "d_gpus": "0",
		"d_model_tokens": "0", "d_build_minutes": "300",
		"d_container_cpu": "0.5", "d_container_memory": "0.5",
		"d_build_cpu": "2", "d_build_memory": "4",
	});
	form.as_object_mut()
		.unwrap()
		.extend(over.as_object().unwrap().clone());
	form
}

async fn stored(db: &PgPool, team: i64, kind: &str) -> i64 {
	sqlx::query_scalar(
		"SELECT COALESCE(MAX(hard_limit), -1) FROM team_quotas WHERE team_id = $1 AND kind = $2",
	)
	.bind(team)
	.bind(kind)
	.fetch_one(db)
	.await
	.unwrap()
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn only_the_administrator_sees_the_defaults_and_everyone_sees_where_a_limit_came_from(
	db: PgPool,
) {
	let app = app(db).await;
	let (alice, alice_team) = ui_session(&app, "alice").await;
	let (bob, bob_team) = ui_session(&app, "bob").await;

	let (s, _, body) = get_html(
		&app,
		&format!("/teams/{alice_team}/settings/usage"),
		Some(&alice),
	)
	.await;
	assert_eq!(s, StatusCode::OK);
	assert_contains(&body, "Defaults for new teams");
	assert_contains(&body, "Container limits");

	let (s, _, body) = get_html(
		&app,
		&format!("/teams/{bob_team}/settings/usage"),
		Some(&bob),
	)
	.await;
	assert_eq!(s, StatusCode::OK);
	let main = page_main(&body);
	assert!(!main.contains("Defaults for new teams"), "{main}");
	assert_contains(main, "Default for new teams");
	assert_contains(main, "10 applications");
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn the_administrator_saves_defaults_and_only_teams_made_after_get_them(db: PgPool) {
	let app = app(db.clone()).await;
	let (alice, alice_team) = ui_session(&app, "alice").await;
	let (bob, bob_team) = ui_session(&app, "bob").await;
	let url = |team: i64| format!("/teams/{team}/settings/usage/defaults");

	let (s, _, body) = post_signals(
		&app,
		&url(alice_team),
		Some(&alice),
		&defaults_form(
			&json!({ "d_applications": "2", "d_models": "", "d_container_memory": "0.25" }),
		),
	)
	.await;
	assert_eq!(s, StatusCode::OK);
	assert_contains(&body, "window.location.assign(");
	assert_eq!(
		stored(&db, bob_team, "applications").await,
		10,
		"existing teams keep theirs"
	);

	// A team made through the page after the change starts with the new defaults.
	let (s, headers, _) = post_signals(
		&app,
		"/teams/new",
		Some(&bob),
		&json!({ "name": "Second", "slug": "second" }),
	)
	.await;
	assert_eq!(s, StatusCode::OK);
	let second = scalar(&db, "SELECT id FROM teams WHERE slug = 'second'", None).await;
	assert_eq!(stored(&db, second, "applications").await, 2);
	assert_eq!(
		stored(&db, second, "models").await,
		-1,
		"unlimited is no row"
	);
	let flash = headers
		.get_all(header::SET_COOKIE)
		.iter()
		.filter_map(|v| v.to_str().ok())
		.find(|c| c.starts_with("flash="))
		.expect("the creator is told");
	assert_contains(flash, "default");

	// The administrator's own new team has no limits and no word about them.
	let (s, headers, _) = post_signals(
		&app,
		"/teams/new",
		Some(&alice),
		&json!({ "name": "Mine", "slug": "mine" }),
	)
	.await;
	assert_eq!(s, StatusCode::OK);
	let mine = scalar(&db, "SELECT id FROM teams WHERE slug = 'mine'", None).await;
	assert_eq!(stored(&db, mine, "applications").await, -1);
	let flash = headers
		.get_all(header::SET_COOKIE)
		.iter()
		.filter_map(|v| v.to_str().ok())
		.find(|c| c.starts_with("flash="))
		.unwrap();
	assert!(!flash.contains("default"), "{flash}");
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn a_member_who_posts_the_defaults_form_changes_nothing(db: PgPool) {
	let app = app(db.clone()).await;
	let (_alice, _) = ui_session(&app, "alice").await;
	let (bob, bob_team) = ui_session(&app, "bob").await;
	let (s, _, body) = post_signals(
		&app,
		&format!("/teams/{bob_team}/settings/usage/defaults"),
		Some(&bob),
		&defaults_form(&json!({ "d_applications": "999" })),
	)
	.await;
	assert_ne!(s, StatusCode::FOUND);
	assert!(!body.contains("window.location.assign("), "{body}");
	assert_eq!(
		scalar(
			&db,
			"SELECT COUNT(*) FROM instance_settings WHERE key LIKE 'quota_default.%'",
			None
		)
		.await,
		0
	);
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn the_form_is_filled_with_everything_it_saves(db: PgPool) {
	let app = app(db).await;
	let (alice, alice_team) = ui_session(&app, "alice").await;
	let (s, _, body) = get_html(
		&app,
		&format!("/teams/{alice_team}/settings/usage"),
		Some(&alice),
	)
	.await;
	assert_eq!(s, StatusCode::OK);
	// A field the page leaves empty comes back as "cannot be empty" and nothing is saved.
	for (name, value) in defaults_form(&json!({})).as_object().unwrap() {
		let value = value.as_str().unwrap();
		assert_contains(&body, &format!("{name}: '{value}'"));
		assert_contains(&body, &format!("${name} !== $_initial_defaults.{name}"));
	}
	// Each form has a snapshot of its own, or one would be compared with the other's values.
	assert_contains(&body, "$_initial_limits");
}
