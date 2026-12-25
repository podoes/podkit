//! The console: who may reach it, what it does to people and teams, and what it leaves
//! behind. `cargo test -p podkit-core --lib -- admin::tests`.

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::Path;
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::post;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

use super::service::{self, Query};
use crate::error::ServerError;
use crate::ids::UserId;
use crate::state::AppState;
use crate::tests::two_factor::{PASSWORD, code, enrol};
use crate::tests::{
	call, count, db_test, rows_pointing_at, server_id, state, user_id, user_with_team,
};

/// alice made the instance, so she is the administrator.
struct Rig {
	st: AppState,
	app: Router,
	db: PgPool,
	admin: String,
	admin_team: i64,
}

impl Rig {
	async fn new(db: PgPool) -> Self {
		Self::with_state(db.clone(), state(db)).await
	}

	async fn with_state(db: PgPool, st: AppState) -> Self {
		let app = crate::routes::routes(st.clone()).await.unwrap();
		let (admin, admin_team) = user_with_team(&app, "alice").await;
		Self {
			st,
			app,
			db,
			admin,
			admin_team,
		}
	}

	async fn person(&self, name: &str) -> (String, i64) {
		user_with_team(&self.app, name).await
	}

	async fn uid(&self, name: &str) -> UserId {
		UserId(user_id(&self.db, name).await)
	}

	async fn get(&self, token: &str, path: &str) -> (StatusCode, Value) {
		call(
			&self.app,
			"GET",
			&format!("/api/v1{path}"),
			Some(token),
			None,
		)
		.await
	}

	async fn send(
		&self,
		method: &str,
		token: &str,
		path: &str,
		body: Option<Value>,
	) -> (StatusCode, Value) {
		call(
			&self.app,
			method,
			&format!("/api/v1{path}"),
			Some(token),
			body,
		)
		.await
	}

	async fn admins(&self) -> Vec<String> {
		sqlx::query_scalar("SELECT name FROM users WHERE instance_admin ORDER BY id")
			.fetch_all(&self.db)
			.await
			.unwrap()
	}

	async fn actions(&self) -> Vec<String> {
		sqlx::query_scalar("SELECT action FROM audit_events WHERE action LIKE 'admin.%' OR action LIKE 'instance.%' ORDER BY id")
			.fetch_all(&self.db)
			.await
			.unwrap()
	}

	async fn token_of(&self, token: &str, team: i64) -> String {
		let (s, body) = self
			.send(
				"POST",
				token,
				&format!("/teams/{team}/api-tokens"),
				Some(
					json!({ "name": "t", "scopes": ["read", "write", "deploy", "delete", "root"] }),
				),
			)
			.await;
		assert!(s.is_success(), "{s} {body}");
		body["secret"].as_str().unwrap().to_owned()
	}
}

