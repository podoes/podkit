use axum::http::StatusCode;
use podkit_core::buckets::console::{Object, Page};
use serde_json::json;

use crate::testing::{get_html, post_signals, ui_session};
use crate::tests::{PgPool, project_id, state};

#[sqlx::test(migrator = "podkit_core::db::MIGRATOR")]
async fn a_bucket_page_holds_no_key_and_is_only_the_teams_own(db: PgPool) {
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
	let form = format!("/teams/{team}/projects/{project}/production/buckets/new");
	let (status, _, body) = get_html(&app, &form, Some(&alice)).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert!(body.contains("New storage bucket"), "{body}");
	let (status, _, _) = get_html(&app, &form, Some(&bob)).await;
	assert_eq!(status, StatusCode::NOT_FOUND);

	// A bucket as the service leaves it once it runs.
	sqlx::query(
		"INSERT INTO volumes (id, environment_id, server_id, name, label, kind, standalone)
		SELECT 5001, e.id, s.id, 'podkit-vol-5001', 'media-data', 'data', TRUE FROM environments e, servers s
		WHERE e.project_id = $1 AND s.team_id = $2",
	)
	.bind(project)
	.bind(team)
	.execute(&db)
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO buckets (id, environment_id, server_id, volume_id, name, size_limit_mb,
			access_key_id, secret_key, rpc_secret, web_alias, status, used_bytes)
		SELECT 5002, environment_id, server_id, id, 'media', 10240, 'GKsecretaccessid', '\\x00',
			'\\x00', 'web-x', 'running', 1288490189 FROM volumes WHERE id = 5001",
	)
	.execute(&db)
	.await
	.unwrap();
	let one = format!("/teams/{team}/projects/{project}/buckets/5002");
	let (status, _, body) = get_html(&app, &one, Some(&alice)).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert!(body.contains("1.2 of 10 GB"), "{body}");
	assert!(body.contains("http://podkit-bucket-5002:3900"), "{body}");
	assert!(!body.contains("GKsecretaccessid"), "{body}");
	let (status, _, _) = get_html(&app, &one, Some(&bob)).await;
	assert_eq!(status, StatusCode::NOT_FOUND);

	// Public through the whole API, it can be made a backup target; a used bucket stays.
	sqlx::query("UPDATE buckets SET public = 'api', domain = 's3.example.com' WHERE id = 5002")
		.execute(&db)
		.await
		.unwrap();
	let (_, _, body) = get_html(&app, &one, Some(&alice)).await;
	assert!(body.contains("data-bind=\"bk_target\""), "{body}");

	// A file volume's page edits its content.
	let made = post_signals(
		&app,
		&format!("/teams/{team}/projects/{project}/volumes/new"),
		Some(&alice),
		&json!({ "vol_name": "nginx.conf", "vol_kind": "file", "vol_env": "", "vol_content": "x" }),
	)
	.await
	.2;
	let id: i64 = sqlx::query_scalar("SELECT id FROM volumes WHERE kind = 'file'")
		.fetch_one(&db)
		.await
		.unwrap_or_else(|e| panic!("{e}: {made}"));
	let (status, _, body) = get_html(
		&app,
		&format!("/teams/{team}/projects/{project}/volumes/{id}"),
		Some(&alice),
	)
	.await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert!(body.contains("rows=\"12\""), "{body}");
	assert!(body.contains("data-bind=\"content\""), "{body}");
}

#[test]
fn listed_objects_and_revealed_keys_offer_only_what_the_role_may_do() {
	let page = Page {
		objects: vec![Object {
			key: "a/<b>.txt".to_owned(),
			size: 3,
			modified: "never".to_owned(),
		}],
		next: Some("a b".to_owned()),
	};
	let may = super::objects_list(true, "/b", &page).into_string();
	assert!(may.contains("if (confirm("), "{may}");
	assert!(
		may.contains("href=\"/b/objects/download?key=a%2F%3Cb%3E.txt\""),
		"{may}"
	);
	assert!(may.contains(" download><span>Download"), "{may}");
	assert!(may.contains("/b/objects?after=a+b"), "{may}");
	assert!(!may.contains("<b>"), "{may}");
	let looks = super::objects_list(false, "/b", &page).into_string();
	assert!(!looks.contains("objects/delete"), "{looks}");
}
