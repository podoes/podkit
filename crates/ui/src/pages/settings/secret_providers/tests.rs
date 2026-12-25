use axum::http::StatusCode;
use serde_json::json;

use crate::testing::{assert_contains, assert_not_contains, get_html, page_main, ui_session};
use crate::tests::{PgPool, app, db_test};
use podkit_core::tests::browser::post_signals;

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn secret_providers_page_is_the_teams_and_offers_the_form(db: PgPool) {
	let app = app(db).await;
	let (alice, team) = ui_session(&app, "alice").await;
	let (bob, _) = ui_session(&app, "bob").await;
	let url = format!("/teams/{team}/settings/secret-providers");
	let (status, _, body) = get_html(&app, &url, Some(&alice)).await;
	assert_eq!(status, StatusCode::OK);
	let main = page_main(&body);
	assert_contains(main, "No secret providers yet.");
	assert_contains(main, "${{secret.vault.payments/stripe:key}}");
	assert_contains(main, "@post(");
	assert_not_contains(main, "Coming later");
	assert_eq!(
		get_html(&app, &url, Some(&bob)).await.0,
		StatusCode::NOT_FOUND
	);
	assert_ne!(get_html(&app, &url, None).await.0, StatusCode::OK);
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn secret_providers_form_saves_assignments_and_the_editor_suggests_names_only(db: PgPool) {
	let router = app(db.clone()).await;
	let (alice, team) = ui_session(&router, "alice").await;
	let base = format!("/teams/{team}/settings/secret-providers");
	let (status, _, body) = post_signals(
		&router,
		&format!("/teams/{team}/projects"),
		Some(&alice),
		&json!({ "name": "shop", "slug": "shop" }),
	)
	.await;
	assert_eq!(status, StatusCode::OK, "{body}");
	let project: i64 = sqlx::query_scalar("SELECT id FROM projects WHERE slug = 'shop'")
		.fetch_one(&db)
		.await
		.unwrap();
	let mut used = serde_json::Map::new();
	used.insert(format!("p{project}"), json!(true));
	let form = json!({
		"name": "vault", "kind": "vault", "url": "http://127.0.0.1:1", "auth": "token",
		"credential": "super-secret-token", "used": used,
	});
	let (_, _, body) = post_signals(&router, &base, Some(&alice), &form).await;
	assert_contains(&body, "connection test failed: the provider did not answer");
	let assigned: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM secret_provider_assignments")
		.fetch_one(&db)
		.await
		.unwrap();
	assert_eq!(assigned, 1);
	let (_, _, page) = get_html(&router, &base, Some(&alice)).await;
	assert_contains(&page, "the provider did not answer");
	assert_not_contains(&page, "super-secret-token");

	let suggest = format!("{base}/suggest?signal=env_value&input=env-value");
	for (typed, offered) in [
		("hunter2 ${{sec", "<span>secret.</span></button>"),
		("hunter2 ${{secret.va", "<span>vault</span></button>"),
		("hunter2 ${{secret.vault.x}} done", "></ul>"),
	] {
		let signals = json!({ "env_value": typed });
		let (status, _, body) = post_signals(&router, &suggest, Some(&alice), &signals).await;
		assert_eq!(status, StatusCode::OK);
		assert_contains(&body, offered);
		assert_not_contains(&body, "hunter2");
	}
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn secret_providers_change_shows_on_the_variables_tab_without_asking_on_load(db: PgPool) {
	let router = app(db.clone()).await;
	let (alice, team) = ui_session(&router, "alice").await;
	post_signals(
		&router,
		&format!("/teams/{team}/projects"),
		Some(&alice),
		&json!({ "name": "shop", "slug": "shop" }),
	)
	.await;
	let project: i64 = sqlx::query_scalar("SELECT id FROM projects WHERE slug = 'shop'")
		.fetch_one(&db)
		.await
		.unwrap();
	let server = podkit_core::tests::server_id(&db, team).await;
	podkit_core::tests::seed_application_on(&db, project, server).await;
	sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
		"INSERT INTO deployments (id, application_id, status) VALUES (1, 5002, 'running');
		INSERT INTO secret_providers (id, team_id, name, kind, config)
			VALUES (1, {team}, 'vault', 'vault', 'x');
		INSERT INTO deployment_secret_refs (deployment_id, provider_id, ref, mac)
			VALUES (1, 1, 'app:key', 'old');
		INSERT INTO application_secret_checks
			(application_id, checked_at, deployment_id, changed)
			VALUES (5002, NOW(), 1, ARRAY['vault.app:key'])"
	)))
	.execute(&db)
	.await
	.unwrap();
	let url = format!("/teams/{team}/projects/{project}/apps/5002/env");
	let (status, _, page) = get_html(&router, &url, Some(&alice)).await;
	assert_eq!(status, StatusCode::OK);
	assert_contains(&page, "A secret changed since this deploy");
	assert_contains(&page, "vault.app:key");
	// The new check is a request of its own, made after the page is there.
	assert_contains(&page, "data-init");
	assert_contains(&page, "env/secrets");
}
