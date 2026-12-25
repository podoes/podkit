//! One database with every kind of resource in several states, for the tests that walk every
//! route: the page snapshots and the permission table. The rows are in `rich.sql`.

use axum::Router;
use axum::http::StatusCode;
use serde_json::json;
use sqlx::{AssertSqlSafe, PgPool};
use zeroize::Zeroizing;

use super::call;
use crate::state::AppState;

/// The session tokens of the estate's people. Team 1 (`alice`'s) holds the resources, team 2
/// is `bob`'s, team 4 (`empty`, also `alice`'s) holds nothing.
pub struct Rich {
	/// Owner of teams 1 and 4, instance administrator.
	pub owner: String,
	/// Owner of team 2, a stranger to team 1.
	pub outsider: String,
	/// A member of team 1 with the built-in Viewer role.
	pub viewer: String,
}

/// The password of every account.
const PASSWORD: &str = "correct horse battery";

/// Seeds the database behind `state` with fixed ids, and signs the people in through `app` (a
/// router over that state).
pub async fn seed(app: &Router, state: &AppState) -> Rich {
	let hash = crypto::hash(Zeroizing::new(PASSWORD.to_owned()))
		.await
		.unwrap();
	let sql = include_str!("rich.sql").replace(":password", &hash);
	sqlx::raw_sql(AssertSqlSafe(sql))
		.execute(&state.db)
		.await
		.unwrap();
	seal(state).await;
	skip_sequences(&state.db).await;
	Rich {
		owner: login(app, "alice").await,
		outsider: login(app, "bob").await,
		viewer: login(app, "vera").await,
	}
}

async fn login(app: &Router, name: &str) -> String {
	let creds = json!({ "email": format!("{name}@example.com"), "password": PASSWORD });
	let (status, body) = call(app, "POST", "/api/v1/auth/login", None, Some(creds)).await;
	assert_eq!(status, StatusCode::OK, "login {name}: {body}");
	body["token"].as_str().unwrap().to_owned()
}

/// Encrypts every `seal:<text>` value of every bytea column with the state's key.
async fn seal(state: &AppState) {
	let columns: Vec<(String, String)> = sqlx::query_as(
		"SELECT table_name::text, column_name::text FROM information_schema.columns
		WHERE table_schema = 'public' AND data_type = 'bytea'",
	)
	.fetch_all(&state.db)
	.await
	.unwrap();
	for (table, column) in columns {
		let marked: Vec<(String, Vec<u8>)> = sqlx::query_as(AssertSqlSafe(format!(
			"SELECT ctid::text, {column} FROM {table} WHERE substring({column} FROM 1 FOR 5) = 'seal:'::bytea"
		)))
		.fetch_all(&state.db)
		.await
		.unwrap();
		for (row, value) in marked {
			let plain = std::str::from_utf8(&value[5..]).unwrap();
			sqlx::query(AssertSqlSafe(format!(
				"UPDATE {table} SET {column} = $1 WHERE ctid = $2::tid"
			)))
			.bind(state.secrets.encrypt(plain).unwrap())
			.bind(row)
			.execute(&state.db)
			.await
			.unwrap();
		}
	}
}

/// The rows above name their ids; what a test creates afterwards starts past them.
async fn skip_sequences(db: &PgPool) {
	sqlx::raw_sql(
		"SELECT setval(oid::regclass, 1000) FROM pg_class
		WHERE relkind = 'S' AND relnamespace = 'public'::regnamespace",
	)
	.execute(db)
	.await
	.unwrap();
}
