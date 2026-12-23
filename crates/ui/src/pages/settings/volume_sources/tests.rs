use axum::http::StatusCode;

use crate::testing::{
	assert_contains, assert_not_contains, get_html, page_main, post_signals, ui_session,
};
use crate::tests::{PgPool, app, db_test};

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn the_environment_page_makes_a_tmpfs_volume_from_its_dialog(db: PgPool) {
	let app = app(db.clone()).await;
	let (alice, team) = ui_session(&app, "alice").await;
	let (status, _, body) = post_signals(
		&app,
		&format!("/teams/{team}/projects"),
		Some(&alice),
		&serde_json::json!({ "name": "shop", "slug": "shop" }),
	)
	.await;
	assert_eq!(status, StatusCode::OK, "{body}");
	let (project, environment): (i64, i64) =
		sqlx::query_as("SELECT project_id, id FROM environments LIMIT 1")
			.fetch_one(&db)
			.await
			.unwrap();

	let (_, _, page) = get_html(
		&app,
		&format!("/teams/{team}/projects/{project}"),
		Some(&alice),
	)
	.await;
	assert_contains(&page, "new-volume-dialog");
	let (status, _, body) = post_signals(
		&app,
		&format!("/teams/{team}/projects/{project}/volumes/new"),
		Some(&alice),
		// An edited number input sends a number.
		&serde_json::json!({
			"vol_name": "scratch", "vol_kind": "tmpfs", "vol_size": 32,
			"vol_env": environment.to_string(),
		}),
	)
	.await;
	assert_eq!(status, StatusCode::OK, "{body}");
	let made: (i64, String, i32) =
		sqlx::query_as("SELECT id, kind::TEXT, size_mb FROM volumes")
			.fetch_one(&db)
			.await
			.unwrap();
	assert_eq!((made.1.as_str(), made.2), ("tmpfs", 32), "{body}");
	// The environment page opens what was made.
	assert_contains(&body, &format!("/projects/{project}/volumes/{}", made.0));
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn only_the_instance_administrator_sees_the_sources(db: PgPool) {
	let app = app(db.clone()).await;
	let (alice, team) = ui_session(&app, "alice").await;
	let (bob, bobs) = ui_session(&app, "bob").await;
	let server = podkit_core::tests::server_id(&db, team).await;
	sqlx::query(
		"INSERT INTO volume_sources (id, name, server_id, root) VALUES (7, 'tank', $1, '/srv/tank')",
	)
	.bind(server)
	.execute(&db)
	.await
	.unwrap();

	let (status, _, body) =
		get_html(&app, &format!("/teams/{team}/volume-sources"), Some(&alice)).await;
	assert_eq!(status, StatusCode::OK);
	let main = page_main(&body);
	assert_contains(main, "tank");
	assert_contains(main, "/srv/tank");

	let (status, _, body) =
		get_html(&app, &format!("/teams/{bobs}/volume-sources"), Some(&bob)).await;
	assert_eq!(status, StatusCode::NOT_FOUND);
	assert_not_contains(&body, "/srv/tank");
}
