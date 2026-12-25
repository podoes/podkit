//! The Data tab against a stub agent.

use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};

use crate::testing::{
	assert_contains, assert_not_contains, get_html, page_main, post_signals, ui_login,
};
use crate::tests::dbs::local_server;
use crate::tests::{PgPool, call, db_test, state, user_with_team};

/// What the agent was asked to run, and whether as a write.
type Asked = Arc<Mutex<Vec<(bool, String)>>>;

/// A value that would do something were it taken as markup or as a script.
const NASTY: &str = "<script>alert(1)</script> $x @post('/x')";

fn cells(values: &[Option<&str>]) -> Value {
	json!(
		values
			.iter()
			.map(|v| json!({ "value": v }))
			.collect::<Vec<_>>()
	)
}

fn result(rows: &Value) -> Json<Value> {
	Json(json!({ "columns": ["id", "note"], "rows": rows, "truncated": false }))
}

async fn answer(State(asked): State<Asked>, Json(body): Json<Value>) -> axum::response::Response {
	let query = body["sql"].as_str().unwrap().to_owned();
	let write = body["write"].as_bool().unwrap();
	asked.lock().unwrap().push((write, query.clone()));
	if write {
		return Json(json!({ "columns": [], "rows": [], "truncated": false, "matched": 1 }))
			.into_response();
	}
	if query == "DELETE FROM t" {
		let error = json!({ "error": "ERROR:  permission denied for table t" });
		return (StatusCode::CONFLICT, Json(error)).into_response();
	}
	let rows = if query.contains("reltuples") {
		json!([cells(&[Some("public"), Some("t"), Some("8912")])])
	} else if query.contains("pg_attribute") {
		json!([
			cells(&[
				Some("id"),
				Some("integer"),
				Some("0"),
				Some("N"),
				Some("false")
			]),
			cells(&[Some("note"), Some("text"), None, Some("S"), Some("false")]),
		])
	} else {
		json!([
			cells(&[Some("1"), Some(NASTY)]),
			cells(&[Some("2"), None]),
			cells(&[Some("3"), Some("")]),
		])
	};
	result(&rows).into_response()
}

struct Fx {
	app: Router,
	asked: Asked,
	token: String,
	cookie: String,
	team: i64,
	/// The database's page.
	url: String,
}

impl Fx {
	async fn new(db: PgPool) -> Self {
		let state = state(db.clone());
		let asked = Asked::default();
		let agent = Router::new()
			.route(
				"/v1/health",
				get(|| async {
					Json(json!({ "version": "0.3.0", "podman_version": "5",
						"features": [proto::data::FEATURE_DATA_VIEW] }))
				}),
			)
			.route("/v1/containers/{id}/data", post(answer))
			.with_state(asked.clone());
		let listener = tokio::net::UnixListener::bind(&state.config.local_agent_socket).unwrap();
		tokio::spawn(async move { axum::serve(listener, agent).await.unwrap() });

		let app = crate::routes(state).await.unwrap();
		let (token, team) = user_with_team(&app, "alice").await;
		let cookie = ui_login(&app, "alice").await;
		let (s, project) = call(
			&app,
			"POST",
			&format!("/api/v1/teams/{team}/projects"),
			Some(&token),
			Some(json!({ "name": "Shop", "slug": "shop" })),
		)
		.await;
		assert!(s.is_success(), "{project}");
		let project = project["id"].as_i64().unwrap();
		let server = local_server(&db, team).await;
		let (s, made) = call(
			&app,
			"POST",
			&format!("/api/v1/teams/{team}/projects/{project}/databases"),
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
			url: format!("/teams/{team}/projects/{project}/databases/{database}"),
			app,
			asked,
			token,
			cookie,
			team,
		}
	}

	async fn page(&self, cookie: &str, query: &str) -> String {
		let (s, _, body) = get_html(
			&self.app,
			&format!("{}/data{query}", self.url),
			Some(cookie),
		)
		.await;
		assert_eq!(s, StatusCode::OK, "{body}");
		page_main(&body).to_owned()
	}

	async fn post(&self, rest: &str, signals: &Value) -> String {
		let uri = format!("{}/data/{rest}", self.url);
		post_signals(&self.app, &uri, Some(&self.cookie), signals)
			.await
			.2
	}

	async fn write_mode(&self) {
		let body = self
			.post_team(&json!({ "data_write": true, "data_timeout": 20 }))
			.await;
		assert_contains(&body, "Data view settings saved");
	}

	async fn post_team(&self, signals: &Value) -> String {
		let uri = format!("/teams/{}/settings/database-data", self.team);
		post_signals(&self.app, &uri, Some(&self.cookie), signals)
			.await
			.2
	}

