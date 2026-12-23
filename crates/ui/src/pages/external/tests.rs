use axum::http::StatusCode;
use serde_json::json;

use crate::pages::soon::tests::assert_inert;
use crate::testing::{get_html, post_signals, ui_session};
use crate::tests::{PgPool, project_id, state};

#[sqlx::test(migrator = "podkit_core::db::MIGRATOR")]
async fn later_external_pages_are_inert_and_only_the_teams_own(db: PgPool) {
	let app = crate::routes(state(db.clone())).await.unwrap();
	let (alice, team) = ui_session(&app, "alice").await;
	let (bob, bob_team) = ui_session(&app, "bob").await;
	post_signals(
		&app,
		&format!("/teams/{team}/projects"),
		Some(&alice),
		&json!({ "name": "Shop", "slug": "shop" }),
	)
	.await;
	let project = project_id(&db, "shop").await;
	for path in ["new", "preview", "preview/wire"] {
		let url = format!("/teams/{team}/projects/{project}/production/external/{path}");
		let (status, _, body) = get_html(&app, &url, Some(&alice)).await;
		assert_eq!(status, StatusCode::OK, "{url}: {body}");
		assert_inert(&body);
		let (status, _, _) = get_html(&app, &url, Some(&bob)).await;
		assert_eq!(status, StatusCode::NOT_FOUND, "{url}");
		// Another team's project under one's own team, and an environment that is not there.
		for wrong in [
			url.replace(&team.to_string(), &bob_team.to_string()),
			url.replace("production", "nope"),
		] {
			let (status, _, _) = get_html(&app, &wrong, Some(&bob)).await;
			assert_eq!(status, StatusCode::NOT_FOUND, "{wrong}");
		}
		let (status, _, _) = get_html(&app, &url.replace("production", "nope"), Some(&alice)).await;
		assert_eq!(status, StatusCode::NOT_FOUND, "{url}");
	}
}
