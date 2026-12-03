//! The DNS providers page: adding, listing, editing and deleting, and that the secret never comes back.

use axum::http::StatusCode;
use serde_json::json;

use crate::testing::{
	assert_contains, assert_not_contains, get_html, page_main, post_signals, ui_session,
};
use crate::tests::{PgPool, app, count, db_test};

const TSIG: &str = "c2VjcmV0LXRzaWctdmFsdWU=";

fn form(name: &str, zones: &str) -> serde_json::Value {
	json!({
		"name": name, "kind": "rfc2136", "zones": zones, "ns_server": "ns.example.com:53",
		"key_name": "acme.", "algorithm": "hmac-sha256", "url": "", "secret": TSIG,
	})
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn a_provider_is_added_listed_edited_and_deleted_and_its_secret_never_comes_back(db: PgPool) {
	let app = app(db.clone()).await;
	let (alice, team) = ui_session(&app, "alice").await;
	let path = format!("/teams/{team}/dns-providers");

	let (s, _, body) = get_html(&app, &path, Some(&alice)).await;
	assert_eq!(s, StatusCode::OK);
	assert_contains(page_main(&body), "No DNS providers yet.");
	assert_contains(page_main(&body), "id=\"dns-form\"");

	// Several zones, split on lines and commas; the agent is not running, so the save says so.
	let (s, _, body) = post_signals(
		&app,
		&path,
		Some(&alice),
		&form(
			"internal",
			"Example.com.\ncorp.example.org, lab.example.net",
		),
	)
	.await;
	assert_eq!(s, StatusCode::OK);
	assert_contains(&body, "Saved, but not sent to");
	assert_contains(&body, "_error");
	assert_not_contains(&body, TSIG);
	assert_eq!(count(&db, "dns_providers").await, 1);

	let (_, _, body) = get_html(&app, &path, Some(&alice)).await;
	let main = page_main(&body);
	assert_contains(main, "internal");
	assert_contains(main, "example.com, corp.example.org, lab.example.net");
	assert_contains(main, "RFC 2136");
	assert_contains(main, "stored");
	assert_not_contains(main, TSIG);
	assert_not_contains(main, "c2VjcmV0");

	let id: i64 = sqlx::query_scalar("SELECT id FROM dns_providers")
		.fetch_one(&db)
		.await
		.unwrap();
	let mut edit = form("internal", "example.com");
	edit["secret"] = json!("");
	let (s, _, _) = post_signals(&app, &format!("{path}/{id}"), Some(&alice), &edit).await;
	assert_eq!(s, StatusCode::OK);
	let (version, zones): (i64, Vec<String>) =
		sqlx::query_as("SELECT version, zones FROM dns_providers")
			.fetch_one(&db)
			.await
			.unwrap();
	assert_eq!((version, zones), (2, vec!["example.com".to_owned()]));
	let stored: Vec<u8> = sqlx::query_scalar("SELECT secret FROM dns_providers")
		.fetch_one(&db)
		.await
		.unwrap();
	assert!(
		!stored.is_empty(),
		"an empty secret on an edit keeps the stored one"
	);

	let (s, _, _) = post_signals(
		&app,
		&format!("{path}/{id}/delete"),
		Some(&alice),
		&json!({}),
	)
	.await;
	assert_eq!(s, StatusCode::OK);
	assert_eq!(count(&db, "dns_providers").await, 0);
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn bad_input_is_told_and_nothing_is_stored(db: PgPool) {
	let app = app(db.clone()).await;
	let (alice, team) = ui_session(&app, "alice").await;
	let path = format!("/teams/{team}/dns-providers");

	let mut bad = form("x", "not a zone");
	let (_, _, body) = post_signals(&app, &path, Some(&alice), &bad).await;
	assert_contains(&body, "_error");
	bad = form("x", "example.com");
	bad["kind"] = json!("carrier-pigeon");
	let (_, _, body) = post_signals(&app, &path, Some(&alice), &bad).await;
	assert_contains(&body, "pick a kind of provider");
	bad = form("x", "example.com");
	bad["secret"] = json!("");
	let (_, _, body) = post_signals(&app, &path, Some(&alice), &bad).await;
	assert_contains(&body, "needs a secret");
	assert_eq!(count(&db, "dns_providers").await, 0);
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn a_stranger_gets_no_page_and_no_save(db: PgPool) {
	let app = app(db.clone()).await;
	let (_, team) = ui_session(&app, "alice").await;
	let (bob, _) = ui_session(&app, "bob").await;
	let path = format!("/teams/{team}/dns-providers");

	let (s, _, _) = get_html(&app, &path, Some(&bob)).await;
	assert_eq!(s, StatusCode::NOT_FOUND);
	// An action answers with the error in its stream, as every action of the UI does.
	let (_, _, body) = post_signals(&app, &path, Some(&bob), &form("x", "example.com")).await;
	assert_contains(&body, "_error");
	assert_eq!(count(&db, "dns_providers").await, 0);
}

fn stub_agent(state: &podkit_core::state::AppState, answer: serde_json::Value) {
	use axum::routing::{get, post};
	let health = json!({
		"version": "0.1.0", "podman_version": "6.0.0",
		"features": ["dns-providers", "dns-test"],
	});
	let app = axum::Router::new()
		.route("/v1/health", get(move || async move { axum::Json(health) }))
		.route(
			"/v1/dns-providers/{id}/test",
			post(move || async move { axum::Json(answer) }),
		)
		.route(
			"/v1/dns-providers/{id}",
			axum::routing::put(|| async { StatusCode::NO_CONTENT }),
		);
	let listener = tokio::net::UnixListener::bind(&state.config.local_agent_socket).unwrap();
	tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn a_test_shows_each_step_in_words_and_what_to_remove_when_a_record_may_be_left(db: PgPool) {
	let state = crate::tests::state(db.clone());
	stub_agent(
		&state,
		json!({
			"record": "_acme-challenge-podkit-test.example.com", "value": "v4lue",
			"left_behind": true,
			"steps": [
				{ "step": "zone", "status": "ok", "detail": "ns.example.com:53 serves the zone example.com" },
				{ "step": "publish", "status": "ok", "detail": "the name server accepted the update" },
				{ "step": "visible", "status": "ok", "detail": "ns.example.com:53 answers with the record" },
				{ "step": "remove", "status": "failed", "detail": "ns.example.com:53 refused the update: check the zone's update rule." },
				{ "step": "gone", "status": "skipped", "detail": "the removal failed" },
			],
		}),
	);
	let app = crate::routes(state).await.unwrap();
	let (alice, team) = ui_session(&app, "alice").await;
	let path = format!("/teams/{team}/dns-providers");
	let (_, _, body) =
		post_signals(&app, &path, Some(&alice), &form("internal", "example.com")).await;
	assert_not_contains(&body, "_error");
	let id: i64 = sqlx::query_scalar("SELECT id FROM dns_providers")
		.fetch_one(&db)
		.await
		.unwrap();

	let (_, _, page) = get_html(&app, &path, Some(&alice)).await;
	assert_contains(page_main(&page), &format!("{path}/{id}/test"));

	let (s, _, body) =
		post_signals(&app, &format!("{path}/{id}/test"), Some(&alice), &json!({})).await;
	assert_eq!(s, StatusCode::OK);
	assert_contains(&body, "Test of internal: failed");
	assert_contains(&body, "Find the zone: passed");
	assert_contains(&body, "Remove the record: ");
	assert_contains(&body, "failed");
	assert_contains(&body, "See that it is gone: not checked");
	assert_contains(&body, "refused the update: check the zone");
	assert_contains(&body, "may still be in the zone");
	assert_contains(&body, "v4lue");
	assert_not_contains(&body, TSIG);
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn a_test_that_cannot_run_says_why_and_a_stranger_cannot_run_one(db: PgPool) {
	let app = app(db.clone()).await;
	let (alice, team) = ui_session(&app, "alice").await;
	let (bob, _) = ui_session(&app, "bob").await;
	let path = format!("/teams/{team}/dns-providers");
	post_signals(&app, &path, Some(&alice), &form("internal", "example.com")).await;
	let id: i64 = sqlx::query_scalar("SELECT id FROM dns_providers")
		.fetch_one(&db)
		.await
		.unwrap();

	// No agent answers: the note says so, and no result card is drawn.
	let (s, _, body) =
		post_signals(&app, &format!("{path}/{id}/test"), Some(&alice), &json!({})).await;
	assert_eq!(s, StatusCode::OK);
	assert_contains(&body, "_note");
	assert_not_contains(&body, "Test of internal");

	let (_, _, body) =
		post_signals(&app, &format!("{path}/{id}/test"), Some(&bob), &json!({})).await;
	assert_not_contains(&body, "Test of internal");
	assert_eq!(
		sqlx::query_scalar::<_, i64>(
			"SELECT COUNT(*) FROM audit_events WHERE action = 'dns_provider.test'"
		)
		.fetch_one(&db)
		.await
		.unwrap(),
		0,
		"a test that did not run is not audited"
	);
}
