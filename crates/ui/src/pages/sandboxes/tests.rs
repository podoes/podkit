use axum::http::StatusCode;

use crate::pages::soon::tests::assert_inert;
use crate::testing::{get_html, ui_session};
use crate::tests::{PgPool, state};

#[sqlx::test(migrator = "podkit_core::db::MIGRATOR")]
async fn later_sandbox_pages_are_inert_and_only_the_teams_own(db: PgPool) {
	let app = crate::routes(state(db)).await.unwrap();
	let (alice, team) = ui_session(&app, "alice").await;
	let (bob, _) = ui_session(&app, "bob").await;
	for path in ["", "/preview"] {
		let url = format!("/teams/{team}/sandboxes{path}");
		let (status, _, body) = get_html(&app, &url, Some(&alice)).await;
		assert_eq!(status, StatusCode::OK, "{url}");
		assert_inert(&body);
		let (status, _, _) = get_html(&app, &url, Some(&bob)).await;
		assert_eq!(status, StatusCode::NOT_FOUND, "{url}");
	}
}
