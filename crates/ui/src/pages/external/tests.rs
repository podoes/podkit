use axum::http::StatusCode;
use serde_json::json;

use crate::testing::{get_html, post_signals, ui_session};
use crate::tests::{PgPool, project_id, state};

const LITERAL: &str = "ui-literal-4b81";

#[sqlx::test(migrator = "podkit_core::db::MIGRATOR")]
async fn external_pages_create_show_no_literal_and_are_only_the_teams_own(db: PgPool) {
	let app = crate::routes(state(db.clone())).await.unwrap();
	let (alice, team) = ui_session(&app, "alice").await;
	let (bob, _) = ui_session(&app, "bob").await;
	post_signals(
		&app,
		&format!("/teams/{team}/projects"),
		Some(&alice),
		&json!({ "name": "Shop", "slug": "shop" }),
	)
	.await;
	let project = project_id(&db, "shop").await;
	let new = format!("/teams/{team}/projects/{project}/production/external/new");
	let (status, _, _) = get_html(&app, &new, Some(&alice)).await;
	assert_eq!(status, StatusCode::OK);
	let form = json!({
		"ex_name": "billing-db", "ex_preset": "postgres", "ex_detail": "db.example.com",
		"ex_rows": 2, "ex_key0": "PGHOST", "ex_src0": "literal", "ex_val0": LITERAL,
		"ex_key1": "", "ex_src1": "literal", "ex_val1": "",
	});
	let (status, _, body) = post_signals(&app, &new, Some(&alice), &form).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	let id: i64 = sqlx::query_scalar("SELECT id FROM external_resources")
		.fetch_one(&db)
		.await
		.unwrap();
	let one = format!("/teams/{team}/projects/{project}/external/{id}");
	assert!(body.contains(&one), "{body}");

	let env_page = format!("/teams/{team}/projects/{project}/production");
	for url in [&one, &env_page] {
		let (status, _, html) = get_html(&app, url, Some(&alice)).await;
		assert_eq!(status, StatusCode::OK, "{url}");
		assert!(
			html.contains("billing-db") && !html.contains(LITERAL),
			"{html}"
		);
		let (status, _, _) = get_html(&app, url, Some(&bob)).await;
		assert_eq!(status, StatusCode::NOT_FOUND, "{url}");
	}
	let (_, _, html) = get_html(&app, &one, Some(&alice)).await;
	assert!(
		html.contains("PGHOST") && html.contains("write-only"),
		"{html}"
	);
}
