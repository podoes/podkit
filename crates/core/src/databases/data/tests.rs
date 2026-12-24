//! `cargo test -p podkit-core --lib -- databases::data`. The live one, which runs the real agent
//! against real databases, is in `live`.

use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use proto::Engine;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::sql;
use super::{ColumnKind, decrypt_credentials};
use crate::ids::DatabaseId;
use crate::state::AppState;
use crate::tests::{call, db_test, server_id, signup, state, team_role, user_id, user_with_team};

mod live;

#[test]
fn a_name_cannot_end_its_quotes() {
	for (engine, name, quoted) in [
		(
			Engine::Postgres,
			"a\"; DROP TABLE t; --",
			"\"a\"\"; DROP TABLE t; --\"",
		),
		(
			Engine::Mysql,
			"a`; DROP TABLE t; --",
			"`a``; DROP TABLE t; --`",
		),
		(Engine::Postgres, "\\! id", "\"\\! id\""),
	] {
		assert_eq!(sql::ident(engine, name).unwrap(), quoted);
	}
	assert!(sql::ident(Engine::Postgres, "").is_err());
	assert!(sql::ident(Engine::Mysql, "a\0b").is_err());
}

#[test]
fn a_value_cannot_end_its_quotes() {
	let value = |engine, kind, text| sql::value(engine, kind, Some(text));
	assert_eq!(
		value(Engine::Postgres, ColumnKind::Text, "a\\' OR 1=1 --").unwrap(),
		"E'a\\\\'' OR 1=1 --'"
	);
	assert_eq!(
		value(Engine::Mysql, ColumnKind::Text, "' OR 1").unwrap(),
		"CONVERT(X'27204f522031' USING utf8mb4)"
	);
	// A MySQL number stays exact, and only a number is one.
	assert_eq!(
		value(Engine::Mysql, ColumnKind::Number, "-9007199254740993").unwrap(),
		"-9007199254740993"
	);
	for text in ["1 OR 1", "", "1.", "--1", "1e5"] {
		assert!(
			value(Engine::Mysql, ColumnKind::Number, text).is_err(),
			"{text}"
		);
	}
	assert!(value(Engine::Postgres, ColumnKind::Text, "a\0").is_err());
	assert_eq!(
		sql::value(Engine::Mysql, ColumnKind::Text, None).unwrap(),
		"NULL"
	);
}

/// What the stub agent was asked to run, and whether as a write.
#[derive(Default)]
struct Agent {
	asked: Mutex<Vec<(bool, String)>>,
	old: Mutex<bool>,
	/// Rows a write matches.
	matched: Mutex<u64>,
}

fn cells(values: &[Option<&str>]) -> Value {
	json!(
		values
			.iter()
			.map(|v| json!({ "value": v }))
			.collect::<Vec<_>>()
	)
}

fn serve_agent(state: &AppState) -> Arc<Agent> {
	let agent = Arc::new(Agent::default());
	*agent.matched.lock().unwrap() = 1;
	let app = Router::new()
		.route(
			"/v1/health",
			get(|State(a): State<Arc<Agent>>| async move {
				let features = if *a.old.lock().unwrap() {
					vec![]
				} else {
					vec![proto::data::FEATURE_DATA_VIEW]
				};
				Json(json!({ "version": "0.2.0", "podman_version": "5", "features": features }))
			}),
		)
		.route(
			"/v1/containers/{id}/data",
			post(
				|State(a): State<Arc<Agent>>, Json(body): Json<Value>| async move {
					let query = body["sql"].as_str().unwrap().to_owned();
					let write = body["write"].as_bool().unwrap();
					a.asked.lock().unwrap().push((write, query.clone()));
					if write {
						return Json(json!({
							"columns": [], "rows": [], "truncated": false,
							"matched": *a.matched.lock().unwrap(),
						}))
						.into_response();
					}
					if query == "DELETE FROM t" {
						let error = json!({ "error": "ERROR:  permission denied for table t" });
						return (StatusCode::CONFLICT, Json(error)).into_response();
					}
					let rows = if query.contains("pg_attribute") {
						// `keyless` is a table with no primary key.
						let key = (!query.contains("keyless")).then_some("0");
						json!([
							cells(&[Some("id"), Some("integer"), key, Some("N"), Some("false")]),
							cells(&[Some("note"), Some("text"), None, Some("S"), Some("false")]),
						])
					} else {
						json!([cells(&[Some("1"), Some("hi")])])
					};
					Json(json!({ "columns": [], "rows": rows, "truncated": false })).into_response()
				},
			),
		)
		.with_state(agent.clone());
	let listener = tokio::net::UnixListener::bind(&state.config.local_agent_socket).unwrap();
	tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	agent
}

