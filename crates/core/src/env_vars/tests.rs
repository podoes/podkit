//! The env var API: the bulk `.env` endpoint the command line pushes with.
//! `cargo test -p podkit-core --all-features -- env_vars_api`

use axum::Router;
use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::tests::{app, call, local_server_id, user_with_team};

/// A project with one image application in `team`; returns the env-vars URL.
async fn env_url(app: &Router, db: &PgPool, session: &str, team: i64) -> String {
	let (s, p) = call(
		app,
		"POST",
		&format!("/api/v1/teams/{team}/projects"),
		Some(session),
		Some(json!({ "name": "web", "slug": "web" })),
	)
	.await;
	assert!(s.is_success(), "create project: {s} {p}");
	let p = p["id"].as_i64().unwrap();
	let server = local_server_id(db, team).await;
	let (s, a) = call(
		app,
		"POST",
		&format!("/api/v1/teams/{team}/projects/{p}/applications"),
		Some(session),
		Some(json!({
			"name": "Whoami", "slug": "whoami", "server_id": server,
			"image": "traefik/whoami:v1", "container_port": 80,
		})),
	)
	.await;
	assert!(s.is_success(), "create application: {s} {a}");
	format!(
		"/api/v1/teams/{team}/projects/{p}/applications/{}/env-vars",
		a["id"].as_i64().unwrap()
	)
}

