//! Default limits for new teams, and limits required on resources.
//! `cargo test -p podkit-core --lib -- quotas::defaults_tests`.

use std::collections::BTreeMap;

use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::QuotaKind;
use super::defaults;
use super::required::{Required, required};
use super::service;
use super::tests::{Fx, fx};
use crate::ids::{TeamId, UserId};
use crate::tests::{call, count, db_test, scalar, server_id, user_id, user_with_team};

/// What a fresh install gives a team that is not the administrator's.
const FACTORY: [(&str, i64); 9] = [
	("applications", 10),
	("build_minutes", 300),
	("cpu_millis", 2_000),
	("databases", 3),
	("disk_mb", 20_480),
	("gpus", 0),
	("memory_mb", 4_096),
	("model_tokens", 0),
	("models", 0),
];

type Stored = BTreeMap<String, (i64, String)>;

/// A second user, and a team of theirs in the same instance, with a project and a server.
pub(super) async fn bob(f: &Fx) -> Fx {
	let (token, team) = user_with_team(&f.app, "bob").await;
	let (s, project) = call(
		&f.app,
		"POST",
		&format!("/api/v1/teams/{team}/projects"),
		Some(&token),
		Some(json!({ "name": "web", "slug": "web" })),
	)
	.await;
	assert!(s.is_success(), "{project}");
	Fx {
		state: f.state.clone(),
		app: f.app.clone(),
		db: f.db.clone(),
		token,
		team,
		user: UserId(user_id(&f.db, "bob").await),
		project: project["id"].as_i64().unwrap(),
		server: server_id(&f.db, team).await,
	}
}

/// The administrator (`admin`) sets limits on `team`, a team they are not a member of.
pub(super) async fn limit(admin: &Fx, team: &Fx, changes: &[(QuotaKind, Option<i64>)]) {
	service::set_limits(&admin.state, admin.user, team.team(), changes)
		.await
		.expect("the administrator may");
}

async fn stored(db: &PgPool, team: i64) -> Stored {
	let rows: Vec<(String, i64, String)> =
		sqlx::query_as("SELECT kind, hard_limit, source FROM team_quotas WHERE team_id = $1")
			.bind(team)
			.fetch_all(db)
			.await
			.unwrap();
	rows.into_iter().map(|(k, l, s)| (k, (l, s))).collect()
}

pub(super) async fn limits_of(f: &Fx, id: i64, table: &str) -> (Option<i32>, Option<f32>) {
	let sql = match table {
		"applications" => "SELECT memory_limit_mb, cpu_limit FROM applications WHERE id = $1",
		"databases" => "SELECT memory_limit_mb, cpu_limit FROM databases WHERE id = $1",
		_ => panic!("no limits on {table}"),
	};
	sqlx::query_as(sql).bind(id).fetch_one(&f.db).await.unwrap()
}

fn factory() -> Stored {
	FACTORY
		.iter()
		.map(|&(k, l)| (k.to_owned(), (l, "default".to_owned())))
		.collect()
}

pub(super) fn app_body(extra: &Value) -> Value {
	let mut body = json!({
		"name": "web", "slug": "web", "repo_url": "https://github.com/traefik/whoami",
		"git_ref": "master", "container_port": 80,
	});
	body.as_object_mut()
		.unwrap()
		.extend(extra.as_object().unwrap().clone());
	body
}

