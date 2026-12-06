//! The Cloudflare accounts page: what it shows, and that a bad account id is refused before
//! anything is sent to Cloudflare.

use axum::http::StatusCode;
use serde_json::json;

use crate::testing::{
	assert_contains, assert_not_contains, get_html, page_main, post_signals, ui_session,
};
use crate::tests::{PgPool, app, count, db_test};

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn the_page_lists_no_accounts_and_a_bad_account_id_is_refused_without_calling_cloudflare(
	db: PgPool,
) {
	let app = app(db.clone()).await;
	let (alice, team) = ui_session(&app, "alice").await;
	let path = format!("/teams/{team}/cloudflare");

	let (s, _, body) = get_html(&app, &path, Some(&alice)).await;
	assert_eq!(s, StatusCode::OK);
	assert_contains(page_main(&body), "No Cloudflare accounts yet.");
	assert_contains(page_main(&body), "Cloudflare Tunnel › Edit");

	let (s, _, body) = post_signals(
		&app,
		&path,
		Some(&alice),
		&json!({ "name": "prod", "account_id": "nope", "api_token": "SECRET-TOKEN" }),
	)
	.await;
	assert_eq!(s, StatusCode::OK);
	assert_contains(&body, "32 hexadecimal characters");
	assert_not_contains(&body, "SECRET-TOKEN");
	assert_eq!(count(&db, "cloudflare_accounts").await, 0);
}