fn keys(list: &Value) -> Vec<&str> {
	list.as_array()
		.unwrap()
		.iter()
		.map(|v| v["key"].as_str().unwrap())
		.collect()
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn env_vars_api_bulk_sets_the_good_lines_and_names_the_bad_ones(db: PgPool) {
	let app = app(db.clone()).await;
	let (session, team) = user_with_team(&app, "alice").await;
	let url = env_url(&app, &db, &session, team).await;
	let t = Some(session.as_str());

	let text = "# comment\nONE=1\nnot a pair HUSH\nexport TWO=\"two words\"\n1BAD=x\n";
	let (s, out) = call(
		&app,
		"POST",
		&format!("{url}/bulk"),
		t,
		Some(json!({ "text": text })),
	)
	.await;
	assert_eq!(s, StatusCode::OK, "{out}");
	assert_eq!(out["saved"], json!(2));
	let lines: Vec<i64> = out["errors"]
		.as_array()
		.unwrap()
		.iter()
		.map(|e| e["line"].as_i64().unwrap())
		.collect();
	assert_eq!(lines, [3, 5]);
	// Neither a value nor a bad line's content comes back.
	assert!(!out.to_string().contains("HUSH") && !out.to_string().contains("two words"));

	// A second push replaces values and leaves keys it does not name alone.
	let (s, _) = call(
		&app,
		"POST",
		&format!("{url}/bulk"),
		t,
		Some(json!({ "text": "TWO=2\nTHREE=3" })),
	)
	.await;
	assert_eq!(s, StatusCode::OK);
	let (_, list) = call(&app, "GET", &url, t, None).await;
	assert_eq!(keys(&list), ["ONE", "THREE", "TWO"]);
	assert!(!list.to_string().contains("\"value\""), "{list}");
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn env_vars_api_bulk_needs_the_write_scope(db: PgPool) {
	let app = app(db.clone()).await;
	let (session, team) = user_with_team(&app, "alice").await;
	let url = env_url(&app, &db, &session, team).await;
	let (s, made) = call(
		&app,
		"POST",
		&format!("/api/v1/teams/{team}/api-tokens"),
		Some(&session),
		Some(json!({ "name": "ci", "scopes": ["read", "deploy"] })),
	)
	.await;
	assert_eq!(s, StatusCode::OK, "{made}");
	let token = made["secret"].as_str().unwrap();
	let (s, body) = call(
		&app,
		"POST",
		&format!("{url}/bulk"),
		Some(token),
		Some(json!({ "text": "A=1" })),
	)
	.await;
	assert_eq!(s, StatusCode::FORBIDDEN, "{body}");
	assert_eq!(crate::tests::count(&db, "env_vars").await, 0);
}

/// The audit rows of `env.reveal`, as whole text.
async fn reveals(db: &PgPool) -> Vec<String> {
	sqlx::query_scalar("SELECT to_jsonb(a)::text FROM audit_events a WHERE action = 'env.reveal'")
		.fetch_all(db)
		.await
		.unwrap()
}

async fn token(app: &Router, session: &str, team: i64, name: &str, scopes: Value) -> String {
	let (s, made) = call(
		app,
		"POST",
		&format!("/api/v1/teams/{team}/api-tokens"),
		Some(session),
		Some(json!({ "name": name, "scopes": scopes })),
	)
	.await;
	assert!(s.is_success(), "{s} {made}");
	made["secret"].as_str().unwrap().to_owned()
}

/// A team with an application whose variables are a literal, a database reference and a secret
/// reference; the app, its owner's session, the team and the `resolved` URL.
async fn revealable(db: &PgPool) -> (Router, String, i64, String) {
	let app = app(db.clone()).await;
	let (session, team) = user_with_team(&app, "alice").await;
	let url = env_url(&app, db, &session, team).await;
	let project: i64 = url.split('/').nth(6).unwrap().parse().unwrap();
	let (s, out) = call(
		&app,
		"POST",
		&format!("/api/v1/teams/{team}/projects/{project}/databases"),
		Some(&session),
		Some(json!({ "name": "pg", "engine": "postgres",
			"server_id": local_server_id(db, team).await })),
	)
	.await;
	assert!(s.is_success(), "{s} {out}");
	let (s, out) = call(
		&app,
		"POST",
		&format!("{url}/bulk"),
		Some(&session),
		Some(json!({ "text": "PLAIN=hunter2\nHOST=${{db.pg.name}}\n" })),
	)
	.await;
	assert!(s.is_success(), "{s} {out}");
	let (s, out) = call(
		&app,
		"POST",
		&url,
		Some(&session),
		Some(json!({ "key": "VAULTED", "value": "${{secret.vault.app/key}}" })),
	)
	.await;
	assert!(s.is_success(), "{s} {out}");
	(app, session, team, format!("{url}/resolved"))
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn env_vars_api_resolved_needs_a_token_with_read_sensitive(db: PgPool) {
	let (app, session, team, resolved) = revealable(&db).await;
	// A secret reference has a refusal of its own; a literal value has only this one.
	sqlx::query("DELETE FROM env_vars WHERE key = 'VAULTED'")
		.execute(&db)
		.await
		.unwrap();
	let narrow = token(
		&app,
		&session,
		team,
		"narrow",
		json!(["read", "write", "exec"]),
	)
	.await;
	let (s, out) = call(&app, "GET", &resolved, Some(&narrow), None).await;
	assert_eq!(s, StatusCode::FORBIDDEN, "{out}");
	assert!(out.to_string().contains("read:sensitive"), "{out}");
	assert!(!out.to_string().contains("hunter2"), "{out}");
	assert!(reveals(&db).await.is_empty());
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn env_vars_api_resolved_needs_an_owner_who_may_update_variables(db: PgPool) {
	let (app, session, team, resolved) = revealable(&db).await;
	let bob = crate::tests::signup(&app, "bob").await;
	crate::tests::join_by_invite(&app, &session, team, &bob, "bob@example.com", 2).await;
	let bobs = token(&app, &bob, team, "bobs", json!(["read:sensitive"])).await;
	let (s, out) = call(&app, "GET", &resolved, Some(&bobs), None).await;
	assert_eq!(s, StatusCode::FORBIDDEN, "{out}");
	assert!(!out.to_string().contains("hunter2"), "{out}");
	assert!(reveals(&db).await.is_empty());
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn env_vars_api_resolved_answers_values_and_audits_every_call(db: PgPool) {
	let (app, session, team, resolved) = revealable(&db).await;
	let may = token(&app, &session, team, "may", json!(["read:sensitive"])).await;
	for calls in 1..=2 {
		let (s, out) = call(&app, "GET", &resolved, Some(&may), None).await;
		assert_eq!(s, StatusCode::OK, "{out}");
		assert_eq!(out["variables"]["PLAIN"], json!("hunter2"));
		assert_eq!(out["variables"]["HOST"], json!("podkit"));
		assert_eq!(out["variables"].get("VAULTED"), None);
		assert_eq!(out["unresolved"], json!(["VAULTED"]));
		let rows = reveals(&db).await;
		assert_eq!(rows.len(), calls);
		assert!(
			rows[0].contains("PLAIN") && !rows[0].contains("hunter2"),
			"{rows:?}"
		);
	}
}