// --- defaults for new teams ------------------------------------------------------------------

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn quotas_a_team_made_by_someone_else_gets_exactly_the_factory_defaults(db: PgPool) {
	let f = fx(db).await;
	let b = bob(&f).await;
	assert_eq!(stored(&f.db, b.team).await, factory());
	assert!(
		stored(&f.db, f.team).await.is_empty(),
		"the administrator's team has no limits"
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn quotas_changing_the_defaults_reaches_only_teams_made_after(db: PgPool) {
	let f = fx(db).await;
	let b = bob(&f).await;
	let (s, body) = call(
		&f.app,
		"PUT",
		"/api/v1/instance/quota-defaults",
		Some(&f.token),
		Some(json!({
			"limits": { "applications": 2, "models": null, "stacks": 1 },
			"container": { "cpu_millis": 250, "memory_mb": 256 },
		})),
	)
	.await;
	assert_eq!(s, StatusCode::OK, "{body}");
	assert_eq!(body["limits"]["applications"], 2);
	assert_eq!(body["limits"]["models"], Value::Null);
	assert_eq!(body["limits"]["stacks"], 1);
	assert_eq!(body["limits"]["databases"], 3, "what was left out stays");
	assert_eq!(
		body["container"],
		json!({
			"cpu_millis": 250, "memory_mb": 256, "build_cpu_millis": 2000, "build_memory_mb": 4096,
		})
	);

	assert_eq!(
		stored(&f.db, b.team).await,
		factory(),
		"a team that exists keeps its own"
	);

	let (_, carol) = user_with_team(&f.app, "carol").await;
	let team = stored(&f.db, carol).await;
	assert_eq!(team["applications"].0, 2);
	assert_eq!(team["stacks"].0, 1);
	assert!(!team.contains_key("models"), "unlimited is no row");
	assert_eq!(team["databases"].0, 3);

	let (s, now) = call(
		&f.app,
		"GET",
		"/api/v1/instance/quota-defaults",
		Some(&f.token),
		None,
	)
	.await;
	assert_eq!(s, StatusCode::OK);
	assert_eq!(now, body);
	assert_eq!(
		scalar(
			&f.db,
			"SELECT COUNT(*) FROM audit_events WHERE action = 'quota.defaults'",
			None
		)
		.await,
		1
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn quotas_only_the_administrator_reads_or_writes_the_defaults(db: PgPool) {
	let f = fx(db).await;
	let b = bob(&f).await;
	for (method, body) in [
		("GET", None),
		("PUT", Some(json!({ "limits": { "applications": 999 } }))),
	] {
		let (s, _) = call(
			&f.app,
			method,
			"/api/v1/instance/quota-defaults",
			Some(&b.token),
			body.clone(),
		)
		.await;
		assert_eq!(s, StatusCode::FORBIDDEN, "{method}");
		let (s, _) = call(
			&f.app,
			method,
			"/api/v1/instance/quota-defaults",
			None,
			body,
		)
		.await;
		assert!(s.is_client_error(), "{method} without a token: {s}");
	}
	let now = defaults::load(&f.db).await.unwrap();
	assert_eq!(now.limits[&QuotaKind::Applications], 10);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn quotas_the_defaults_refuse_nonsense(db: PgPool) {
	let f = fx(db).await;
	for body in [
		json!({ "limits": { "applications": -1 } }),
		json!({ "limits": { "widgets": 1 } }),
		json!({ "container": { "cpu_millis": 0 } }),
		json!({ "container": { "memory_mb": 8 } }),
	] {
		let (s, response) = call(
			&f.app,
			"PUT",
			"/api/v1/instance/quota-defaults",
			Some(&f.token),
			Some(body.clone()),
		)
		.await;
		assert_eq!(s, StatusCode::BAD_REQUEST, "{body}: {response}");
	}
	assert_eq!(count(&f.db, "instance_settings").await, 0);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn quotas_the_usage_page_says_where_each_limit_came_from(db: PgPool) {
	let f = fx(db).await;
	let b = bob(&f).await;
	let source_of = |body: &Value, kind: &str| {
		body["quotas"]
			.as_array()
			.unwrap()
			.iter()
			.find(|q| q["kind"] == kind)
			.unwrap()["source"]
			.clone()
	};
	let path = format!("{}/usage", b.base());
	let usage = || call(&f.app, "GET", &path, Some(&b.token), None);
	let (s, body) = usage().await;
	assert_eq!(s, StatusCode::OK);
	assert_eq!(source_of(&body, "applications"), "default");
	assert_eq!(source_of(&body, "stacks"), Value::Null);

	limit(&f, &b, &[(QuotaKind::Applications, Some(25))]).await;
	let (_, body) = usage().await;
	assert_eq!(source_of(&body, "applications"), "admin");
	assert_eq!(source_of(&body, "databases"), "default");
}

// --- limits required on resources ------------------------------------------------------------

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn quotas_an_application_made_without_limits_in_a_limited_team_gets_the_default(db: PgPool) {
	let f = fx(db).await;
	let b = bob(&f).await;
	let (s, body) = b.create_app("plain", json!({})).await;
	assert_eq!(s, StatusCode::OK, "{body}");
	let id = body["id"].as_i64().unwrap();
	assert_eq!(
		limits_of(&b, id, "applications").await,
		(Some(512), Some(0.5))
	);

	// A limit the request names is kept, and a half-named one is completed.
	let (_, body) = b
		.create_app("named", json!({ "memory_limit_mb": 1024 }))
		.await;
	let id = body["id"].as_i64().unwrap();
	assert_eq!(
		limits_of(&b, id, "applications").await,
		(Some(1024), Some(0.5))
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn quotas_the_administrator_picks_the_default_container_limit(db: PgPool) {
	let f = fx(db).await;
	let b = bob(&f).await;
	defaults::save(
		&f.state,
		f.user,
		defaults::Change {
			cpu_millis: Some(1_500),
			memory_mb: Some(2_048),
			..Default::default()
		},
	)
	.await
	.unwrap();
	let (_, body) = b.create_app("plain", json!({})).await;
	let id = body["id"].as_i64().unwrap();
	assert_eq!(
		limits_of(&b, id, "applications").await,
		(Some(2_048), Some(1.5))
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn quotas_a_team_with_either_limit_is_asked_for_both(db: PgPool) {
	let f = fx(db).await;
	// The administrator's own team has no limits at all.
	let (s, body) = f.create_app("plain", json!({})).await;
	assert_eq!(s, StatusCode::OK, "{body}");
	let id = body["id"].as_i64().unwrap();
	assert_eq!(limits_of(&f, id, "applications").await, (None, None));
	// A team limited on memory only still gets both limits: a container without a CPU limit
	// is not one the guard lets start.
	f.limit(&[(QuotaKind::MemoryMb, Some(8_192))]).await;
	let (_, body) = f.create_app("mem", json!({})).await;
	let id = body["id"].as_i64().unwrap();
	assert_eq!(
		limits_of(&f, id, "applications").await,
		(Some(512), Some(0.5))
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn quotas_taking_a_limit_away_in_a_limited_team_is_refused(db: PgPool) {
	let f = fx(db).await;
	let b = bob(&f).await;
	let (_, app) = b
		.create_app("web", json!({ "memory_limit_mb": 1024, "cpu_limit": 1.0 }))
		.await;
	let id = app["id"].as_i64().unwrap();
	let path = format!("{}/projects/{}/applications/{id}", b.base(), b.project);
	let patch = |extra: Value| {
		call(
			&f.app,
			"PATCH",
			&path,
			Some(&b.token),
			Some(app_body(&extra)),
		)
	};

	let (s, body) = patch(json!({ "memory_limit_mb": 1024 })).await;
	assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
	assert_eq!(
		body["error"],
		"This team has a CPU or memory limit, so set a CPU limit on the application."
	);
	let (s, body) = patch(json!({ "cpu_limit": 1.0 })).await;
	assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
	assert_eq!(
		body["error"],
		"This team has a CPU or memory limit, so set a memory limit on the application."
	);
	assert_eq!(
		limits_of(&b, id, "applications").await,
		(Some(1024), Some(1.0))
	);

	// Changing them is fine.
	let (s, body) = patch(json!({ "memory_limit_mb": 2048, "cpu_limit": 2.0 })).await;
	assert_eq!(s, StatusCode::OK, "{body}");
	assert_eq!(
		limits_of(&b, id, "applications").await,
		(Some(2048), Some(2.0))
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn quotas_an_older_application_without_limits_gets_the_default_when_it_is_saved(db: PgPool) {
	let f = fx(db).await;
	let b = bob(&f).await;
	// It was made before the team had a limit.
	sqlx::query("DELETE FROM team_quotas WHERE team_id = $1")
		.bind(b.team)
		.execute(&b.db)
		.await
		.unwrap();
	let (_, app) = b.create_app("old", json!({})).await;
	let id = app["id"].as_i64().unwrap();
	assert_eq!(limits_of(&b, id, "applications").await, (None, None));
	limit(
		&f,
		&b,
		&[
			(QuotaKind::CpuMillis, Some(2_000)),
			(QuotaKind::MemoryMb, Some(4_096)),
		],
	)
	.await;
	let (s, body) = call(
		&f.app,
		"PATCH",
		&format!("{}/projects/{}/applications/{id}", b.base(), b.project),
		Some(&b.token),
		Some(app_body(&json!({ "name": "old", "slug": "old" }))),
	)
	.await;
	assert_eq!(s, StatusCode::OK, "{body}");
	assert_eq!(
		limits_of(&b, id, "applications").await,
		(Some(512), Some(0.5))
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn quotas_a_database_gets_the_default_and_cannot_lose_it(db: PgPool) {
	let f = fx(db).await;
	let b = bob(&f).await;
	let (s, body) = call(
		&f.app,
		"POST",
		&format!("{}/projects/{}/databases", b.base(), b.project),
		Some(&b.token),
		Some(json!({ "name": "orders", "engine": "postgres", "server_id": b.server })),
	)
	.await;
	assert!(s.is_success(), "{body}");
	let id = body["id"].as_i64().unwrap();
	assert_eq!(limits_of(&b, id, "databases").await, (Some(512), Some(0.5)));

	let settings = format!(
		"{}/projects/{}/databases/{id}/settings",
		b.base(),
		b.project
	);
	let (s, body) = call(
		&f.app,
		"PUT",
		&settings,
		Some(&b.token),
		Some(json!({ "memory_limit_mb": 512 })),
	)
	.await;
	assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
	assert_eq!(
		body["error"],
		"This team has a CPU or memory limit, so set a CPU limit on the database."
	);
	let (s, body) = call(
		&f.app,
		"PUT",
		&settings,
		Some(&b.token),
		Some(json!({ "memory_limit_mb": 1024, "cpu_limit": 1.0 })),
	)
	.await;
	assert!(s.is_success(), "{body}");
	assert_eq!(
		limits_of(&b, id, "databases").await,
		(Some(1024), Some(1.0))
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn quotas_the_default_counts_against_the_quota(db: PgPool) {
	let f = fx(db).await;
	let b = bob(&f).await;
	limit(&f, &b, &[(QuotaKind::MemoryMb, Some(600))]).await;
	let (s, _) = b.create_app("one", json!({})).await;
	assert_eq!(s, StatusCode::OK);
	let (s, body) = b.create_app("two", json!({})).await;
	assert_eq!(s, StatusCode::PAYMENT_REQUIRED, "{body}");
	assert!(
		body["error"]
			.as_str()
			.unwrap()
			.contains("512 MB in use, 600 MB allowed, and this needs 512 MB more"),
		"{body}"
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn quotas_nothing_is_required_of_a_team_without_cpu_or_memory_limits(db: PgPool) {
	let f = fx(db).await;
	let b = bob(&f).await;
	sqlx::query(
		"DELETE FROM team_quotas WHERE team_id = $1 AND kind IN ('cpu_millis', 'memory_mb')",
	)
	.bind(b.team)
	.execute(&b.db)
	.await
	.unwrap();
	let (s, body) = b.create_app("free", json!({})).await;
	assert_eq!(s, StatusCode::OK, "{body}");
	let id = body["id"].as_i64().unwrap();
	assert_eq!(limits_of(&b, id, "applications").await, (None, None));
	assert_eq!(
		required(&b.db, TeamId(b.team)).await.unwrap(),
		Required::NONE
	);
}

// --- the other ways in -----------------------------------------------------------------------

fn infra_file(server: &str) -> String {
	format!(
		r#"version = 1

[projects.shop]
name = "Shop"

[projects.shop.environments.production]
name = "production"

[projects.shop.environments.production.apps.cache]
server = "{server}"
slug = "cache"
image = "redis:7"
port = 6379

[projects.shop.environments.production.apps.sized]
server = "{server}"
slug = "sized"
image = "redis:7"
port = 6380
memory_mb = 1024
cpu = 0.75

[projects.shop.environments.production.databases.main]
server = "{server}"
engine = "postgres"
"#
	)
}

async fn server_name(f: &Fx) -> String {
	sqlx::query_scalar("SELECT name FROM servers WHERE id = $1")
		.bind(f.server)
		.fetch_one(&f.db)
		.await
		.unwrap()
}

async fn limits_by_name(f: &Fx, table: &str, name: &str) -> (Option<i32>, Option<f32>) {
	let sql = match table {
		"applications" => {
			"SELECT memory_limit_mb, cpu_limit FROM applications WHERE slug = $1 AND project_id IN (SELECT id FROM projects WHERE team_id = $2)"
		}
		_ => {
			"SELECT memory_limit_mb, cpu_limit FROM databases WHERE name = $1 AND project_id IN (SELECT id FROM projects WHERE team_id = $2)"
		}
	};
	sqlx::query_as(sql)
		.bind(name)
		.bind(f.team)
		.fetch_one(&f.db)
		.await
		.unwrap()
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn quotas_apply_from_a_file_fills_the_limits_and_a_second_apply_changes_nothing(db: PgPool) {
	let f = fx(db).await;
	let b = bob(&f).await;
	let file = infra_file(&server_name(&b).await);
	let path = format!("{}/projects/{}/apply", b.base(), b.project);
	let apply = || {
		call(
			&f.app,
			"POST",
			&path,
			Some(&b.token),
			Some(json!({ "file": file, "secrets": {} })),
		)
	};
	let (s, body) = apply().await;
	assert_eq!(s, StatusCode::OK, "{body}");
	assert!(body["report"]["failed"].is_null(), "{body}");
	assert_eq!(
		limits_by_name(&b, "applications", "cache").await,
		(Some(512), Some(0.5))
	);
	assert_eq!(
		limits_by_name(&b, "applications", "sized").await,
		(Some(1024), Some(0.75))
	);
	assert_eq!(
		limits_by_name(&b, "databases", "main").await,
		(Some(512), Some(0.5))
	);
	let (s, again) = apply().await;
	assert_eq!(s, StatusCode::OK, "{again}");
	assert!(
		again["report"]["applied"].as_array().unwrap().is_empty(),
		"the filled limits are what the file says: {again}"
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn quotas_an_import_makes_projects_whose_resources_carry_limits(db: PgPool) {
	let f = fx(db).await;
	let b = bob(&f).await;
	let file = infra_file(&server_name(&b).await).replace("projects.shop", "projects.copy");
	let (s, body) = call(
		&f.app,
		"POST",
		&format!("/api/v1/teams/{}/import/apply", b.team),
		Some(&b.token),
		Some(json!({ "file": file, "secrets": {} })),
	)
	.await;
	assert_eq!(s, StatusCode::OK, "{body}");
	assert_eq!(
		limits_by_name(&b, "applications", "cache").await,
		(Some(512), Some(0.5))
	);
	assert_eq!(
		limits_by_name(&b, "databases", "main").await,
		(Some(512), Some(0.5))
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn quotas_an_environment_clone_copies_a_limit_that_was_never_set(db: PgPool) {
	let f = fx(db).await;
	let b = bob(&f).await;
	sqlx::query("DELETE FROM team_quotas WHERE team_id = $1")
		.bind(b.team)
		.execute(&b.db)
		.await
		.unwrap();
	crate::tests::seed_application_on(&b.db, b.project, b.server).await;
	limit(
		&f,
		&b,
		&[
			(QuotaKind::CpuMillis, Some(8_000)),
			(QuotaKind::MemoryMb, Some(8_192)),
		],
	)
	.await;
	let environment: i64 = sqlx::query_scalar("SELECT id FROM environments WHERE project_id = $1")
		.bind(b.project)
		.fetch_one(&b.db)
		.await
		.unwrap();
	let (s, body) = call(
		&f.app,
		"POST",
		&format!(
			"{}/projects/{}/environments/{environment}/clone",
			b.base(),
			b.project
		),
		Some(&b.token),
		Some(json!({ "name": "pr-1", "slug": "pr-1" })),
	)
	.await;
	assert!(s.is_success(), "{s} {body}");
	let copies: Vec<(Option<i32>, Option<f32>)> = sqlx::query_as(
		"SELECT memory_limit_mb, cpu_limit FROM applications a JOIN environments e ON e.id = a.environment_id
		WHERE e.project_id = $1 AND e.slug = 'pr-1'",
	)
	.bind(b.project)
	.fetch_all(&b.db)
	.await
	.unwrap();
	assert_eq!(copies, [(Some(512), Some(0.5))]);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn quotas_a_model_without_a_memory_limit_is_refused_in_a_limited_team(db: PgPool) {
	let f = fx(db).await;
	let b = bob(&f).await;
	let file = crypto::generate_id();
	sqlx::query(
		"INSERT INTO model_files
			(id, team_id, server_id, repo, revision, selection, total_bytes, downloaded_bytes, status, volume_name)
		VALUES ($1, $2, $3, 'acme/open', 'main', '{\"include\":[],\"files\":[\"q.gguf\"]}', 2000000000, 2000000000, 'ready', $4)",
	)
	.bind(file)
	.bind(b.team)
	.bind(b.server)
	.bind(format!("model-files-{file}"))
	.execute(&b.db)
	.await
	.unwrap();
	let (s, body) = call(
		&f.app,
		"POST",
		&format!("{}/projects/{}/models", b.base(), b.project),
		Some(&b.token),
		Some(json!({ "name": "Qwen", "model_files_id": file, "engine": "llama_cpu" })),
	)
	.await;
	assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
	assert_eq!(
		body["error"],
		"This team has a CPU or memory limit, so set a memory limit on the model."
	);
	assert_eq!(count(&b.db, "models").await, 0);
}