struct Fx {
	db: PgPool,
	state: AppState,
	app: Router,
	agent: Arc<Agent>,
	token: String,
	team: i64,
	/// `/api/v1/teams/{team}/projects/{project}/databases/{database}/data`.
	data: String,
	database: i64,
}

impl Fx {
	async fn new(db: PgPool) -> Self {
		let state = state(db.clone());
		let app = crate::routes::routes(state.clone()).await.unwrap();
		let agent = serve_agent(&state);
		let (token, team) = user_with_team(&app, "alice").await;
		let projects = format!("/api/v1/teams/{team}/projects");
		let (s, project) = call(
			&app,
			"POST",
			&projects,
			Some(&token),
			Some(json!({ "name": "shop", "slug": "shop" })),
		)
		.await;
		assert!(s.is_success(), "{project}");
		let databases = format!("{projects}/{}/databases", project["id"]);
		let server = server_id(&db, team).await;
		let (s, made) = call(
			&app,
			"POST",
			&databases,
			Some(&token),
			Some(json!({ "name": "main", "engine": "postgres", "server_id": server })),
		)
		.await;
		assert!(s.is_success(), "{made}");
		let database = made["id"].as_i64().unwrap();
		sqlx::query("UPDATE databases SET status = 'running', container_id = 'c1' WHERE id = $1")
			.bind(database)
			.execute(&db)
			.await
			.unwrap();
		Self {
			data: format!("{databases}/{database}/data"),
			db,
			state,
			app,
			agent,
			token,
			team,
			database,
		}
	}

	async fn send(
		&self,
		token: &str,
		method: &str,
		rest: &str,
		body: Option<Value>,
	) -> (StatusCode, Value) {
		let uri = format!("{}{rest}", self.data);
		call(&self.app, method, &uri, Some(token), body).await
	}

	async fn query(&self, sql: &str) -> (StatusCode, Value) {
		self.send(&self.token, "POST", "/query", Some(json!({ "sql": sql })))
			.await
	}

	async fn write_mode(&self, on: bool) -> (StatusCode, Value) {
		call(
			&self.app,
			"PUT",
			&format!("/api/v1/teams/{}/database-data", self.team),
			Some(&self.token),
			Some(json!({ "write_mode": on, "timeout_s": 10 })),
		)
		.await
	}

	fn asked(&self) -> Vec<(bool, String)> {
		std::mem::take(&mut self.agent.asked.lock().unwrap())
	}

	async fn audit(&self, action: &str) -> Vec<Value> {
		sqlx::query_scalar("SELECT diff FROM audit_events WHERE action = $1 ORDER BY id")
			.bind(action)
			.fetch_all(&self.db)
			.await
			.unwrap()
	}

	/// A member of the team who holds only the permissions `(action, resource)`.
	async fn member(&self, permissions: &[(&str, &str)]) -> String {
		let token = signup(&self.app, "carol").await;
		let carol = user_id(&self.db, "carol").await;
		team_role(&self.db, 9001, self.team, "custom").await;
		for (action, resource) in permissions {
			sqlx::query(
				"INSERT INTO role_permissions (role_id, permission_id)
				SELECT 9001, id FROM permissions WHERE action = $1 AND resource = $2",
			)
			.bind(action)
			.bind(resource)
			.execute(&self.db)
			.await
			.unwrap();
		}
		sqlx::query(
			"INSERT INTO team_members (id, team_id, user_id, role_id) VALUES (9002, $1, $2, 9001)",
		)
		.bind(self.team)
		.bind(carol)
		.execute(&self.db)
		.await
		.unwrap();
		token
	}
}