	/// A member with the built-in read-only role, signed in.
	async fn reader(&self) -> String {
		user_with_team(&self.app, "bob").await;
		let (s, _) = call(
			&self.app,
			"POST",
			&format!("/api/v1/teams/{}/members", self.team),
			Some(&self.token),
			Some(json!({ "email": "bob@example.com", "role_id": 2 })),
		)
		.await;
		assert!(s.is_success(), "add member: {s}");
		ui_login(&self.app, "bob").await
	}
}

const TABLE: &str = "?schema=public&table=t";

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn the_tab_lists_tables_and_draws_values_as_text(db: PgPool) {
	let f = Fx::new(db).await;
	let page = f.page(&f.cookie, TABLE).await;
	assert_contains(&page, "public.t");
	assert_contains(&page, "8,912");
	assert_contains(&page, "&lt;script&gt;alert(1)&lt;/script&gt;");
	assert_not_contains(&page, "<script>alert(1)");
	assert_contains(&page, ">NULL</span>");
	assert_contains(&page, ">empty</span>");
	assert_contains(&page, "10 s timeout");
	assert_contains(&page, "data-bind=\"sql\"");
	assert_not_contains(&page, "Coming later");
	// Write mode is off: there is nothing to edit with, not even by address.
	assert_not_contains(&page, "Add row");
	assert_not_contains(&page, "Edit<");
	let forced = f.page(&f.cookie, &format!("{TABLE}&edit=0")).await;
	assert_not_contains(&forced, "row-editor");
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn a_read_only_member_browses_without_the_sql_box_or_the_editor(db: PgPool) {
	let f = Fx::new(db).await;
	f.write_mode().await;
	let bob = f.reader().await;
	let page = f.page(&bob, &format!("{TABLE}&edit=0")).await;
	assert_contains(&page, "public.t");
	assert_not_contains(&page, "data-bind=\"sql\"");
	assert_not_contains(&page, "row-editor");
	assert_not_contains(&page, "Add row");
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn a_statement_shows_its_rows_or_the_databases_own_refusal(db: PgPool) {
	let f = Fx::new(db).await;
	let body = f.post("query", &json!({ "sql": "SELECT * FROM t" })).await;
	assert_contains(&body, "data-result");
	assert_contains(&body, "3 rows");
	let body = f.post("query", &json!({ "sql": "DELETE FROM t" })).await;
	assert_contains(&body, "permission denied for table t");
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn the_editor_sets_only_what_was_changed(db: PgPool) {
	let f = Fx::new(db).await;
	f.write_mode().await;
	let editor = f.page(&f.cookie, &format!("{TABLE}&edit=0")).await;
	assert_contains(&editor, "row-editor");
	assert_contains(&editor, "to confirm");

	f.asked.lock().unwrap().clear();
	let signals = json!({
		"schema": "public", "table": "t", "kind": "update", "row_confirm": "t",
		"cols": "[\"id\",\"note\"]", "old": "{\"id\":\"2\",\"note\":null}",
		"back": "https://elsewhere.example/",
		"v0": "2", "n0": false, "v1": "seen", "n1": false,
	});
	let body = f.post("row", &signals).await;
	// Only ever back to this database's own page.
	assert_not_contains(&body, "elsewhere.example");
	assert_contains(&body, &format!("{}/data", f.url));
	let asked = f.asked.lock().unwrap().clone();
	let (write, query) = asked.last().unwrap();
	assert!(write);
	assert_contains(query, "SET \"note\" = E'seen' WHERE \"id\" ");
	assert_contains(query, ".=) E'2'");

	let mut unconfirmed = signals.clone();
	unconfirmed["row_confirm"] = json!("");
	let body = f.post("row/delete", &unconfirmed).await;
	assert_contains(&body, "_row_error");
	assert_contains(&body, "to confirm");
	assert_eq!(
		f.asked.lock().unwrap().iter().filter(|(w, _)| *w).count(),
		1
	);
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn the_team_page_holds_the_data_view_settings(db: PgPool) {
	let f = Fx::new(db).await;
	let team = format!("/teams/{}/settings", f.team);
	let (_, _, page) = get_html(&f.app, &team, Some(&f.cookie)).await;
	assert_contains(&page, "Database data view");
	assert_contains(&page, "data_timeout: '10'");
	f.write_mode().await;
	let (_, _, page) = get_html(&f.app, &team, Some(&f.cookie)).await;
	assert_contains(&page, "data_write: true");
	assert_contains(&page, "data_timeout: '20'");
	let body = f
		.post_team(&json!({ "data_write": true, "data_timeout": "90" }))
		.await;
	assert_contains(&body, "between 1 and 60 seconds");
}

#[test]
fn a_result_without_columns_draws_no_table() {
	// `select;` answers one row of no cells.
	assert_eq!(
		super::grid("Query result", &[], &[Vec::new()], None).into_string(),
		""
	);
}
