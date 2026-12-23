use axum::http::StatusCode;
use serde_json::json;

use crate::testing::{assert_contains, get_html, post_signals, ui_session};
use crate::tests::{PgPool, app, db_test};

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn a_person_renames_only_themselves_and_bad_names_are_refused(db: PgPool) {
	let app = app(db.clone()).await;
	let (alice, team) = ui_session(&app, "alice").await;
	let (_bob, _) = ui_session(&app, "bob").await;
	let page = format!("/teams/{team}/account");

	let (s, _, body) = post_signals(
		&app,
		&page,
		Some(&alice),
		&json!({ "pname": "  Ada <b>  " }),
	)
	.await;
	assert_eq!(s, StatusCode::OK);
	assert_contains(&body, "location");
	let names: Vec<String> = sqlx::query_scalar("SELECT name FROM users ORDER BY id")
		.fetch_all(&db)
		.await
		.unwrap();
	assert_eq!(names, ["Ada <b>", "bob"]);
	let (_, _, body) = get_html(&app, &page, Some(&alice)).await;
	assert_contains(&body, "Ada &lt;b&gt;");

	for bad in ["   ", "a\nb"] {
		let (_, _, body) = post_signals(&app, &page, Some(&alice), &json!({ "pname": bad })).await;
		assert_contains(&body, "Name must be 1 to");
	}
}