const EDIT: &str = r#"{"schema":"public","table":"t","kind":"update","confirm":"t",
	"old":{"id":"1","note":"hi"},"set":{"note":"secret new note"}}"#;

fn edit() -> Value {
	serde_json::from_str(EDIT).unwrap()
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn read_database_browses_but_runs_and_edits_nothing(db: PgPool) {
	let f = Fx::new(db).await;
	f.write_mode(true).await;
	let carol = f.member(&[("read", "database")]).await;

	let (s, page) = f
		.send(&carol, "GET", "/rows?schema=public&table=t", None)
		.await;
	assert_eq!(s, StatusCode::OK, "{page}");
	assert_eq!(page["rows"][0][1]["value"], "hi");
	f.asked();
	let (s, _) = f
		.send(&carol, "POST", "/query", Some(json!({ "sql": "SELECT 1" })))
		.await;
	assert_eq!(s, StatusCode::FORBIDDEN);
	let (s, _) = f.send(&carol, "POST", "/rows", Some(edit())).await;
	assert_eq!(s, StatusCode::FORBIDDEN);
	assert_eq!(f.asked(), []);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_token_needs_read_sensitive_for_row_data(db: PgPool) {
	let f = Fx::new(db).await;
	let mut secrets = Vec::new();
	for scopes in [
		json!(["read", "write"]),
		json!(["read", "write", "read:sensitive"]),
	] {
		let (s, made) = call(
			&f.app,
			"POST",
			&format!("/api/v1/teams/{}/api-tokens", f.team),
			Some(&f.token),
			Some(json!({ "name": scopes.to_string(), "scopes": scopes })),
		)
		.await;
		assert!(s.is_success(), "{made}");
		secrets.push(made["secret"].as_str().unwrap().to_owned());
	}
	let requests = [
		("GET", "/tables", None),
		("GET", "/rows?schema=public&table=t", None),
		("POST", "/query", Some(json!({ "sql": "SELECT 1" }))),
		("POST", "/rows", Some(edit())),
	];
	for (method, rest, body) in &requests {
		let (s, answer) = f.send(&secrets[0], method, rest, body.clone()).await;
		assert_eq!(s, StatusCode::FORBIDDEN, "{rest}: {answer}");
		assert!(answer.to_string().contains("read:sensitive"), "{answer}");
	}
	assert_eq!(f.asked(), []);
	let (s, answer) = f.send(&secrets[1], "GET", "/tables", None).await;
	assert_eq!(s, StatusCode::OK, "{answer}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_statement_is_audited_masked_and_cut_and_so_is_a_refused_one(db: PgPool) {
	let f = Fx::new(db).await;
	let database = crate::databases::find_by_id(&f.db, DatabaseId(f.database))
		.await
		.unwrap()
		.unwrap();
	let password = decrypt_credentials(&f.state.secrets, &database)
		.unwrap()
		.password;

	let long = format!("SELECT '{password}', '{}'", "x".repeat(600));
	let (s, answer) = f.query(&long).await;
	assert_eq!(s, StatusCode::OK, "{answer}");
	let (s, answer) = f.query("DELETE FROM t").await;
	assert_eq!(s, StatusCode::CONFLICT);
	assert!(answer.to_string().contains("permission denied"), "{answer}");
	// The agent got the statement as it was typed.
	assert_eq!(f.asked()[0], (false, long));

	let audit = f.audit("database.query").await;
	let kept = audit[0]["statement"].as_str().unwrap();
	assert!(!kept.contains(&password), "{kept}");
	assert_eq!(kept.chars().count(), 500);
	assert_eq!(audit[0]["rows"], 1);
	assert_eq!(
		audit[1],
		json!({ "statement": "DELETE FROM t", "failed": true })
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn rows_change_only_with_write_mode_a_key_and_the_table_name(db: PgPool) {
	let f = Fx::new(db).await;

	let (s, answer) = f.send(&f.token, "POST", "/rows", Some(edit())).await;
	assert_eq!(s, StatusCode::CONFLICT, "{answer}");
	assert!(answer.to_string().contains("write mode is off"), "{answer}");
	assert_eq!(f.asked(), []);

	assert_eq!(f.write_mode(true).await.0, StatusCode::OK);
	for (field, value, expected) in [
		("confirm", json!("other"), StatusCode::BAD_REQUEST),
		("table", json!("keyless"), StatusCode::CONFLICT),
		("set", json!({ "ghost": "1" }), StatusCode::BAD_REQUEST),
		("old", json!({ "id": "1" }), StatusCode::BAD_REQUEST),
	] {
		let mut body = edit();
		body[field] = value;
		if field == "table" {
			body["confirm"] = json!("keyless");
		}
		let (s, answer) = f.send(&f.token, "POST", "/rows", Some(body)).await;
		assert_eq!(s, expected, "{field}: {answer}");
		assert!(f.asked().iter().all(|(write, _)| !write), "{field}");
	}

	let (s, answer) = f.send(&f.token, "POST", "/rows", Some(edit())).await;
	assert_eq!(s, StatusCode::NO_CONTENT, "{answer}");
	let asked = f.asked();
	let (write, query) = asked.last().unwrap();
	assert!(write);
	assert_eq!(
		query,
		"BEGIN;\nUPDATE \"public\".\"t\" AS pk_row SET \"note\" = E'secret new note' WHERE \"id\" = E'1' \
		 AND (SELECT jsonb_object_agg(key, value) FROM json_each_text(row_to_json(pk_row.*))) = \
		 E'{\"id\":\"1\",\"note\":\"hi\"}'::jsonb;\n\\set pk_n :ROW_COUNT\n\
		 SELECT :pk_n <= 1 AS pk_one \\gset\n\\if :pk_one\nCOMMIT;\n\\else\nROLLBACK;\n\\endif\n\
		 \\echo pk:n :pk_n"
	);
	assert_eq!(
		f.audit("database.row.update").await,
		[json!({ "table": "public.t", "columns": "note" })]
	);

	*f.agent.matched.lock().unwrap() = 0;
	let (s, answer) = f.send(&f.token, "POST", "/rows", Some(edit())).await;
	assert_eq!(s, StatusCode::CONFLICT);
	assert!(
		answer.to_string().contains("changed or is gone"),
		"{answer}"
	);
	assert_eq!(f.audit("database.row.update").await.len(), 1);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn an_old_agent_is_named_and_asked_nothing(db: PgPool) {
	let f = Fx::new(db).await;
	*f.agent.old.lock().unwrap() = true;
	let (s, answer) = f.query("SELECT 1").await;
	assert_eq!(s, StatusCode::CONFLICT);
	let text = answer.to_string();
	assert!(
		text.contains("version 0.2.0") && text.contains("data view"),
		"{text}"
	);
	assert_eq!(f.asked(), []);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_user_is_held_to_the_request_limit(db: PgPool) {
	let f = Fx::new(db).await;
	sqlx::query(
		"INSERT INTO auth_failures (subject) SELECT 'q:' || id FROM users, generate_series(1, 119)
		WHERE name = 'alice'",
	)
	.execute(&f.db)
	.await
	.unwrap();
	assert_eq!(f.query("SELECT 1").await.0, StatusCode::OK);
	f.asked();
	assert_eq!(f.query("SELECT 1").await.0, StatusCode::TOO_MANY_REQUESTS);
	assert_eq!(f.asked(), []);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn the_settings_start_off_and_need_update_team(db: PgPool) {
	let f = Fx::new(db).await;
	let uri = format!("/api/v1/teams/{}/database-data", f.team);
	let (_, settings) = call(&f.app, "GET", &uri, Some(&f.token), None).await;
	assert_eq!(settings, json!({ "write_mode": false, "timeout_s": 10 }));
	let carol = f
		.member(&[("read", "database"), ("update", "database")])
		.await;
	let on = json!({ "write_mode": true, "timeout_s": 10 });
	let (s, _) = call(&f.app, "PUT", &uri, Some(&carol), Some(on)).await;
	assert_eq!(s, StatusCode::FORBIDDEN);
	let long = json!({ "write_mode": false, "timeout_s": 61 });
	let (s, _) = call(&f.app, "PUT", &uri, Some(&f.token), Some(long)).await;
	assert_eq!(s, StatusCode::BAD_REQUEST);
}