// --- the flag ---------------------------------------------------------------------------------

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn migration_0108_flags_the_oldest_account_and_the_index_allows_one(db: PgPool) {
	const DOWN: &str = include_str!("../../migrations/0108_admin_console.down.sql");
	const UP: &str = include_str!("../../migrations/0108_admin_console.up.sql");
	sqlx::raw_sql(DOWN).execute(&db).await.unwrap();
	for (id, name, born) in [
		(3, "third", "2024-03-01"),
		(1, "first", "2024-01-01"),
		(2, "second", "2024-02-01"),
	] {
		sqlx::query(
			"INSERT INTO users (id, name, email, password_hash, created_at)
			VALUES ($1, $2, $3, 'x', $4::timestamptz)",
		)
		.bind(id)
		.bind(name)
		.bind(format!("{name}@example.com"))
		.bind(born)
		.execute(&db)
		.await
		.unwrap();
	}
	sqlx::raw_sql(UP).execute(&db).await.unwrap();
	let flagged: Vec<String> =
		sqlx::query_scalar("SELECT name FROM users WHERE instance_admin ORDER BY id")
			.fetch_all(&db)
			.await
			.unwrap();
	assert_eq!(flagged, ["first"]);

	// The second one is refused by the database itself.
	let err = sqlx::query("UPDATE users SET instance_admin = TRUE WHERE name = 'second'")
		.execute(&db)
		.await
		.unwrap_err();
	assert!(
		crate::db::is_unique_violation(&err, "users_one_instance_admin"),
		"{err}"
	);
	// And so is a suspended administrator.
	let err = sqlx::query("UPDATE users SET suspended_at = NOW() WHERE name = 'first'")
		.execute(&db)
		.await
		.unwrap_err();
	assert!(
		err.to_string().contains("users_admin_not_suspended"),
		"{err}"
	);
	// Down and up again leaves the same state.
	sqlx::raw_sql(DOWN).execute(&db).await.unwrap();
	sqlx::raw_sql(UP).execute(&db).await.unwrap();
	let flagged: Vec<String> = sqlx::query_scalar("SELECT name FROM users WHERE instance_admin")
		.fetch_all(&db)
		.await
		.unwrap();
	assert_eq!(flagged, ["first"]);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn the_first_account_is_the_administrator_and_nobody_after_it(db: PgPool) {
	let r = Rig::new(db).await;
	r.person("bob").await;
	r.person("carol").await;
	assert_eq!(r.admins().await, ["alice"]);
	assert!(
		crate::quotas::service::is_instance_admin(&r.db, r.uid("alice").await)
			.await
			.unwrap()
	);
	assert!(
		!crate::quotas::service::is_instance_admin(&r.db, r.uid("bob").await)
			.await
			.unwrap()
	);
	assert!(
		!crate::quotas::service::is_instance_admin(&r.db, UserId(1))
			.await
			.unwrap(),
		"an unknown account is nobody"
	);
}

/// `is_instance_admin` is the only reader of who the administrator is: no other source file
/// selects, filters or orders on the flag, so a rule cannot drift from it again. The writers are
/// the sign-up that makes the first account and the console.
#[test]
fn is_instance_admin_is_the_only_reader_of_the_flag() {
	fn walk(dir: &std::path::Path, hits: &mut Vec<String>) {
		for entry in std::fs::read_dir(dir).unwrap() {
			let path = entry.unwrap().path();
			if path.is_dir() {
				walk(&path, hits);
			} else if path.extension().is_some_and(|e| e == "rs") {
				let name = path.to_string_lossy().into_owned();
				if name.contains("/tests/")
					|| name.ends_with("tests.rs")
					|| name.ends_with("_tests.rs")
				{
					continue;
				}
				let text = std::fs::read_to_string(&path).unwrap();
				if text
					.replace("is_instance_admin", "")
					.contains("instance_admin")
				{
					hits.push(name);
				}
			}
		}
	}
	let mut hits = Vec::new();
	walk(
		&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
		&mut hits,
	);
	hits.sort();
	let rel: Vec<&str> = hits
		.iter()
		.map(|h| h.split("crates/core/src/").nth(1).unwrap_or(h))
		.collect();
	assert_eq!(
		rel,
		[
			"admin/routes.rs",
			"admin/service.rs",
			"auth/mod.rs",
			"quotas/service.rs"
		],
		"a new file reads the administrator flag: ask quotas::service::is_instance_admin instead"
	);
}

// --- second factors -----------------------------------------------------------------------------

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn resetting_second_factors_leaves_the_account_signing_in_with_its_password(db: PgPool) {
	let r = Rig::new(db).await;
	let (bob, _) = r.person("bob").await;
	let bob_id = r.uid("bob").await;
	enrol(&r.st, bob_id).await;
	sqlx::query(
		"INSERT INTO passkeys (id, user_id, name, credential_id, credential)
		VALUES (1, $1, 'laptop', '\\x0102'::bytea, '{}'::jsonb)",
	)
	.bind(bob_id.0)
	.execute(&r.db)
	.await
	.unwrap();
	let credentials = json!({ "email": "bob@example.com", "password": PASSWORD });
	let login = || {
		call(
			&r.app,
			"POST",
			"/api/v1/auth/login",
			None,
			Some(credentials.clone()),
		)
	};
	let (_, before) = login().await;
	assert!(
		before["token"].is_null(),
		"a second factor is asked: {before}"
	);

	let (s, user) = r
		.send(
			"POST",
			&r.admin,
			&format!("/instance/users/{}/reset-second-factor", bob_id.0),
			None,
		)
		.await;
	assert_eq!(s, StatusCode::OK, "{user}");
	assert_eq!(user["two_factor"], false);

	let (s, _) = r.get(&bob, "/teams").await;
	assert_eq!(s, StatusCode::UNAUTHORIZED, "the old session ended");
	let (s, after) = login().await;
	assert_eq!(s, StatusCode::OK, "{after}");
	assert!(after["token"].is_string(), "{after}");
	for table in [
		"totp_credentials",
		"passkeys",
		"recovery_codes",
		"auth_flows",
	] {
		assert_eq!(count(&r.db, table).await, 0, "{table}");
	}
	assert!(
		r.actions()
			.await
			.contains(&"admin.user_second_factors_reset".to_owned())
	);

	let alice = r.uid("alice").await.0;
	let (s, body) = r
		.send(
			"POST",
			&r.admin,
			&format!("/instance/users/{alice}/reset-second-factor"),
			None,
		)
		.await;
	assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
}

// --- who may reach it ---------------------------------------------------------------------------

fn console_routes(user: i64, team: i64) -> Vec<(&'static str, String, Option<Value>)> {
	vec![
		("GET", "/instance/users".into(), None),
		("GET", format!("/instance/users/{user}"), None),
		("POST", format!("/instance/users/{user}/suspend"), None),
		("POST", format!("/instance/users/{user}/unsuspend"), None),
		(
			"POST",
			format!("/instance/users/{user}/reset-second-factor"),
			None,
		),
		("DELETE", format!("/instance/users/{user}"), None),
		("GET", "/instance/teams".into(), None),
		("GET", format!("/instance/teams/{team}"), None),
		(
			"POST",
			format!("/instance/teams/{team}/suspend"),
			Some(json!({ "stop": true })),
		),
		("POST", format!("/instance/teams/{team}/unsuspend"), None),
		("DELETE", format!("/instance/teams/{team}"), None),
		(
			"POST",
			"/instance/admin/transfer".into(),
			Some(json!({ "user_id": user, "password": PASSWORD })),
		),
	]
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn every_console_route_is_404_for_a_member_and_a_stranger(db: PgPool) {
	let r = Rig::new(db).await;
	let (bob, bob_team) = r.person("bob").await;
	let bob_id = r.uid("bob").await.0;
	let before = (
		count(&r.db, "users").await,
		count(&r.db, "teams").await,
		count(&r.db, "audit_events").await,
	);
	for (method, path, body) in console_routes(bob_id, bob_team) {
		let (s, _) = r.send(method, &bob, &path, body.clone()).await;
		assert_eq!(s, StatusCode::NOT_FOUND, "{method} {path} as a member");
		let (s, _) = call(
			&r.app,
			method,
			&format!("/api/v1{path}"),
			None,
			body.clone(),
		)
		.await;
		assert_eq!(s, StatusCode::NOT_FOUND, "{method} {path} signed out");
		let (s, _) = r.send(method, "not-a-session", &path, body).await;
		assert_eq!(
			s,
			StatusCode::NOT_FOUND,
			"{method} {path} with a bad session"
		);
	}
	assert_eq!(
		before,
		(
			count(&r.db, "users").await,
			count(&r.db, "teams").await,
			count(&r.db, "audit_events").await
		),
		"a refused request changes nothing"
	);
	assert_eq!(r.admins().await, ["alice"]);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn the_administrator_reaches_the_lists_and_the_details(db: PgPool) {
	let r = Rig::new(db).await;
	let (_, bob_team) = r.person("bob").await;
	let bob = r.uid("bob").await.0;

	let (s, users) = r.get(&r.admin, "/instance/users").await;
	assert_eq!(s, StatusCode::OK, "{users}");
	assert_eq!(users["total"], 2);
	assert_eq!(
		(users["limit"].as_i64(), users["offset"].as_i64()),
		(Some(50), Some(0))
	);
	let names: Vec<&str> = users["items"]
		.as_array()
		.unwrap()
		.iter()
		.map(|u| u["name"].as_str().unwrap())
		.collect();
	assert_eq!(names, ["alice", "bob"]);
	let alice = &users["items"][0];
	assert_eq!(alice["email"], "alice@example.com");
	assert_eq!(alice["instance_admin"], true);
	assert_eq!(alice["suspended"], false);
	assert_eq!(alice["two_factor"], false);
	assert_eq!(alice["teams"], 1);
	assert!(alice["last_sign_in_at"].is_string(), "{alice}");

	let (s, detail) = r.get(&r.admin, &format!("/instance/users/{bob}")).await;
	assert_eq!(s, StatusCode::OK, "{detail}");
	assert_eq!(detail["memberships"][0]["team_id"], bob_team);
	assert_eq!(detail["memberships"][0]["role"], "Owner");
	assert_eq!(detail["memberships"][0]["owner"], true);

	let (s, teams) = r.get(&r.admin, "/instance/teams").await;
	assert_eq!(s, StatusCode::OK, "{teams}");
	assert_eq!(teams["total"], 2);
	let team = &teams["items"][1];
	assert_eq!(team["slug"], "bob");
	assert_eq!(team["owners"], json!(["bob"]));
	assert_eq!(team["members"], 1);
	let usage: Vec<&str> = team["usage"]
		.as_array()
		.unwrap()
		.iter()
		.map(|u| u["kind"].as_str().unwrap())
		.collect();
	assert_eq!(
		usage,
		["applications", "databases", "cpu_millis", "memory_mb"]
	);

	let (s, detail) = r
		.get(&r.admin, &format!("/instance/teams/{bob_team}"))
		.await;
	assert_eq!(s, StatusCode::OK, "{detail}");
	assert_eq!(detail["member_list"][0]["email"], "bob@example.com");
	assert_eq!(
		detail["usage"].as_array().unwrap().len(),
		crate::quotas::QuotaKind::ALL.len()
	);
	assert_eq!(
		detail["resources"],
		json!({
			"applications": 0, "databases": 0, "models": 0, "stacks": 0, "servers": 0,
			"model_files": 0, "tunnels": 0, "dns_providers": 0, "volume_sources": 0, "buckets": 0, "control_plane_backup": false,
			"borrowers": [], "deletable": true, "blockers": []
		})
	);

	for missing in ["/instance/users/1", "/instance/teams/1"] {
		let (s, _) = r.get(&r.admin, missing).await;
		assert_eq!(s, StatusCode::NOT_FOUND, "{missing}");
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn lists_page_search_and_never_carry_a_secret(db: PgPool) {
	let r = Rig::new(db).await;
	for name in ["bob", "carol", "dave"] {
		r.person(name).await;
	}
	sqlx::query("UPDATE users SET name = 'a_b%c' WHERE name = 'dave'")
		.execute(&r.db)
		.await
		.unwrap();
	let page = |q: &str| {
		let r = &r;
		let q = q.to_owned();
		async move { r.get(&r.admin, &format!("/instance/users{q}")).await }
	};
	let (_, p) = page("?limit=2").await;
	assert_eq!(
		(p["items"].as_array().unwrap().len(), p["total"].as_i64()),
		(2, Some(4))
	);
	let (_, p) = page("?limit=2&offset=3").await;
	assert_eq!(p["items"].as_array().unwrap().len(), 1);
	for (q, size) in [
		("?limit=0", 1),
		("?limit=-5", 1),
		("?limit=100000", 4),
		("?offset=-9", 4),
	] {
		let (s, p) = page(q).await;
		assert_eq!(s, StatusCode::OK, "{q}");
		assert_eq!(p["items"].as_array().unwrap().len(), size, "{q}");
	}
	let (_, p) = page("?limit=100000").await;
	assert_eq!(p["limit"], 200);
	let (_, p) = page("?q=CAROL").await;
	assert_eq!(p["total"], 1);
	// % and _ are text, not wildcards.
	let (_, p) = page("?q=%25").await;
	assert_eq!(p["items"][0]["name"], "a_b%c");
	assert_eq!(p["total"], 1);
	let (_, p) = page("?q=a_b").await;
	assert_eq!(p["total"], 1);
	let (_, p) = page("?q=a_d").await;
	assert_eq!(p["total"], 0);
	let (_, p) = page("?q=%C3%A9%F0%9F%A6%80").await;
	assert_eq!(p["total"], 0);
	let (s, _) = page("?limit=abc").await;
	assert_eq!(s, StatusCode::BAD_REQUEST);

	// No hash, secret or token in anything the console returns.
	let hash: String = sqlx::query_scalar("SELECT password_hash FROM users WHERE name = 'bob'")
		.fetch_one(&r.db)
		.await
		.unwrap();
	enrol(&r.st, r.uid("bob").await).await;
	let bob_team: i64 = sqlx::query_scalar("SELECT team_id FROM team_members WHERE user_id = $1")
		.bind(r.uid("bob").await.0)
		.fetch_one(&r.db)
		.await
		.unwrap();
	let mut bodies = String::new();
	for path in [
		"/instance/users".to_owned(),
		format!("/instance/users/{}", r.uid("bob").await),
		"/instance/teams".to_owned(),
		format!("/instance/teams/{bob_team}"),
	] {
		let (_, body) = r.get(&r.admin, &path).await;
		bodies.push_str(&body.to_string());
	}
	for needle in [
		hash.as_str(),
		"password",
		"secret",
		"recovery",
		"token_hash",
		"totp",
		"$argon2",
	] {
		assert!(!bodies.contains(needle), "{needle} is in {bodies}");
	}
	let (_, p) = page("?q=bob").await;
	assert_eq!(p["items"][0]["two_factor"], true);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn an_api_token_never_reaches_the_console(db: PgPool) {
	let r = Rig::new(db).await;
	let (bob, bob_team) = r.person("bob").await;
	let admin_token = r.token_of(&r.admin, r.admin_team).await;
	let bob_token = r.token_of(&bob, bob_team).await;
	let bob_id = r.uid("bob").await.0;
	for token in [&admin_token, &bob_token] {
		for (method, path, body) in console_routes(bob_id, bob_team) {
			let (s, _) = r.send(method, token, &path, body).await;
			assert_eq!(s, StatusCode::FORBIDDEN, "{method} {path} with a token");
		}
	}
	assert_eq!(r.admins().await, ["alice"]);
	assert_eq!(count(&r.db, "users").await, 2);
}

// --- handing the role over ------------------------------------------------------------------------

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_transfer_needs_the_password_and_moves_the_role_at_once(db: PgPool) {
	let r = Rig::new(db).await;
	let (bob, _) = r.person("bob").await;
	let bob_id = r.uid("bob").await.0;
	let transfer = |token: &str, body: Value| {
		let (r, token) = (&r, token.to_owned());
		async move {
			r.send("POST", &token, "/instance/admin/transfer", Some(body))
				.await
		}
	};

	// A wrong or missing password changes nothing.
	for body in [
		json!({ "user_id": bob_id, "password": "wrong password here" }),
		json!({ "user_id": bob_id, "password": "" }),
	] {
		let (s, b) = transfer(&r.admin, body).await;
		assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
		assert_eq!(r.admins().await, ["alice"]);
	}
	let (s, _) = transfer(&r.admin, json!({ "user_id": bob_id })).await;
	assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);

	// Someone who is not the administrator cannot, even with the right password.
	let (s, _) = transfer(&bob, json!({ "user_id": bob_id, "password": PASSWORD })).await;
	assert_eq!(s, StatusCode::NOT_FOUND);
	assert_eq!(r.admins().await, ["alice"]);

	// Not to oneself, not to nobody.
	let alice = r.uid("alice").await.0;
	for to in [alice, 1, 0, -4] {
		let (s, _) = transfer(&r.admin, json!({ "user_id": to, "password": PASSWORD })).await;
		assert_eq!(s, StatusCode::BAD_REQUEST, "to {to}");
	}
	assert_eq!(r.admins().await, ["alice"]);

	// Not to a suspended account.
	let (s, _) = r
		.send(
			"POST",
			&r.admin,
			&format!("/instance/users/{bob_id}/suspend"),
			None,
		)
		.await;
	assert_eq!(s, StatusCode::OK);
	let (s, b) = transfer(&r.admin, json!({ "user_id": bob_id, "password": PASSWORD })).await;
	assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
	assert!(b["error"].as_str().unwrap().contains("suspended"), "{b}");
	assert_eq!(r.admins().await, ["alice"]);
	r.send(
		"POST",
		&r.admin,
		&format!("/instance/users/{bob_id}/unsuspend"),
		None,
	)
	.await;
	// Bob signs in again with a new session; the old one was ended.
	let (s, login) = call(
		&r.app,
		"POST",
		"/api/v1/auth/login",
		None,
		Some(json!({ "email": "bob@example.com", "password": PASSWORD })),
	)
	.await;
	assert_eq!(s, StatusCode::OK, "{login}");
	let bob = login["token"].as_str().unwrap().to_owned();

	let (s, b) = transfer(&r.admin, json!({ "user_id": bob_id, "password": PASSWORD })).await;
	assert_eq!(s, StatusCode::NO_CONTENT, "{b}");
	assert_eq!(r.admins().await, ["bob"]);

	// The same session of alice is a member's now; bob's is the administrator's.
	let (s, _) = r.get(&r.admin, "/instance/users").await;
	assert_eq!(s, StatusCode::NOT_FOUND, "the old administrator");
	let (s, _) = r.get(&r.admin, "/teams").await;
	assert_eq!(s, StatusCode::OK, "the old administrator keeps the session");
	let (s, _) = r.get(&bob, "/instance/users").await;
	assert_eq!(s, StatusCode::OK, "the new administrator");
	let (s, _) = transfer(&r.admin, json!({ "user_id": alice, "password": PASSWORD })).await;
	assert_eq!(s, StatusCode::NOT_FOUND, "alice cannot take it back");
	// Everything that asks `is_instance_admin` agrees: the quota defaults too.
	let (s, _) = r.get(&r.admin, "/instance/quota-defaults").await;
	assert_eq!(s, StatusCode::FORBIDDEN);
	let (s, _) = r.get(&bob, "/instance/quota-defaults").await;
	assert_eq!(s, StatusCode::OK);

	assert_eq!(
		r.actions().await,
		[
			"admin.user_suspended",
			"admin.user_unsuspended",
			"instance.admin_transferred"
		]
	);
	let (diff, summary): (Value, String) = sqlx::query_as(
		"SELECT diff, summary FROM audit_events WHERE action = 'instance.admin_transferred'",
	)
	.fetch_one(&r.db)
	.await
	.unwrap();
	assert_eq!(diff, json!({ "from": alice, "to": bob_id }));
	assert!(summary.contains("bob"), "{summary}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_transfer_asks_the_administrator_with_two_step_verification_for_a_code(db: PgPool) {
	let r = Rig::new(db).await;
	r.person("bob").await;
	let bob = r.uid("bob").await.0;
	let alice = r.uid("alice").await;
	let (secret, recovery) = enrol(&r.st, alice).await;
	let transfer = |code: Option<&str>| {
		let mut body = json!({ "user_id": bob, "password": PASSWORD });
		if let Some(c) = code {
			body["code"] = json!(c);
		}
		let r = &r;
		async move {
			r.send("POST", &r.admin, "/instance/admin/transfer", Some(body))
				.await
		}
	};

	let (s, b) = transfer(None).await;
	assert_eq!(s, StatusCode::UNAUTHORIZED, "{b}");
	assert_eq!(r.admins().await, ["alice"]);
	// A wrong code, and a code shaped like one that is not valid.
	for wrong in ["000000", "123456", "not-a-code", "   "] {
		let (s, b) = transfer(Some(wrong)).await;
		assert!(s == StatusCode::UNAUTHORIZED, "{wrong}: {s} {b}");
		assert_eq!(r.admins().await, ["alice"], "{wrong}");
	}
	// The right password alone is not enough; a wrong password with a right code is not either.
	let bad_password =
		json!({ "user_id": bob, "password": "nope nope nope", "code": code(&secret, 0) });
	let (s, _) = r
		.send(
			"POST",
			&r.admin,
			"/instance/admin/transfer",
			Some(bad_password),
		)
		.await;
	assert_eq!(s, StatusCode::BAD_REQUEST);
	assert_eq!(r.admins().await, ["alice"]);

	// A recovery code works once.
	let (s, b) = transfer(Some(&recovery[0])).await;
	assert_eq!(s, StatusCode::NO_CONTENT, "{b}");
	assert_eq!(r.admins().await, ["bob"]);
	let used: i64 = sqlx::query_scalar(
		"SELECT COUNT(*) FROM recovery_codes WHERE user_id = $1 AND used_at IS NOT NULL",
	)
	.bind(alice.0)
	.fetch_one(&r.db)
	.await
	.unwrap();
	assert_eq!(used, 1);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn the_administrator_can_be_neither_suspended_nor_deleted(db: PgPool) {
	let r = Rig::new(db).await;
	let alice = r.uid("alice").await;
	for (method, path) in [
		("POST", format!("/instance/users/{alice}/suspend")),
		("DELETE", format!("/instance/users/{alice}")),
	] {
		let (s, b) = r.send(method, &r.admin, &path, None).await;
		assert_eq!(s, StatusCode::BAD_REQUEST, "{method}: {b}");
		assert!(
			b["error"].as_str().unwrap().contains("transfer the role"),
			"{b}"
		);
	}
	// Not by the service either, and the database backs it up.
	assert!(matches!(
		service::suspend_user(&r.db, alice, alice).await,
		Err(ServerError::Validation(_))
	));
	assert!(matches!(
		service::delete_user(&r.db, alice, alice).await,
		Err(ServerError::Validation(_))
	));
	assert!(
		sqlx::query("UPDATE users SET suspended_at = NOW() WHERE id = $1")
			.bind(alice.0)
			.execute(&r.db)
			.await
			.is_err()
	);
	assert_eq!(r.admins().await, ["alice"]);
	assert_eq!(r.actions().await, Vec::<String>::new());
}

/// Two requests at once never leave two administrators or none, and never a suspended one.
#[db_test(migrator = "crate::db::MIGRATOR")]
async fn racing_transfers_deletes_and_suspensions_leave_exactly_one_administrator(db: PgPool) {
	let r = Rig::new(db).await;
	let alice = r.uid("alice").await;
	let victim_n = std::sync::atomic::AtomicI64::new(0);
	let fresh = |label: &str| {
		let n = victim_n.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
		let db = r.db.clone();
		let name = format!("{label}{n}");
		async move {
			let id = UserId::generate();
			sqlx::query(
				"INSERT INTO users (id, name, email, password_hash) VALUES ($1, $2, $3, 'x')",
			)
			.bind(id.0)
			.bind(&name)
			.bind(format!("{name}@example.com"))
			.execute(&db)
			.await
			.unwrap();
			id
		}
	};
	let reset = || async {
		sqlx::query("UPDATE users SET instance_admin = FALSE, suspended_at = NULL")
			.execute(&r.db)
			.await
			.unwrap();
		sqlx::query("UPDATE users SET instance_admin = TRUE WHERE id = $1")
			.bind(alice.0)
			.execute(&r.db)
			.await
			.unwrap();
	};
	let one_admin = |label: String| {
		let db = r.db.clone();
		async move {
			let rows: Vec<(i64, bool)> = sqlx::query_as(
				"SELECT id, suspended_at IS NOT NULL FROM users WHERE instance_admin",
			)
			.fetch_all(&db)
			.await
			.unwrap();
			assert_eq!(rows.len(), 1, "{label}: {rows:?}");
			assert!(!rows[0].1, "{label}: the administrator is suspended");
			rows[0].0
		}
	};
	// Whatever the interleaving, the only refusals are the expected ones, never a database error.
	let expected =
		|e: &ServerError| matches!(e, ServerError::NotFound | ServerError::Validation(_));

	for round in 0..15 {
		// Alice hands the role to two people at the same moment: one of them gets it.
		reset().await;
		let (bob, carol) = (fresh("b").await, fresh("c").await);
		let barrier = Arc::new(tokio::sync::Barrier::new(2));
		let run = |to: UserId| {
			let (db, barrier) = (r.db.clone(), barrier.clone());
			tokio::spawn(async move {
				barrier.wait().await;
				service::move_role(&db, alice, to).await
			})
		};
		let (a, b) = (run(bob), run(carol));
		let (a, b) = (a.await.unwrap(), b.await.unwrap());
		assert_eq!(
			u8::from(a.is_ok()) + u8::from(b.is_ok()),
			1,
			"round {round}: {a:?} {b:?}"
		);
		let winner = one_admin(format!("two transfers, round {round}")).await;
		assert_eq!(winner, if a.is_ok() { bob.0 } else { carol.0 });
		for e in [a.err(), b.err()].into_iter().flatten() {
			assert!(expected(&e), "{e:?}");
		}

		// A transfer to someone racing that someone's deletion, and their suspension.
		for kind in ["delete", "suspend"] {
			reset().await;
			let target = fresh("t").await;
			let barrier = Arc::new(tokio::sync::Barrier::new(2));
			let transfer = {
				let (db, barrier) = (r.db.clone(), barrier.clone());
				tokio::spawn(async move {
					barrier.wait().await;
					service::move_role(&db, alice, target).await
				})
			};
			let other = {
				let (db, barrier) = (r.db.clone(), barrier.clone());
				tokio::spawn(async move {
					barrier.wait().await;
					if kind == "delete" {
						service::delete_user(&db, alice, target).await
					} else {
						service::suspend_user(&db, alice, target).await.map(|_| ())
					}
				})
			};
			let (transfer, other) = (transfer.await.unwrap(), other.await.unwrap());
			for e in [transfer.as_ref().err(), other.as_ref().err()]
				.into_iter()
				.flatten()
			{
				assert!(expected(e), "{kind}, round {round}: {e:?}");
			}
			let winner = one_admin(format!("{kind}, round {round}")).await;
			// Either the transfer happened first (and the target is the administrator, who
			// cannot then be removed) or the removal did (and the transfer found nobody to
			// give the role to). Never both.
			assert!(
				transfer.is_ok() != other.is_ok() || (transfer.is_err() && other.is_err()),
				"{kind}, round {round}: {transfer:?} {other:?}"
			);
			assert_eq!(
				winner,
				if transfer.is_ok() { target.0 } else { alice.0 },
				"{kind}, round {round}"
			);
		}
	}
}

// --- suspending a person -----------------------------------------------------------------------

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_suspended_person_is_out_at_once_and_back_when_lifted(db: PgPool) {
	let r = Rig::new(db).await;
	let (bob, bob_team) = r.person("bob").await;
	let bob_token = r.token_of(&bob, bob_team).await;
	let bob_id = r.uid("bob").await;
	let alice = r.uid("alice").await;
	let path = format!("/instance/users/{bob_id}");

	// Before: both credentials work.
	assert_eq!(r.get(&bob, "/teams").await.0, StatusCode::OK);
	assert_eq!(r.get(&bob_token, "/teams").await.0, StatusCode::OK);

	let (s, row) = r
		.send("POST", &r.admin, &format!("{path}/suspend"), None)
		.await;
	assert_eq!(s, StatusCode::OK, "{row}");
	assert_eq!(row["suspended"], true);
	assert!(row["suspended_at"].is_string());

	// At once, on the next request: the session and the token.
	assert_eq!(r.get(&bob, "/teams").await.0, StatusCode::UNAUTHORIZED);
	let (s, b) = r.get(&bob_token, "/teams").await;
	assert!(
		s == StatusCode::UNAUTHORIZED || s == StatusCode::FORBIDDEN,
		"{s} {b}"
	);
	// Signing in is refused with a sentence.
	let creds = json!({ "email": "bob@example.com", "password": PASSWORD });
	let (s, b) = call(
		&r.app,
		"POST",
		"/api/v1/auth/login",
		None,
		Some(creds.clone()),
	)
	.await;
	assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
	assert!(b["error"].as_str().unwrap().contains("suspended"), "{b}");
	// Sessions and tokens are gone, not just blocked.
	for table in ["sessions", "api_tokens"] {
		let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
			"SELECT COUNT(*) FROM {table} WHERE user_id = $1"
		)))
		.bind(bob_id.0)
		.fetch_one(&r.db)
		.await
		.unwrap();
		assert_eq!(n, 0, "{table}");
	}
	// His team still exists and is still his.
	let (_, team) = r
		.get(&r.admin, &format!("/instance/teams/{bob_team}"))
		.await;
	assert_eq!(team["suspended"], false);

	// The check is in the places that resolve a credential, not only in the sweep above:
	// a session or a token row that appears for a suspended person does not work.
	let session = crate::auth::session::create(&r.db, alice).await.unwrap();
	sqlx::query("UPDATE sessions SET user_id = $1 WHERE token_hash = (SELECT token_hash FROM sessions ORDER BY id DESC LIMIT 1)")
		.bind(bob_id.0)
		.execute(&r.db)
		.await
		.unwrap();
	assert_eq!(
		crate::auth::session::resolve(&r.db, &session)
			.await
			.unwrap(),
		None
	);
	assert!(matches!(
		crate::auth::session::create_with(&r.db, bob_id, crate::auth::session::Method::Sso).await,
		Err(ServerError::AccountSuspended)
	));
	let sneaky = r.token_of(&r.admin, r.admin_team).await;
	sqlx::query("UPDATE api_tokens SET user_id = $1")
		.bind(bob_id.0)
		.execute(&r.db)
		.await
		.unwrap();
	assert!(matches!(
		crate::auth::tokens::service::resolve(&r.db, &sneaky).await,
		Err(ServerError::AccountSuspended)
	));
	sqlx::query("DELETE FROM api_tokens")
		.execute(&r.db)
		.await
		.unwrap();

	// Suspending again changes nothing and writes nothing.
	let (s, _) = r
		.send("POST", &r.admin, &format!("{path}/suspend"), None)
		.await;
	assert_eq!(s, StatusCode::OK);
	assert_eq!(r.actions().await, ["admin.user_suspended"]);

	// Lifted: he signs in again, with a new session.
	let (s, row) = r
		.send("POST", &r.admin, &format!("{path}/unsuspend"), None)
		.await;
	assert_eq!(s, StatusCode::OK, "{row}");
	assert_eq!(row["suspended"], false);
	let (s, login) = call(&r.app, "POST", "/api/v1/auth/login", None, Some(creds)).await;
	assert_eq!(s, StatusCode::OK, "{login}");
	assert_eq!(
		r.get(login["token"].as_str().unwrap(), "/teams").await.0,
		StatusCode::OK
	);
	assert_eq!(
		r.actions().await,
		["admin.user_suspended", "admin.user_unsuspended"]
	);
	let (target, diff): (String, Value) = sqlx::query_as(
		"SELECT summary, diff FROM audit_events WHERE action = 'admin.user_suspended'",
	)
	.fetch_one(&r.db)
	.await
	.unwrap();
	assert!(target.contains("bob"), "{target}");
	assert_eq!(diff, json!({ "email": "bob@example.com" }));

	// Unknown people are a 404, in both directions.
	for action in ["suspend", "unsuspend"] {
		let (s, _) = r
			.send(
				"POST",
				&r.admin,
				&format!("/instance/users/1/{action}"),
				None,
			)
			.await;
		assert_eq!(s, StatusCode::NOT_FOUND);
	}
}

/// An identity provider that knows a suspended person gets a refusal, whether the identity is
/// linked already or only the email matches, and so no group sync or session follows.
#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_suspended_person_cannot_use_an_identity_provider_either(db: PgPool) {
	use crate::sso::providers::{Kind, Provider};
	use crate::sso::{Identity, signin};
	let r = Rig::new(db).await;
	r.person("bob").await;
	r.person("carol").await;
	let (alice, bob, carol) = (
		r.uid("alice").await,
		r.uid("bob").await,
		r.uid("carol").await,
	);
	sqlx::query("INSERT INTO auth_providers (id, kind, slug, name, client_id, client_secret) VALUES (900, 'oidc', 'idp', 'Idp', 'c', ''::bytea)")
		.execute(&r.db)
		.await
		.unwrap();
	sqlx::query("INSERT INTO user_identities (id, provider_id, user_id, subject, email) VALUES (901, 900, $1, 'bob-sub', 'bob@example.com')")
		.bind(bob.0)
		.execute(&r.db)
		.await
		.unwrap();
	let provider = Provider {
		id: crate::ids::AuthProviderId(900),
		team: None,
		kind: Kind::Oidc,
		slug: "idp".to_owned(),
		name: "Idp".to_owned(),
		issuer: None,
		client_id: "c".to_owned(),
		scopes: String::new(),
		jit: true,
		allow_unverified_email: false,
		group_claim: None,
		group_roles: Vec::new(),
		enabled: true,
	};
	let identity = |subject: &str, email: &str| Identity {
		subject: subject.to_owned(),
		email: Some(email.to_owned()),
		email_verified: true,
		name: "x".to_owned(),
		groups: Vec::new(),
	};
	let linked = identity("bob-sub", "bob@example.com");
	let by_email = identity("carol-sub", "carol@example.com");

	// Active: the linked identity is bob, the other asks to link carol.
	assert_eq!(
		signin::resolve(&r.st, &provider, &linked).await.unwrap(),
		signin::Resolved::User(bob)
	);
	assert_eq!(
		signin::resolve(&r.st, &provider, &by_email).await.unwrap(),
		signin::Resolved::Link(carol)
	);

	service::suspend_user(&r.db, alice, bob).await.unwrap();
	service::suspend_user(&r.db, alice, carol).await.unwrap();
	for (what, who) in [("linked", &linked), ("by email", &by_email)] {
		let got = signin::resolve(&r.st, &provider, who).await;
		assert!(
			matches!(got, Err(ServerError::AccountSuspended)),
			"{what}: {got:?}"
		);
	}
	assert_eq!(
		sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM sessions WHERE user_id IN ($1, $2)")
			.bind(bob.0)
			.bind(carol.0)
			.fetch_one(&r.db)
			.await
			.unwrap(),
		0
	);
	service::unsuspend_user(&r.db, alice, bob).await.unwrap();
	assert_eq!(
		signin::resolve(&r.st, &provider, &linked).await.unwrap(),
		signin::Resolved::User(bob)
	);
	assert!(crate::auth::users::ensure_active(&r.db, bob).await.is_ok());
}

// --- deleting a person ------------------------------------------------------------------------------

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn deleting_a_person_removes_what_is_theirs_and_names_the_teams_that_need_an_owner(
	db: PgPool,
) {
	let r = Rig::new(db).await;
	let (bob, bob_team) = r.person("bob").await;
	let (_, carol_team) = r.person("carol").await;
	let (bob_id, carol_id) = (r.uid("bob").await, r.uid("carol").await);
	r.token_of(&bob, bob_team).await;
	enrol(&r.st, bob_id).await;
	// carol is a plain member of bob's team; bob is the only Owner of it.
	let member_role: i64 =
		sqlx::query_scalar("SELECT id FROM roles WHERE team_id IS NULL AND name = 'Member'")
			.fetch_one(&r.db)
			.await
			.unwrap();
	sqlx::query(
		"INSERT INTO team_members (id, team_id, user_id, role_id) VALUES (9001, $1, $2, $3)",
	)
	.bind(bob_team)
	.bind(carol_id.0)
	.bind(member_role)
	.execute(&r.db)
	.await
	.unwrap();
	sqlx::query("INSERT INTO team_invites (id, team_id, email, role_id, token_hash, invited_by, expires_at) VALUES (9002, $1, 'bob@example.com', $2, decode(repeat('ab', 32), 'hex'), $3, NOW() + INTERVAL '1 day')")
		.bind(carol_team)
		.bind(member_role)
		.bind(carol_id.0)
		.execute(&r.db)
		.await
		.unwrap();
	let path = format!("/instance/users/{bob_id}");

	// Bob is the only Owner of his team: refused, with its name, and nothing changed.
	let before = (
		count(&r.db, "users").await,
		count(&r.db, "team_members").await,
		count(&r.db, "sessions").await,
	);
	let (s, b) = r.send("DELETE", &r.admin, &path, None).await;
	assert_eq!(s, StatusCode::CONFLICT, "{b}");
	assert!(b["error"].as_str().unwrap().contains("bob"), "{b}");
	assert_eq!(
		before,
		(
			count(&r.db, "users").await,
			count(&r.db, "team_members").await,
			count(&r.db, "sessions").await
		)
	);

	// Make carol an Owner of bob's team too, and he can go.
	let owner_role: i64 =
		sqlx::query_scalar("SELECT id FROM roles WHERE team_id IS NULL AND name = 'Owner'")
			.fetch_one(&r.db)
			.await
			.unwrap();
	sqlx::query("UPDATE team_members SET role_id = $1 WHERE id = 9001")
		.bind(owner_role)
		.execute(&r.db)
		.await
		.unwrap();
	let (users0, members0, sessions0, tokens0, totp0, recovery0, invites0) = (
		count(&r.db, "users").await,
		count(&r.db, "team_members").await,
		count(&r.db, "sessions").await,
		count(&r.db, "api_tokens").await,
		count(&r.db, "totp_credentials").await,
		count(&r.db, "recovery_codes").await,
		count(&r.db, "team_invites").await,
	);
	assert_eq!((totp0, tokens0 >= 1, recovery0 >= 1), (1, true, true));
	let (s, b) = r.send("DELETE", &r.admin, &path, None).await;
	assert_eq!(s, StatusCode::NO_CONTENT, "{b}");
	assert_eq!(count(&r.db, "users").await, users0 - 1);
	assert_eq!(
		count(&r.db, "team_members").await,
		members0 - 1,
		"his membership"
	);
	assert_eq!(count(&r.db, "sessions").await, sessions0 - 1);
	assert_eq!(count(&r.db, "api_tokens").await, tokens0 - 1);
	assert_eq!(count(&r.db, "totp_credentials").await, 0);
	assert_eq!(count(&r.db, "recovery_codes").await, 0);
	assert_eq!(
		count(&r.db, "team_invites").await,
		invites0 - 1,
		"the invitation to his address"
	);
	// Nothing anywhere points at him any more.
	assert_eq!(
		rows_pointing_at(&r.db, "users", bob_id.0).await,
		Vec::<String>::new()
	);
	// His old session is nobody's.
	assert_eq!(r.get(&bob, "/teams").await.0, StatusCode::UNAUTHORIZED);
	// The team stays with its other Owner, and the console still shows it.
	let (_, detail) = r
		.get(&r.admin, &format!("/instance/teams/{bob_team}"))
		.await;
	assert_eq!(detail["owners"], json!(["carol"]));
	// What the event keeps: his name and address, since the log cannot look him up any more.
	let (summary, diff): (String, Value) = sqlx::query_as(
		"SELECT summary, diff FROM audit_events WHERE action = 'admin.user_deleted'",
	)
	.fetch_one(&r.db)
	.await
	.unwrap();
	assert!(summary.contains("bob"), "{summary}");
	assert_eq!(diff, json!({ "email": "bob@example.com" }));

	// A second delete is a 404; carol is the sole Owner of her own team.
	assert_eq!(
		r.send("DELETE", &r.admin, &path, None).await.0,
		StatusCode::NOT_FOUND
	);
	let (s, b) = r
		.send(
			"DELETE",
			&r.admin,
			&format!("/instance/users/{carol_id}"),
			None,
		)
		.await;
	assert_eq!(s, StatusCode::CONFLICT, "{b}");
	assert!(b["error"].as_str().unwrap().contains("carol"), "{b}");
}

// --- teams ---------------------------------------------------------------------------------------------

/// A fake agent: records the containers it was told to stop, and starts anything.
fn fake_agent(st: &AppState) -> Arc<Mutex<Vec<String>>> {
	let stopped = Arc::new(Mutex::new(Vec::new()));
	let seen = stopped.clone();
	let agent = Router::new()
		.route(
			"/v1/health",
			axum::routing::get(|| async {
				axum::Json(proto::Health {
					version: "0.1.3".to_owned(),
					podman_version: "6".to_owned(),
					features: vec![proto::FEATURE_EGRESS.to_owned()],
					rootless: None,
					egress: None,
					runtimes: Vec::new(),
					default_runtime: None,
					unfiltered_routes: Vec::new(),
				})
			}),
		)
		.route(
			"/v1/deploy",
			post(|_: Bytes| async {
				let event = json!({ "type": "deployed", "container_id": "c1", "image": "docker.io/traefik/whoami@sha256:0000000000000000000000000000000000000000000000000000000000000001", "commit_sha": null });
				([(header::CONTENT_TYPE, "application/x-ndjson")], format!("{event}\n")).into_response()
			}),
		)
		.route(
			"/v1/containers/{id}/stop",
			post(move |Path(id): Path<String>| async move {
				seen.lock().unwrap().push(id);
				StatusCode::NO_CONTENT
			}),
		);
	let listener = tokio::net::UnixListener::bind(&st.config.local_agent_socket).unwrap();
	tokio::spawn(async move { axum::serve(listener, agent).await.unwrap() });
	stopped
}

fn renamed() -> Value {
	json!({ "name": "renamed", "slug": "who", "container_port": 80, "image": "docker.io/traefik/whoami:v1.10", "cpu_limit": 0.5, "memory_limit_mb": 256 })
}

struct Work {
	project: i64,
	app: i64,
}

/// A project of `team` with an image application that was deployed and runs.
async fn deployed(r: &Rig, token: &str, team: i64) -> Work {
	let (s, project) = r
		.send(
			"POST",
			token,
			&format!("/teams/{team}/projects"),
			Some(json!({ "name": "web", "slug": "web" })),
		)
		.await;
	assert!(s.is_success(), "{project}");
	let project = project["id"].as_i64().unwrap();
	let server = server_id(&r.db, team).await;
	let (s, app) = r
		.send(
			"POST",
			token,
			&format!("/teams/{team}/projects/{project}/applications"),
			Some(json!({ "name": "who", "slug": "who", "server_id": server, "container_port": 80, "image": "docker.io/traefik/whoami:v1.10" })),
		)
		.await;
	assert!(s.is_success(), "{app}");
	let app = app["id"].as_i64().unwrap();
	run_deploy(r, app).await.unwrap();
	Work { project, app }
}

async fn run_deploy(r: &Rig, app: i64) -> Result<(), crate::jobs::JobFailure> {
	let application = crate::applications::find_by_id(&r.db, crate::ids::ApplicationId(app))
		.await
		.unwrap()
		.unwrap();
	let queued = crate::deployments::queue(&r.st, &application, None, None)
		.await
		.unwrap();
	let job = crate::jobs::latest_for(&r.db, crate::jobs::JobKind::Deploy, queued.id.0)
		.await
		.unwrap()
		.expect("a deploy job");
	let mut log = r.st.logs.open(job.id).await.unwrap();
	let done = crate::deployments::run::run(&r.st, &job, &CancellationToken::new(), &mut log).await;
	log.finish().await;
	done
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_suspended_team_can_be_read_but_nothing_is_deployed_created_or_changed(db: PgPool) {
	let st = state(db.clone());
	let stopped = fake_agent(&st);
	let r = Rig::with_state(db, st).await;
	let (bob, team) = r.person("bob").await;
	let work = deployed(&r, &bob, team).await;
	let base = format!("/teams/{team}/projects/{}/applications", work.project);

	let (s, b) = r
		.send(
			"POST",
			&r.admin,
			&format!("/instance/teams/{team}/suspend"),
			Some(json!({})),
		)
		.await;
	assert_eq!(s, StatusCode::OK, "{b}");
	assert_eq!(b["suspended"], true);
	assert_eq!(b["stopped"], Value::Null);
	assert!(
		stopped.lock().unwrap().is_empty(),
		"nothing was asked to stop"
	);

	// Reads work, so the owners can see why.
	for path in [
		format!("/teams/{team}/projects"),
		base.clone(),
		format!("{base}/{}/deployments", work.app),
		format!("/teams/{team}/members"),
		format!("/teams/{team}/usage"),
	] {
		assert_eq!(r.get(&bob, &path).await.0, StatusCode::OK, "{path}");
	}
	// Changes of every kind are refused with the sentence.
	for (method, path, body) in [
		(
			"POST",
			format!("/teams/{team}/projects"),
			json!({ "name": "x", "slug": "x" }),
		),
		("PATCH", format!("{base}/{}", work.app), renamed()),
		(
			"POST",
			format!("{base}/{}/deployments", work.app),
			json!({}),
		),
		("POST", format!("{base}/{}/restart", work.app), json!({})),
		("POST", format!("{base}/{}/stop", work.app), json!({})),
		("DELETE", format!("{base}/{}", work.app), json!({})),
	] {
		let (s, b) = r.send(method, &bob, &path, Some(body)).await;
		assert_eq!(s, StatusCode::FORBIDDEN, "{method} {path}: {b}");
		assert!(
			b["error"].as_str().unwrap().contains("suspended"),
			"{method} {path}: {b}"
		);
	}
	// A deploy that was queued before, or any other path to the guard, ends the same way.
	let failed = run_deploy(&r, work.app).await;
	assert!(
		failed.is_err(),
		"a queued deploy of a suspended team must not run"
	);
	assert!(stopped.lock().unwrap().is_empty());
	// Other teams are untouched, and so is the administrator's own.
	let (s, _) = r
		.send(
			"POST",
			&r.admin,
			&format!("/teams/{}/projects", r.admin_team),
			Some(json!({ "name": "ok", "slug": "ok" })),
		)
		.await;
	assert!(s.is_success());

	// Lifted, bob changes things again.
	let (s, _) = r
		.send(
			"POST",
			&r.admin,
			&format!("/instance/teams/{team}/unsuspend"),
			None,
		)
		.await;
	assert_eq!(s, StatusCode::OK);
	let (s, b) = r
		.send(
			"PATCH",
			&bob,
			&format!("{base}/{}", work.app),
			Some(renamed()),
		)
		.await;
	assert_eq!(s, StatusCode::OK, "{b}");
	run_deploy(&r, work.app).await.unwrap();

	// Once in the team's own log and once where the administrator reads.
	assert_eq!(
		r.actions().await,
		[
			"admin.team_suspended",
			"admin.team_suspended",
			"admin.team_unsuspended",
			"admin.team_unsuspended"
		]
	);
	// The owners' own log carries both, since the event is written in their team.
	let in_team: Vec<String> = sqlx::query_scalar(
		"SELECT action FROM audit_events WHERE team_id = $1 AND action LIKE 'admin.%' ORDER BY id",
	)
	.bind(team)
	.fetch_all(&r.db)
	.await
	.unwrap();
	assert_eq!(in_team, ["admin.team_suspended", "admin.team_unsuspended"]);
}

/// What a person queued stops with them; what nobody queued (a webhook, a schedule) does not.
#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_queued_deploy_of_a_suspended_person_fails_and_a_webhook_one_runs(db: PgPool) {
	let st = state(db.clone());
	fake_agent(&st);
	let r = Rig::with_state(db, st).await;
	let (bob, team) = r.person("bob").await;
	let work = deployed(&r, &bob, team).await;
	let (alice, bob_id) = (r.uid("alice").await, r.uid("bob").await);
	let app = crate::applications::find_by_id(&r.db, crate::ids::ApplicationId(work.app))
		.await
		.unwrap()
		.unwrap();

	let run_queued = |by: Option<UserId>| {
		let (st, db, app) = (r.st.clone(), r.db.clone(), app.clone());
		async move {
			let queued = crate::deployments::queue(&st, &app, by, None)
				.await
				.unwrap();
			let job = crate::jobs::latest_for(&db, crate::jobs::JobKind::Deploy, queued.id.0)
				.await
				.unwrap()
				.expect("a deploy job");
			let mut log = st.logs.open(job.id).await.unwrap();
			let done =
				crate::deployments::run::run(&st, &job, &CancellationToken::new(), &mut log).await;
			log.finish().await;
			done
		}
	};
	let by_bob = {
		let queued = crate::deployments::queue(&r.st, &app, Some(bob_id), None)
			.await
			.unwrap();
		queued.id.0
	};
	service::suspend_user(&r.db, alice, bob_id).await.unwrap();
	let job = crate::jobs::latest_for(&r.db, crate::jobs::JobKind::Deploy, by_bob)
		.await
		.unwrap()
		.expect("bob's job is still queued");
	let mut log = r.st.logs.open(job.id).await.unwrap();
	let refused =
		crate::deployments::run::run(&r.st, &job, &CancellationToken::new(), &mut log).await;
	log.finish().await;
	match refused {
		Err(crate::jobs::JobFailure::Failed(message)) => {
			assert!(message.contains("suspended"), "{message}");
		}
		other => panic!("{other:?}"),
	}
	// A webhook starts a deploy for the application, not for a person: the team's own work
	// goes on while only the person is out.
	run_queued(None).await.unwrap();
}

/// A deploy someone queued does not run once an Owner has removed them from the team.
#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_queued_deploy_of_a_removed_member_fails(db: PgPool) {
	let st = state(db.clone());
	fake_agent(&st);
	let r = Rig::with_state(db, st).await;
	let (bob, team) = r.person("bob").await;
	let work = deployed(&r, &bob, team).await;
	let (alice_id, bob_id) = (r.uid("alice").await, r.uid("bob").await);
	crate::tests::join_by_invite(&r.app, &bob, team, &r.admin, "alice@example.com", 1).await;
	let app = crate::applications::find_by_id(&r.db, crate::ids::ApplicationId(work.app))
		.await
		.unwrap()
		.unwrap();
	let queued = crate::deployments::queue(&r.st, &app, Some(bob_id), None)
		.await
		.unwrap();
	crate::members::service::remove(&r.db, alice_id, crate::ids::TeamId(team), bob_id)
		.await
		.unwrap();
	let job = crate::jobs::latest_for(&r.db, crate::jobs::JobKind::Deploy, queued.id.0)
		.await
		.unwrap()
		.expect("bob's job is still queued");
	let mut log = r.st.logs.open(job.id).await.unwrap();
	let refused =
		crate::deployments::run::run(&r.st, &job, &CancellationToken::new(), &mut log).await;
	log.finish().await;
	match refused {
		Err(crate::jobs::JobFailure::Failed(message)) => {
			assert!(message.contains("removed from the team"), "{message}");
		}
		other => panic!("{other:?}"),
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn suspending_with_stop_queues_the_stops(db: PgPool) {
	let st = state(db.clone());
	let stopped = fake_agent(&st);
	let r = Rig::with_state(db, st).await;
	let (bob, team) = r.person("bob").await;
	let work = deployed(&r, &bob, team).await;
	let server = server_id(&r.db, team).await;
	// A running database and a stopped one.
	let mut dbs = Vec::new();
	for name in ["main", "idle"] {
		let (s, d) = r
			.send(
				"POST",
				&bob,
				&format!("/teams/{team}/projects/{}/databases", work.project),
				Some(json!({ "name": name, "engine": "postgres", "server_id": server })),
			)
			.await;
		assert!(s.is_success(), "{d}");
		dbs.push(d["id"].as_i64().unwrap());
	}
	crate::tests::dbs::set_state(&r.db, dbs[0], "running", Some("db-c")).await;
	crate::tests::dbs::set_state(&r.db, dbs[1], "stopped", None).await;
	let before = count(&r.db, "jobs").await;

	let (s, b) = r
		.send(
			"POST",
			&r.admin,
			&format!("/instance/teams/{team}/suspend"),
			Some(json!({ "stop": true })),
		)
		.await;
	assert_eq!(s, StatusCode::OK, "{b}");
	assert_eq!(
		b["stopped"],
		json!({ "applications": 1, "databases": 1, "models": 0, "stacks": 0, "buckets": 0, "sandboxes": 0, "failed": [] })
	);
	assert_eq!(*stopped.lock().unwrap(), ["c1"]);
	let status: String = sqlx::query_scalar(
		"SELECT status FROM deployments WHERE application_id = $1 ORDER BY id DESC LIMIT 1",
	)
	.bind(work.app)
	.fetch_one(&r.db)
	.await
	.unwrap();
	assert_eq!(status, "stopped");
	// One stop job, for the database that ran.
	assert_eq!(count(&r.db, "jobs").await, before + 1);
	assert_eq!(
		crate::tests::dbs::job_kinds(&r.db, dbs[0])
			.await
			.last()
			.map(String::as_str),
		Some("database_stop")
	);
	assert!(
		!crate::tests::dbs::job_kinds(&r.db, dbs[1])
			.await
			.contains(&"database_stop".to_owned())
	);
	// Unsuspending does not start anything again.
	r.send(
		"POST",
		&r.admin,
		&format!("/instance/teams/{team}/unsuspend"),
		None,
	)
	.await;
	assert_eq!(count(&r.db, "jobs").await, before + 1);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn deleting_a_team_needs_it_empty_and_says_what_is_left(db: PgPool) {
	let st = state(db.clone());
	fake_agent(&st);
	let r = Rig::with_state(db, st).await;
	let (bob, team) = r.person("bob").await;
	let work = deployed(&r, &bob, team).await;
	let server = server_id(&r.db, team).await;
	let (s, _) = r
		.send(
			"POST",
			&bob,
			&format!("/teams/{team}/projects/{}/databases", work.project),
			Some(json!({ "name": "main", "engine": "postgres", "server_id": server })),
		)
		.await;
	assert!(s.is_success());
	let path = format!("/instance/teams/{team}");
	let (teams0, members0) = (
		count(&r.db, "teams").await,
		count(&r.db, "team_members").await,
	);

	let (s, b) = r.send("DELETE", &r.admin, &path, None).await;
	assert_eq!(s, StatusCode::CONFLICT, "{b}");
	assert!(
		b["error"]
			.as_str()
			.unwrap()
			.contains("1 application, 1 database"),
		"{b}"
	);
	assert_eq!(
		(
			count(&r.db, "teams").await,
			count(&r.db, "team_members").await
		),
		(teams0, members0)
	);
	let (_, detail) = r.get(&r.admin, &path).await;
	assert_eq!(detail["resources"]["applications"], 1);

	// The resources go, and then the team can.
	sqlx::query("DELETE FROM applications")
		.execute(&r.db)
		.await
		.unwrap();
	sqlx::query("DELETE FROM databases")
		.execute(&r.db)
		.await
		.unwrap();
	let (s, b) = r.send("DELETE", &r.admin, &path, None).await;
	assert_eq!(s, StatusCode::NO_CONTENT, "{b}");
	assert_eq!(count(&r.db, "teams").await, teams0 - 1);
	assert_eq!(count(&r.db, "team_members").await, members0 - 1);
	assert_eq!(
		rows_pointing_at(&r.db, "teams", team).await,
		Vec::<String>::new()
	);
	assert_eq!(
		r.get(&bob, &format!("/teams/{team}/projects")).await.0,
		StatusCode::NOT_FOUND
	);
	assert_eq!(
		r.send("DELETE", &r.admin, &path, None).await.0,
		StatusCode::NOT_FOUND
	);
	assert_eq!(
		r.actions().await.last().map(String::as_str),
		Some("admin.team_deleted")
	);

	// A team that only has this host's own `local` server is empty enough; a server it added is not.
	let (_, carol_team) = r.person("carol").await;
	sqlx::query("INSERT INTO ssh_keys (id, team_id, name, algorithm, private_key) VALUES (776, $1, 'k', 'ed25519', ''::bytea)")
		.bind(carol_team)
		.execute(&r.db)
		.await
		.unwrap();
	sqlx::query("INSERT INTO servers (id, team_id, name, hostname, ssh_user, ssh_key_id, podman_socket_path, status) VALUES (777, $1, 'own', 'example.com', 'root', 776, '/run/podman.sock', 'pending')")
		.bind(carol_team)
		.execute(&r.db)
		.await
		.unwrap();
	let (s, b) = r
		.send(
			"DELETE",
			&r.admin,
			&format!("/instance/teams/{carol_team}"),
			None,
		)
		.await;
	assert_eq!(s, StatusCode::CONFLICT, "{b}");
	assert!(b["error"].as_str().unwrap().contains("1 server"), "{b}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn extreme_page_values_and_ids_are_handled(db: PgPool) {
	let r = Rig::new(db).await;
	let q = Query {
		search: Some("x".repeat(10_000)),
		limit: Some(i64::MAX),
		offset: Some(i64::MIN),
	};
	assert_eq!((q.limit(), q.offset()), (service::MAX_LIMIT, 0));
	let alice = r.uid("alice").await;
	assert_eq!(service::users(&r.db, alice, &q).await.unwrap().total, 0);
	assert_eq!(
		service::users(&r.db, alice, &Query::default())
			.await
			.unwrap()
			.total,
		1
	);
	for path in [
		"/instance/users/abc",
		"/instance/teams/-",
		"/instance/users/99999999999999999999",
	] {
		let (s, _) = r.get(&r.admin, path).await;
		assert!(
			s == StatusCode::BAD_REQUEST || s == StatusCode::NOT_FOUND,
			"{path}: {s}"
		);
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_transfer_with_a_wrong_password_is_throttled_like_a_wrong_sign_in(db: PgPool) {
	use crate::throttle::ACCOUNT_LIMIT;

	let r = Rig::new(db).await;
	let (bobs, _) = r.person("bob").await;
	let bob = r.uid("bob").await.0;
	let alice = r.uid("alice").await;
	let transfer = |password: &str| {
		let body = json!({ "user_id": bob, "password": password });
		let r = &r;
		async move {
			r.send("POST", &r.admin, "/instance/admin/transfer", Some(body))
				.await
		}
	};
	let failures = || async {
		sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM auth_failures WHERE subject = $1")
			.bind(format!("u:{}", alice.0))
			.fetch_one(&r.db)
			.await
			.unwrap()
	};

	for n in 1..=ACCOUNT_LIMIT {
		let (s, b) = transfer("wrong password here").await;
		assert_eq!(s, StatusCode::BAD_REQUEST, "guess {n}: {b}");
		assert_eq!(
			failures().await,
			n,
			"each wrong password is one failure of the account"
		);
	}
	let locked: i64 =
		sqlx::query_scalar("SELECT COUNT(*) FROM audit_events WHERE action = 'session.locked'")
			.fetch_one(&r.db)
			.await
			.unwrap();
	assert_eq!(locked, 1, "the lockout is audited, as for a sign-in");
	crate::tests::throttle::hold(&r.db).await;

	// Locked: even the right password is refused, and nothing moves.
	let (s, b) = transfer(PASSWORD).await;
	assert_eq!(s, StatusCode::TOO_MANY_REQUESTS, "{b}");
	assert_eq!(r.admins().await, ["alice"]);
	// It is the account's lock, the one the sign-in page asks: the same counter, not a copy.
	let (s, b) = call(
		&r.app,
		"POST",
		"/api/v1/auth/login",
		None,
		Some(json!({ "email": "alice@example.com", "password": PASSWORD })),
	)
	.await;
	assert_eq!(s, StatusCode::TOO_MANY_REQUESTS, "{b}");
	// The session already open keeps working: the lock is on signing in, not on holders.
	let (s, _) = r.get(&r.admin, "/instance/users").await;
	assert_eq!(s, StatusCode::OK);

	// Only the administrator's own session counts against the administrator: someone else's
	// wrong guesses at the same route are 404 before any password is looked at.
	let before = failures().await;
	let (s, _) = r
		.send(
			"POST",
			&bobs,
			"/instance/admin/transfer",
			Some(json!({ "user_id": bob, "password": "wrong password here" })),
		)
		.await;
	assert_eq!(s, StatusCode::NOT_FOUND);
	assert_eq!(failures().await, before, "not booked against alice");

	// The wait ends, and the right password then works and clears the count.
	crate::throttle::clear_account(&r.db, alice).await;
	let (s, b) = transfer(PASSWORD).await;
	assert_eq!(s, StatusCode::NO_CONTENT, "{b}");
	assert_eq!(r.admins().await, ["bob"]);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn the_team_detail_lists_what_blocks_a_delete_in_the_words_of_the_409(db: PgPool) {
	let r = Rig::new(db).await;
	let (bob, team) = r.person("bob").await;
	let (carol, carol_team) = r.person("carol").await;
	let path = format!("/instance/teams/{team}");

	// Nothing in the way: every count is zero and the delete is open.
	let (s, b) = r.get(&r.admin, &path).await;
	assert_eq!(s, StatusCode::OK, "{b}");
	let empty = json!({
		"applications": 0, "databases": 0, "models": 0, "stacks": 0, "servers": 0,
		"model_files": 0, "tunnels": 0, "dns_providers": 0, "volume_sources": 0, "buckets": 0, "control_plane_backup": false,
		"borrowers": [], "deletable": true, "blockers": [],
	});
	assert_eq!(b["resources"], empty, "{b}");

	// A model file, a tunnel, podkit's own backups and another team's application on the
	// team's server: none of them an application, database, model, stack or server.
	let server = server_id(&r.db, team).await;
	let (s, project) = r
		.send(
			"POST",
			&carol,
			&format!("/teams/{carol_team}/projects"),
			Some(json!({ "name": "shop", "slug": "shop" })),
		)
		.await;
	assert!(s.is_success(), "{project}");
	let carol_project = project["id"].as_i64().unwrap();
	crate::tests::seed_application_on(&r.db, carol_project, server).await;
	for sql in [
		"INSERT INTO model_files (id, team_id, server_id, repo, revision, selection, total_bytes, status, volume_name)
			VALUES (7100, $1, $2, 'o/m', 'main', '[]', 10, 'ready', 'weights-7100')",
		"INSERT INTO cloudflare_accounts (id, team_id, name, account_id, api_token)
			VALUES (8001, $1, 'cf', 'acct', '\\x00')",
		"INSERT INTO server_tunnels (server_id, cloudflare_account_id, tunnel_id, tunnel_token)
			VALUES ($2, 8001, 'tunnel', '\\x00')",
		"INSERT INTO control_plane_backup_settings (server_id, container, pg_user, pg_database, schedule)
			VALUES ($2, 'pg', 'podkit', 'podkit', '0 3 * * *')",
	] {
		sqlx::query(sql)
			.bind(team)
			.bind(server)
			.execute(&r.db)
			.await
			.unwrap();
	}
	let (s, b) = r.get(&r.admin, &path).await;
	assert_eq!(s, StatusCode::OK, "{b}");
	let resources = &b["resources"];
	assert_eq!(resources["model_files"], 1, "{b}");
	assert_eq!(resources["tunnels"], 1, "{b}");
	assert_eq!(resources["control_plane_backup"], true, "{b}");
	assert_eq!(
		resources["borrowers"],
		json!([{ "team": "carol", "count": 1 }]),
		"{b}"
	);
	assert_eq!(resources["deletable"], false, "{b}");

	// The blockers are the 409 of the delete, word for word, for the console and for the owner.
	let (s, refused) = r.send("DELETE", &r.admin, &path, None).await;
	assert_eq!(s, StatusCode::CONFLICT, "{refused}");
	let blockers: Vec<&str> = resources["blockers"]
		.as_array()
		.unwrap()
		.iter()
		.map(|v| v.as_str().unwrap())
		.collect();
	assert_eq!(
		blockers,
		[
			"bob still has 1 model file, 1 tunnel. Delete them first, or suspend the team instead. podkit's own backups use a server or backup target of bob: choose others under Settings → Registration → Backup of podkit itself first.",
			"bob lends a server that other teams still use: carol (1 thing). They must move or delete them first.",
		]
	);
	assert_eq!(blockers.join(" "), refused["error"].as_str().unwrap());
	let (s, owner) = call(
		&r.app,
		"DELETE",
		&format!("/api/v1/teams/{team}?confirm=bob"),
		Some(&bob),
		None,
	)
	.await;
	assert_eq!(s, StatusCode::CONFLICT, "{owner}");
	assert_eq!(owner["error"], refused["error"]);

	// Cleared, the same page says it is open and the delete goes through.
	for sql in [
		"DELETE FROM applications",
		"DELETE FROM control_plane_backup_settings",
		"DELETE FROM server_tunnels",
		"DELETE FROM model_files",
	] {
		sqlx::query(sql).execute(&r.db).await.unwrap();
	}
	let (_, b) = r.get(&r.admin, &path).await;
	assert_eq!(b["resources"], empty, "{b}");
	assert_eq!(
		r.send("DELETE", &r.admin, &path, None).await.0,
		StatusCode::NO_CONTENT
	);
}

/// Records the fields of every event it is given, as one line of `name=value` pairs.
struct Lines(Arc<Mutex<Vec<String>>>);

impl tracing::Subscriber for Lines {
	fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
		true
	}
	fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
		tracing::span::Id::from_u64(1)
	}
	fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
	fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
	fn enter(&self, _: &tracing::span::Id) {}
	fn exit(&self, _: &tracing::span::Id) {}
	fn event(&self, event: &tracing::Event<'_>) {
		struct Fields(String);
		impl tracing::field::Visit for Fields {
			fn record_debug(&mut self, f: &tracing::field::Field, v: &dyn std::fmt::Debug) {
				use std::fmt::Write;
				let _ = write!(self.0, "{}={v:?} ", f.name());
			}
		}
		let mut fields = Fields(String::new());
		event.record(&mut fields);
		self.0.lock().unwrap().push(fields.0);
	}
}

#[test]
fn an_event_no_team_can_read_is_logged_by_action_and_ids_only() {
	let seen = Arc::new(Mutex::new(Vec::new()));
	let target = crate::audit::Target::new("user", UserId(77)).named("Dana Doe");
	tracing::subscriber::with_default(Lines(seen.clone()), || {
		service::log_unrecorded("admin.user_deleted", UserId(5), &target);
	});
	let lines = seen.lock().unwrap();
	assert_eq!(
		*lines,
		[
			"message=no team of the actor can read the audit log, so the event is only logged action=\"admin.user_deleted\" actor=5 target_kind=\"user\" target_id=77 "
		]
	);
}
