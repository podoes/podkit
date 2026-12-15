//! An Owner deletes their own team (#321): who may, what the typed name guards, what is left
//! behind, and what runs at the same moment. `cargo test -p podkit-core --lib -- teams::delete_tests`.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::Barrier;

use crate::admin::service as admin;
use crate::error::ServerError;
use crate::ids::{RoleId, TeamId, UserId};
use crate::members::service as members;
use crate::tests::{
	call, count, db_test, rows_pointing_at, seed_app_and_database, signup, state, user_id,
	user_with_team,
};

const OWNER: i64 = 1;
const MEMBER: i64 = 2;
const ADMIN: i64 = 3;
const DEVELOPER: i64 = 4;
const VIEWER: i64 = 5;

async fn app_of(db: PgPool) -> Router {
	crate::routes::routes(state(db)).await.unwrap()
}

fn team_path(team: i64) -> String {
	format!("/api/v1/teams/{team}")
}

async fn delete(app: &Router, token: &str, team: i64, confirm: &str) -> (StatusCode, Value) {
	call(
		app,
		"DELETE",
		&team_path(team),
		Some(token),
		Some(json!({ "confirm": confirm })),
	)
	.await
}

/// `name` joins `team` with `role`; returns their session token.
async fn joined(app: &Router, owner: &str, team: i64, name: &str, role: i64) -> String {
	let token = signup(app, name).await;
	let (s, b) = call(
		app,
		"POST",
		&format!("{}/members", team_path(team)),
		Some(owner),
		Some(json!({ "email": format!("{name}@example.com"), "role_id": role })),
	)
	.await;
	assert!(s.is_success(), "add {name}: {s} {b}");
	token
}

async fn teams(db: &PgPool, slug: &str) -> i64 {
	sqlx::query_scalar("SELECT COUNT(*) FROM teams WHERE slug = $1")
		.bind(slug)
		.fetch_one(db)
		.await
		.unwrap()
}

/// What a refused delete must not change.
async fn rows(db: &PgPool) -> (i64, i64, i64, i64) {
	(
		count(db, "teams").await,
		count(db, "team_members").await,
		count(db, "projects").await,
		count(db, "roles").await,
	)
}

/// The instance administrator (the first account), then `bob`: the Owner of his own team
/// `bob` and of a second one, `bob-two`, where the event of his delete is written.
struct World {
	app: Router,
	state: crate::state::AppState,
	db: PgPool,
	bob: String,
	team: i64,
	second: i64,
}

impl World {
	async fn new(db: PgPool) -> Self {
		let state = state(db.clone());
		let app = crate::routes::routes(state.clone()).await.unwrap();
		user_with_team(&app, "alice").await;
		let (bob, team) = user_with_team(&app, "bob").await;
		let (s, second) = call(
			&app,
			"POST",
			"/api/v1/teams",
			Some(&bob),
			Some(json!({ "name": "bob-two", "slug": "bob-two" })),
		)
		.await;
		assert!(s.is_success(), "{second}");
		Self {
			app,
			state,
			db,
			bob,
			team,
			second: second["id"].as_i64().unwrap(),
		}
	}

	/// Puts at least one row of every kind a team owns into `team`.
	async fn furnish(&self) {
		let t = self.team;
		let (s, project) = call(
			&self.app,
			"POST",
			&format!("{}/projects", team_path(t)),
			Some(&self.bob),
			Some(json!({ "name": "Web", "slug": "web" })),
		)
		.await;
		assert!(s.is_success(), "{project}");
		for (path, body) in [
			(
				"api-tokens",
				json!({ "name": "ci", "scopes": ["read", "write"] }),
			),
			(
				"invites",
				json!({ "email": "dana@example.com", "role_id": MEMBER }),
			),
			(
				"roles",
				json!({ "name": "QA", "permissions": [{ "action": "read", "resource": "project" }] }),
			),
		] {
			let (s, b) = call(
				&self.app,
				"POST",
				&format!("{}/{path}", team_path(t)),
				Some(&self.bob),
				Some(body),
			)
			.await;
			assert!(s.is_success(), "{path}: {s} {b}");
		}
		joined(&self.app, &self.bob, t, "carol", DEVELOPER).await;
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn an_owner_deleting_a_team_removes_the_networks_of_its_environments(db: PgPool) {
	networks_go_with_the_team(db, false).await;
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn the_administrator_deleting_a_team_removes_the_networks_of_its_environments(db: PgPool) {
	networks_go_with_the_team(db, true).await;
}

/// Deleting a team takes the Podman networks of its environments off the servers.
async fn networks_go_with_the_team(db: PgPool, by_admin: bool) {
	use axum::http::Method;
	use axum::response::IntoResponse;

	{
		let w = World::new(db.clone()).await;
		let (s, project) = call(
			&w.app,
			"POST",
			&format!("{}/projects", team_path(w.team)),
			Some(&w.bob),
			Some(json!({ "name": "Web", "slug": "web" })),
		)
		.await;
		assert!(s.is_success(), "{project}");
		let env: i64 = sqlx::query_scalar("SELECT id FROM environments WHERE project_id = $1")
			.bind(project["id"].as_i64().unwrap())
			.fetch_one(&w.db)
			.await
			.unwrap();
		let name = format!("podkit-env-{env}");
		// The server is the administrator's: a team that owns one cannot be deleted.
		let alice_team: i64 = sqlx::query_scalar("SELECT id FROM teams WHERE slug = 'alice'")
			.fetch_one(&w.db)
			.await
			.unwrap();
		let server = crate::tests::server_id(&w.db, alice_team).await;
		sqlx::query(
			"INSERT INTO networks (id, team_id, server_id, name, slug, kind, environment_id, podman_name)
			VALUES (7701, $1, $2, $3, $3, 'environment', $4, $3)",
		)
		.bind(w.team)
		.bind(server)
		.bind(&name)
		.bind(env)
		.execute(&w.db)
		.await
		.unwrap();
		let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
		let (log, listed) = (seen.clone(), name.clone());
		let router = Router::new().fallback(move |method: Method, uri: axum::http::Uri| {
			let (log, listed) = (log.clone(), listed.clone());
			async move {
				if method == Method::GET && uri.path() == "/v1/networks" {
					return axum::Json(json!([{
						"name": listed, "internal": false, "driver": "bridge", "containers": []
					}]))
					.into_response();
				}
				if method == Method::DELETE && uri.path().starts_with("/v1/networks/") {
					log.lock().unwrap().push(uri.path().to_owned());
					return StatusCode::NO_CONTENT.into_response();
				}
				StatusCode::NOT_FOUND.into_response()
			}
		});
		let listener = tokio::net::UnixListener::bind(&w.state.config.local_agent_socket).unwrap();
		tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

		if by_admin {
			let alice = UserId(user_id(&w.db, "alice").await);
			admin::delete_team(&w.state, alice, TeamId(w.team))
				.await
				.unwrap();
		} else {
			let (s, b) = delete(&w.app, &w.bob, w.team, "bob").await;
			assert_eq!(s, StatusCode::NO_CONTENT, "{b}");
		}

		let end = std::time::Instant::now() + Duration::from_secs(5);
		while seen.lock().unwrap().is_empty() && std::time::Instant::now() < end {
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
		assert_eq!(
			*seen.lock().unwrap(),
			[format!("/v1/networks/{name}")],
			"by_admin: {by_admin}"
		);
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn an_owner_deletes_the_team_with_its_slug_and_everything_it_owned_goes(db: PgPool) {
	let w = World::new(db).await;
	w.furnish().await;
	let before = rows_pointing_at(&w.db, "teams", w.team).await;
	for expected in [
		"api_tokens.team_id: 1",
		"projects.team_id: 1",
		"roles.team_id: 1",
		"team_invites.team_id: 1",
		"team_members.team_id: 2",
	] {
		assert!(
			before.iter().any(|r| r == expected),
			"{expected} in {before:?}"
		);
	}
	let teams_before = count(&w.db, "teams").await;

	let (s, b) = delete(&w.app, &w.bob, w.team, "bob").await;
	assert_eq!(s, StatusCode::NO_CONTENT, "{b}");

	assert_eq!(count(&w.db, "teams").await, teams_before - 1);
	assert_eq!(
		rows_pointing_at(&w.db, "teams", w.team).await,
		Vec::<String>::new()
	);
	let carol: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM team_members WHERE user_id = $1")
		.bind(user_id(&w.db, "carol").await)
		.fetch_one(&w.db)
		.await
		.unwrap();
	assert_eq!(carol, 0, "carol keeps the account and loses the membership");
	assert_eq!(
		count(&w.db, "users").await,
		3,
		"people are not deleted with a team"
	);

	// The Owner's other team is intact and is where the event lives; the audit log of the
	// deleted team went with it.
	let (s, listed) = call(&w.app, "GET", "/api/v1/teams", Some(&w.bob), None).await;
	assert_eq!(s, StatusCode::OK);
	assert_eq!(
		listed
			.as_array()
			.unwrap()
			.iter()
			.map(|t| t["slug"].as_str().unwrap())
			.collect::<Vec<_>>(),
		["bob-two"]
	);
	let event: (i64, i64, String, String, Value) = sqlx::query_as(
		"SELECT team_id, actor_user_id, actor_kind, summary, diff FROM audit_events
		WHERE action = 'team.delete'",
	)
	.fetch_one(&w.db)
	.await
	.unwrap();
	assert_eq!(event.0, w.second);
	assert_eq!(event.1, user_id(&w.db, "bob").await);
	assert_eq!(event.2, "user");
	assert_eq!(event.3, "Deleted team bob");
	assert_eq!(event.4, json!({ "name": "bob" }));

	// Gone is gone: the same call is now a stranger's.
	let (s, _) = delete(&w.app, &w.bob, w.team, "bob").await;
	assert_eq!(s, StatusCode::NOT_FOUND);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn the_typed_slug_must_match_and_nothing_is_deleted_without_it(db: PgPool) {
	let w = World::new(db).await;
	w.furnish().await;
	let (s, _) = call(
		&w.app,
		"PATCH",
		&format!(
			"{}/members/{}",
			team_path(w.team),
			user_id(&w.db, "carol").await
		),
		Some(&w.bob),
		Some(json!({ "role_id": VIEWER })),
	)
	.await;
	assert_eq!(s, StatusCode::NO_CONTENT);
	let before = rows(&w.db).await;
	// Renaming does not change what is asked for: it is the slug, which never changes.
	crate::teams::service::rename(
		&w.db,
		UserId(user_id(&w.db, "bob").await),
		TeamId(w.team),
		"Bob & Co",
	)
	.await
	.unwrap();

	for typed in [
		"", "   ", "Bob", "BOB", "bo", "bob-two", "Bob & Co", "bob bob",
	] {
		let (s, b) = delete(&w.app, &w.bob, w.team, typed).await;
		assert_eq!(s, StatusCode::BAD_REQUEST, "{typed:?}: {b}");
		assert_eq!(b["error"], "Type bob to confirm.", "{typed:?}");
	}
	// No body, a body without the field, and a body that is not JSON are refused too.
	let (s, _) = call(&w.app, "DELETE", &team_path(w.team), Some(&w.bob), None).await;
	assert!(s.is_client_error(), "{s}");
	let (s, _) = call(
		&w.app,
		"DELETE",
		&team_path(w.team),
		Some(&w.bob),
		Some(json!({ "name": "bob" })),
	)
	.await;
	assert!(s.is_client_error(), "{s}");
	assert_eq!(rows(&w.db).await, before);
	assert_eq!(teams(&w.db, "bob").await, 1);

	// Surrounding blanks are not part of the name.
	let (s, b) = delete(&w.app, &w.bob, w.team, "  bob \n").await;
	assert_eq!(s, StatusCode::NO_CONTENT, "{b}");
	assert_eq!(teams(&w.db, "bob").await, 0);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_member_whose_role_lacks_delete_team_is_refused_and_a_stranger_gets_404(db: PgPool) {
	let w = World::new(db).await;
	let mut tokens = Vec::new();
	for (name, role) in [
		("adam", ADMIN),
		("dev", DEVELOPER),
		("mem", MEMBER),
		("view", VIEWER),
	] {
		tokens.push((name, joined(&w.app, &w.bob, w.team, name, role).await));
	}
	// A role of the team's own that holds everything but `delete team`.
	let (s, role) = call(
		&w.app,
		"POST",
		&format!("{}/roles", team_path(w.team)),
		Some(&w.bob),
		Some(json!({ "name": "Nearly", "permissions": [
			{ "action": "read", "resource": "team" },
			{ "action": "update", "resource": "team" },
			{ "action": "delete", "resource": "project" },
		] })),
	)
	.await;
	assert!(s.is_success(), "{role}");
	tokens.push((
		"near",
		joined(&w.app, &w.bob, w.team, "near", role["id"].as_i64().unwrap()).await,
	));
	let before = rows(&w.db).await;

	for (name, token) in &tokens {
		let (s, b) = delete(&w.app, token, w.team, "bob").await;
		assert_eq!(s, StatusCode::FORBIDDEN, "{name}: {b}");
	}
	let stranger = signup(&w.app, "eve").await;
	let (s, b) = delete(&w.app, &stranger, w.team, "bob").await;
	assert_eq!(s, StatusCode::NOT_FOUND, "{b}");
	// Not even the slug tells a stranger the team exists: a wrong one is the same 404.
	let (s, _) = delete(&w.app, &stranger, w.team, "nope").await;
	assert_eq!(s, StatusCode::NOT_FOUND);
	let (s, _) = delete(&w.app, &stranger, 424_242, "bob").await;
	assert_eq!(s, StatusCode::NOT_FOUND);
	let (s, _) = call(
		&w.app,
		"DELETE",
		&team_path(w.team),
		None,
		Some(json!({ "confirm": "bob" })),
	)
	.await;
	assert!(s.is_client_error(), "no credential: {s}");
	assert_eq!(rows(&w.db).await, (before.0, before.1, before.2, before.3));
	assert_eq!(teams(&w.db, "bob").await, 1);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn the_permission_decides_not_the_role_name(db: PgPool) {
	let w = World::new(db).await;
	let (s, role) = call(
		&w.app,
		"POST",
		&format!("{}/roles", team_path(w.team)),
		Some(&w.bob),
		Some(json!({ "name": "Closer", "permissions": [
			{ "action": "read", "resource": "team" },
			{ "action": "delete", "resource": "team" },
		] })),
	)
	.await;
	assert!(s.is_success(), "{role}");
	let closer = joined(
		&w.app,
		&w.bob,
		w.team,
		"closer",
		role["id"].as_i64().unwrap(),
	)
	.await;
	let (s, b) = delete(&w.app, &closer, w.team, "bob").await;
	assert_eq!(s, StatusCode::NO_CONTENT, "{b}");
	assert_eq!(teams(&w.db, "bob").await, 0);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_token_needs_the_root_scope_and_its_user_the_permission(db: PgPool) {
	let w = World::new(db).await;
	let make = |name: &'static str, bearer: String, team: i64, scopes: Value| {
		let app = w.app.clone();
		async move {
			let (s, b) = call(
				&app,
				"POST",
				&format!("{}/api-tokens", team_path(team)),
				Some(&bearer),
				Some(json!({ "name": name, "scopes": scopes })),
			)
			.await;
			assert!(s.is_success(), "{b}");
			b["secret"].as_str().unwrap().to_owned()
		}
	};
	let narrow = make(
		"narrow",
		w.bob.clone(),
		w.team,
		json!(["read", "write", "deploy", "delete"]),
	)
	.await;
	let (s, b) = delete(&w.app, &narrow, w.team, "bob").await;
	assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
	assert!(b["error"].as_str().unwrap().contains("root"), "{b}");
	assert_eq!(teams(&w.db, "bob").await, 1);

	// A root token of an Admin acts as the Admin, who may not end the team.
	let admin = joined(&w.app, &w.bob, w.team, "adam", ADMIN).await;
	let root_of_admin = make("admin", admin, w.team, json!(["root"])).await;
	let (s, b) = delete(&w.app, &root_of_admin, w.team, "bob").await;
	assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
	assert_eq!(teams(&w.db, "bob").await, 1);

	// A token never reaches another team.
	let root = make("root", w.bob.clone(), w.team, json!(["root"])).await;
	let (s, _) = delete(&w.app, &root, w.second, "bob-two").await;
	assert_eq!(s, StatusCode::NOT_FOUND);
	assert_eq!(teams(&w.db, "bob-two").await, 1);

	// The Owner's root token deletes its own team, and the event names the token.
	let (s, b) = delete(&w.app, &root, w.team, "bob").await;
	assert_eq!(s, StatusCode::NO_CONTENT, "{b}");
	assert_eq!(teams(&w.db, "bob").await, 0);
	let (kind, team): (String, i64) =
		sqlx::query_as("SELECT actor_kind, team_id FROM audit_events WHERE action = 'team.delete'")
			.fetch_one(&w.db)
			.await
			.unwrap();
	assert_eq!((kind.as_str(), team), ("token", w.second));
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_suspended_team_is_the_administrators_to_end(db: PgPool) {
	let st = state(db.clone());
	let app = crate::routes::routes(st.clone()).await.unwrap();
	user_with_team(&app, "alice").await;
	let (bob, team) = user_with_team(&app, "bob").await;
	let alice = UserId(user_id(&db, "alice").await);
	admin::suspend_team(&st, alice, TeamId(team), false)
		.await
		.unwrap();
	let before = rows(&db).await;

	let (s, b) = delete(&app, &bob, team, "bob").await;
	assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
	assert!(b["error"].as_str().unwrap().contains("suspended"), "{b}");
	assert_eq!(rows(&db).await, before);

	admin::unsuspend_team(&db, alice, TeamId(team))
		.await
		.unwrap();
	let (s, b) = delete(&app, &bob, team, "bob").await;
	assert_eq!(s, StatusCode::NO_CONTENT, "{b}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn what_the_administrator_refuses_the_owner_is_refused_too(db: PgPool) {
	let w = World::new(db).await;
	let (s, project) = call(
		&w.app,
		"POST",
		&format!("{}/projects", team_path(w.team)),
		Some(&w.bob),
		Some(json!({ "name": "Web", "slug": "web" })),
	)
	.await;
	assert!(s.is_success(), "{project}");
	crate::tests::server_id(&w.db, w.team).await;
	seed_app_and_database(&w.db, w.team, project["id"].as_i64().unwrap()).await;
	let before = rows(&w.db).await;

	let (s, b) = delete(&w.app, &w.bob, w.team, "bob").await;
	assert_eq!(s, StatusCode::CONFLICT, "{b}");
	assert_eq!(
		b["error"],
		"bob still has 1 application, 1 database. Delete them first, or suspend the team instead."
	);
	assert_eq!(rows(&w.db).await, before);

	// The administrator is told the same words.
	let alice = UserId(user_id(&w.db, "alice").await);
	let err = admin::delete_team(&w.state, alice, TeamId(w.team))
		.await
		.unwrap_err();
	assert_eq!(
		err.to_string(),
		"bob still has 1 application, 1 database. Delete them first, or suspend the team instead."
	);

	sqlx::query("DELETE FROM applications")
		.execute(&w.db)
		.await
		.unwrap();
	sqlx::query("DELETE FROM databases")
		.execute(&w.db)
		.await
		.unwrap();
	let (s, b) = delete(&w.app, &w.bob, w.team, "bob").await;
	assert_eq!(s, StatusCode::NO_CONTENT, "{b}");
	assert_eq!(
		rows_pointing_at(&w.db, "teams", w.team).await,
		Vec::<String>::new()
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn the_last_owner_trigger_does_not_stand_in_the_way_of_deleting_the_team(db: PgPool) {
	let w = World::new(db).await;
	let second_owner = joined(&w.app, &w.bob, w.team, "owen", OWNER).await;
	let owners: i64 =
		sqlx::query_scalar("SELECT COUNT(*) FROM team_members WHERE team_id = $1 AND role_id = $2")
			.bind(w.team)
			.bind(OWNER)
			.fetch_one(&w.db)
			.await
			.unwrap();
	assert_eq!(owners, 2);

	// Taking the Owners out of a team that stays is still refused...
	let all_owners = sqlx::query("DELETE FROM team_members WHERE team_id = $1")
		.bind(w.team)
		.execute(&w.db)
		.await;
	assert!(
		all_owners.is_err(),
		"the trigger still guards a living team"
	);
	assert_eq!(teams(&w.db, "bob").await, 1);

	// ...and deleting the team, which takes every Owner with it, is not.
	let (s, b) = delete(&w.app, &second_owner, w.team, "bob").await;
	assert_eq!(s, StatusCode::NO_CONTENT, "{b}");
	assert_eq!(
		rows_pointing_at(&w.db, "teams", w.team).await,
		Vec::<String>::new()
	);
}

/// Both at the same instant, as two requests would arrive.
pub(crate) async fn together<A, B>(
	a: impl Future<Output = A> + Send + 'static,
	b: impl Future<Output = B> + Send + 'static,
) -> (A, B)
where
	A: Send + 'static,
	B: Send + 'static,
{
	let barrier = Arc::new(Barrier::new(2));
	let (b1, b2) = (barrier.clone(), barrier);
	let x = tokio::spawn(async move {
		b1.wait().await;
		a.await
	});
	let y = tokio::spawn(async move {
		b2.wait().await;
		b.await
	});
	let both = async { (x.await.unwrap(), y.await.unwrap()) };
	tokio::time::timeout(Duration::from_secs(30), both)
		.await
		.expect("a deadlock: neither finished in 30 seconds")
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn two_deletes_of_the_same_team_give_one_204_and_one_404(db: PgPool) {
	let app = app_of(db.clone()).await;
	user_with_team(&app, "alice").await;
	let (bob, _) = user_with_team(&app, "bob").await;
	for round in 0..12 {
		let slug = format!("race-{round}");
		let (s, team) = call(
			&app,
			"POST",
			"/api/v1/teams",
			Some(&bob),
			Some(json!({ "name": slug, "slug": slug })),
		)
		.await;
		assert!(s.is_success(), "{team}");
		let team = team["id"].as_i64().unwrap();
		// A second Owner whose request races the first one's.
		let owen = joined(&app, &bob, team, &format!("owen{round}"), OWNER).await;
		let (one, two) = together(
			{
				let (app, bob, slug) = (app.clone(), bob.clone(), slug.clone());
				async move { delete(&app, &bob, team, &slug).await }
			},
			{
				let (app, slug) = (app.clone(), slug.clone());
				async move { delete(&app, &owen, team, &slug).await }
			},
		)
		.await;
		let mut statuses = [one.0.as_u16(), two.0.as_u16()];
		statuses.sort_unstable();
		assert_eq!(statuses, [204, 404], "round {round}: {one:?} {two:?}");
		assert_eq!(teams(&db, &slug).await, 0);
		assert_eq!(
			rows_pointing_at(&db, "teams", team).await,
			Vec::<String>::new()
		);
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_delete_racing_a_role_change_neither_deadlocks_nor_fails(db: PgPool) {
	let app = app_of(db.clone()).await;
	user_with_team(&app, "alice").await;
	let (bob, _) = user_with_team(&app, "bob").await;
	let bob_id = UserId(user_id(&db, "bob").await);
	for round in 0..12 {
		let slug = format!("role-{round}");
		let (s, team) = call(
			&app,
			"POST",
			"/api/v1/teams",
			Some(&bob),
			Some(json!({ "name": slug, "slug": slug })),
		)
		.await;
		assert!(s.is_success(), "{team}");
		let team = team["id"].as_i64().unwrap();
		let name = format!("owen{round}");
		joined(&app, &bob, team, &name, OWNER).await;
		let owen = UserId(user_id(&db, &name).await);
		// Round after round, the change runs on one side of the delete or the other.
		let (deleted, changed) = together(
			{
				let (app, bob, slug) = (app.clone(), bob.clone(), slug.clone());
				async move { delete(&app, &bob, team, &slug).await }
			},
			{
				let db = db.clone();
				async move {
					members::update_role(&db, bob_id, TeamId(team), owen, RoleId(MEMBER)).await
				}
			},
		)
		.await;
		assert_eq!(
			deleted.0,
			StatusCode::NO_CONTENT,
			"round {round}: {deleted:?}"
		);
		match changed {
			Ok(()) | Err(ServerError::NotFound | ServerError::Validation(_)) => {}
			Err(e) => panic!("round {round}: the role change failed with {e:?}"),
		}
		assert_eq!(teams(&db, &slug).await, 0);
		assert_eq!(
			rows_pointing_at(&db, "teams", team).await,
			Vec::<String>::new()
		);
	}
}

/// A project of `team`, made through the API.
async fn project_of(app: &Router, token: &str, team: i64, slug: &str) -> i64 {
	let (s, project) = call(
		app,
		"POST",
		&format!("{}/projects", team_path(team)),
		Some(token),
		Some(json!({ "name": slug, "slug": slug })),
	)
	.await;
	assert!(s.is_success(), "{project}");
	project["id"].as_i64().unwrap()
}

/// Waits until some statement of this database waits for a lock.
async fn until_something_waits(db: &PgPool) {
	for _ in 0..500 {
		let waiting: i64 = sqlx::query_scalar(
			"SELECT COUNT(*) FROM pg_stat_activity
			WHERE datname = current_database() AND wait_event_type = 'Lock'",
		)
		.fetch_one(db)
		.await
		.unwrap();
		if waiting > 0 {
			return;
		}
		tokio::time::sleep(Duration::from_millis(20)).await;
	}
	panic!("nothing waits for a lock: the delete did not wait for the create");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_create_racing_the_delete_is_not_destroyed(db: PgPool) {
	let w = World::new(db).await;
	let project = project_of(&w.app, &w.bob, w.team, "web").await;
	let server = crate::tests::server_id(&w.db, w.team).await;
	let cases = [
		(
			"1 application",
			"applications",
			"INSERT INTO applications (id, project_id, server_id, name, slug, repo_url, container_port)
			VALUES (7001, $1, $2, 'Racer', 'racer', 'https://example.com/r.git', 3000)",
		),
		(
			"1 database",
			"databases",
			"INSERT INTO databases (id, project_id, server_id, name, engine, version, credentials)
			VALUES (7002, $1, $2, 'racer', 'postgres', '17', 'x')",
		),
	];

	for (noun, table, insert) in cases {
		// The create is under way: its row is in, uncommitted, holding the project.
		let mut create = w.db.begin().await.unwrap();
		sqlx::query(insert)
			.bind(project)
			.bind(server)
			.execute(&mut *create)
			.await
			.unwrap();
		let delete = tokio::spawn({
			let db = w.db.clone();
			async move { admin::remove_team(&db, TeamId(w.team)).await }
		});
		until_something_waits(&w.db).await;
		assert!(
			!delete.is_finished(),
			"{table}: the delete went past the create"
		);
		create.commit().await.unwrap();

		let err = delete.await.unwrap().unwrap_err();
		assert!(
			matches!(&err, ServerError::Conflict(m) if m.contains(noun)),
			"{table}: {err:?}"
		);
		assert_eq!(teams(&w.db, "bob").await, 1, "{table}");
		assert_eq!(count(&w.db, table).await, 1, "{table}");
		sqlx::query(sqlx::AssertSqlSafe(format!("DELETE FROM {table}")))
			.execute(&w.db)
			.await
			.unwrap();
	}
}

/// What the lender is told while carol still has one thing on its server.
const LENT_AND_USED: &str = "alice lends a server that other teams still use: carol (1 thing). They must move or delete them first.";

/// The administrator `alice` (whose team holds the host's `local` server) and `carol`, who
/// borrows it and has a server of her own.
struct Lending {
	st: crate::state::AppState,
	app: Router,
	alice: String,
	alice_team: i64,
	carol_team: i64,
	server: i64,
	carol_server: i64,
	carol_project: i64,
}

impl Lending {
	async fn new(db: PgPool) -> Self {
		let st = state(db.clone());
		let app = crate::routes::routes(st.clone()).await.unwrap();
		let (alice, alice_team) = user_with_team(&app, "alice").await;
		let (carol, carol_team) = user_with_team(&app, "carol").await;
		let server = crate::tests::server_id(&db, alice_team).await;
		crate::placement::grants::grant(
			&st,
			UserId(user_id(&db, "alice").await),
			TeamId(alice_team),
			crate::ids::ServerId(server),
			"carol",
		)
		.await
		.unwrap();
		let carol_server = crate::tests::server_id(&db, carol_team).await;
		let carol_project = project_of(&app, &carol, carol_team, "shop").await;
		Self {
			st,
			app,
			alice,
			alice_team,
			carol_team,
			server,
			carol_server,
			carol_project,
		}
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_lent_server_in_use_answers_409_naming_the_borrower(db: PgPool) {
	let l = Lending::new(db.clone()).await;
	crate::tests::seed_application_on(&db, l.carol_project, l.server).await;
	let before = rows(&db).await;
	let words = LENT_AND_USED;

	let (s, b) = delete(&l.app, &l.alice, l.alice_team, "alice").await;
	assert_eq!(s, StatusCode::CONFLICT, "{b}");
	assert_eq!(b["error"], words);
	let err = admin::delete_team(
		&l.st,
		UserId(user_id(&db, "alice").await),
		TeamId(l.alice_team),
	)
	.await
	.unwrap_err();
	assert_eq!(err.to_string(), words);
	assert_eq!(rows(&db).await, before);

	// A cron task of the borrower is cascaded away silently, so it blocks as well.
	sqlx::query("DELETE FROM applications")
		.execute(&db)
		.await
		.unwrap();
	let made = sqlx::query(
		"INSERT INTO cron_tasks (id, project_id, environment_id, server_id, name, kind, image, command, schedule)
		SELECT 9001, p.id, e.id, $2, 'nightly', 'container', 'alpine', 'true', '0 3 * * *'
		FROM projects p JOIN environments e ON e.project_id = p.id WHERE p.id = $1 LIMIT 1",
	)
	.bind(l.carol_project)
	.bind(l.server)
	.execute(&db)
	.await
	.unwrap();
	assert_eq!(made.rows_affected(), 1);
	let (s, b) = delete(&l.app, &l.alice, l.alice_team, "alice").await;
	assert_eq!(s, StatusCode::CONFLICT, "{b}");
	assert_eq!(b["error"], words);
	assert_eq!(rows(&db).await, before);

	sqlx::query("DELETE FROM cron_tasks")
		.execute(&db)
		.await
		.unwrap();
	let (s, b) = delete(&l.app, &l.alice, l.alice_team, "alice").await;
	assert_eq!(s, StatusCode::NO_CONTENT, "{b}");
	assert_eq!(teams(&db, "alice").await, 0);
	assert_eq!(teams(&db, "carol").await, 1);
	let _ = (&l.st, l.carol_team);
}

/// Ids of the rows these tests make by hand, clear of the generated ones.
const ROW: i64 = 7001;
const FILE: i64 = 7100;

/// Where a row goes: the `project` and `server` it holds, and the `team` that owns a model file.
struct Made {
	project: i64,
	server: i64,
	team: i64,
}

/// Everything that holds a server or a project of a team the moment it is deleted.
#[derive(Clone, Copy, Debug)]
enum Kind {
	Application,
	Database,
	Model,
	Stack,
	CronTask,
	ModelFile,
}

impl Kind {
	const ALL: [Self; 6] = [
		Self::Application,
		Self::Database,
		Self::Model,
		Self::Stack,
		Self::CronTask,
		Self::ModelFile,
	];

	const fn table(self) -> &'static str {
		match self {
			Self::Application => "applications",
			Self::Database => "databases",
			Self::Model => "models",
			Self::Stack => "stacks",
			Self::CronTask => "cron_tasks",
			Self::ModelFile => "model_files",
		}
	}

	/// The insert of one row `id`. A model serves the model file `FILE`.
	fn insert(self, id: i64, at: &Made) -> String {
		let Made {
			project,
			server,
			team,
		} = at;
		match self {
			Self::Application => format!(
				"INSERT INTO applications (id, project_id, server_id, name, slug, repo_url, container_port)
				VALUES ({id}, {project}, {server}, 'racer', 'racer', 'https://example.com/r.git', 3000)"
			),
			Self::Database => format!(
				"INSERT INTO databases (id, project_id, server_id, name, engine, version, credentials)
				VALUES ({id}, {project}, {server}, 'racer', 'postgres', '17', 'x')"
			),
			Self::Model => format!(
				"INSERT INTO models (id, project_id, server_id, model_files_id, name, slug, engine, image, port, model_path, served_name, context_size)
				VALUES ({id}, {project}, {server}, {FILE}, 'racer', 'racer', 'llama_cpu', 'img', 8080, 'q.gguf', 'racer', 4096)"
			),
			Self::Stack => format!(
				"INSERT INTO stacks (id, project_id, server_id, name, slug, compose_yaml, env)
				VALUES ({id}, {project}, {server}, 'racer', 'racer', 'services: {{}}', ''::bytea)"
			),
			Self::CronTask => format!(
				"INSERT INTO cron_tasks (id, project_id, environment_id, server_id, name, kind, image, command, schedule)
				SELECT {id}, p.id, e.id, {server}, 'racer', 'container', 'alpine', 'true', '0 3 * * *'
				FROM projects p JOIN environments e ON e.project_id = p.id WHERE p.id = {project} LIMIT 1"
			),
			Self::ModelFile => format!(
				"INSERT INTO model_files (id, team_id, server_id, repo, revision, selection, total_bytes, status, volume_name)
				VALUES ({id}, {team}, {server}, 'org/model', 'main', '[]', 10, 'ready', 'weights-{id}')"
			),
		}
	}

	async fn put(self, db: impl sqlx::PgExecutor<'_>, id: i64, at: &Made) {
		let made = sqlx::query(sqlx::AssertSqlSafe(self.insert(id, at)))
			.execute(db)
			.await
			.unwrap();
		assert_eq!(made.rows_affected(), 1, "{self:?}");
	}

	async fn remove(self, db: &PgPool, id: i64) {
		sqlx::query(sqlx::AssertSqlSafe(format!(
			"DELETE FROM {} WHERE id = {id}",
			self.table()
		)))
		.execute(db)
		.await
		.unwrap();
	}
}

/// The model file that a model made by `Kind::Model` serves, owned by `team` on its `server`.
async fn model_file_of(db: &PgPool, team: i64, server: i64) {
	let at = Made {
		project: 0,
		server,
		team,
	};
	Kind::ModelFile.put(db, FILE, &at).await;
}

/// `kind` is being created at `at`: its row is in, uncommitted, holding what it points at. The
/// delete of `victim` starts then, must wait for the create, and once the create has committed
/// counts it and refuses. Returns the refusal; the row is removed again.
async fn delete_while_creating(db: &PgPool, kind: Kind, at: &Made, victim: i64) -> String {
	let mut create = db.begin().await.unwrap();
	kind.put(&mut *create, ROW, at).await;
	let delete = tokio::spawn({
		let db = db.clone();
		async move { admin::remove_team(&db, TeamId(victim)).await }
	});
	until_something_waits(db).await;
	assert!(
		!delete.is_finished(),
		"{kind:?}: the delete went past the create"
	);
	create.commit().await.unwrap();

	let refused = match delete.await.unwrap() {
		Err(ServerError::Conflict(m)) => m,
		other => panic!("{kind:?}: the delete did not answer 409: {other:?}"),
	};
	let team: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM teams WHERE id = $1")
		.bind(victim)
		.fetch_one(db)
		.await
		.unwrap();
	assert_eq!(team, 1, "{kind:?}: the team is gone");
	kind.remove(db, ROW).await;
	refused
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_create_in_the_teams_project_on_a_foreign_server_is_counted(db: PgPool) {
	let l = Lending::new(db.clone()).await;
	model_file_of(&db, l.alice_team, l.server).await;
	let at = Made {
		project: l.carol_project,
		server: l.server,
		team: l.carol_team,
	};
	for (kind, noun) in [
		(Kind::Application, "application"),
		(Kind::Database, "database"),
		(Kind::Model, "model"),
		(Kind::Stack, "stack"),
	] {
		let refused = delete_while_creating(&db, kind, &at, l.carol_team).await;
		assert_eq!(
			refused,
			format!("carol still has 1 {noun}. Delete them first, or suspend the team instead."),
		);
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_borrowers_create_on_the_teams_server_is_counted_or_the_delete_refused(db: PgPool) {
	let l = Lending::new(db.clone()).await;
	model_file_of(&db, l.carol_team, l.carol_server).await;
	let at = Made {
		project: l.carol_project,
		server: l.server,
		team: l.carol_team,
	};
	for kind in Kind::ALL {
		let refused = delete_while_creating(&db, kind, &at, l.alice_team).await;
		assert_eq!(refused, LENT_AND_USED, "{kind:?}");
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_model_file_of_the_team_on_a_foreign_server_blocks_the_delete(db: PgPool) {
	let l = Lending::new(db.clone()).await;
	let at = Made {
		project: l.carol_project,
		server: l.server,
		team: l.carol_team,
	};
	let refused = delete_while_creating(&db, Kind::ModelFile, &at, l.carol_team).await;
	assert_eq!(
		refused,
		"carol still has 1 model file. Delete them first, or suspend the team instead."
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn every_kind_of_borrower_on_a_lent_server_is_named_and_removing_it_unblocks(db: PgPool) {
	let l = Lending::new(db.clone()).await;
	model_file_of(&db, l.carol_team, l.carol_server).await;
	let at = Made {
		project: l.carol_project,
		server: l.server,
		team: l.carol_team,
	};
	let before = rows(&db).await;

	// One borrower at a time: a row left counted by an earlier round would say "2 things".
	for kind in Kind::ALL {
		kind.put(&db, ROW, &at).await;
		let (s, b) = delete(&l.app, &l.alice, l.alice_team, "alice").await;
		assert_eq!(s, StatusCode::CONFLICT, "{kind:?}: {b}");
		assert_eq!(b["error"], LENT_AND_USED, "{kind:?}");
		assert_eq!(rows(&db).await, before, "{kind:?}");
		kind.remove(&db, ROW).await;
	}

	let (s, b) = delete(&l.app, &l.alice, l.alice_team, "alice").await;
	assert_eq!(s, StatusCode::NO_CONTENT, "{b}");
	assert_eq!(teams(&db, "carol").await, 1);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_team_that_leaves_host_state_behind_is_refused(db: PgPool) {
	let w = World::new(db.clone()).await;
	let alice_team: i64 = sqlx::query_scalar("SELECT id FROM teams WHERE slug = 'alice'")
		.fetch_one(&db)
		.await
		.unwrap();
	let server = crate::tests::server_id(&db, w.team).await;
	let before = rows(&db).await;

	let account = 8001_i64;
	sqlx::query(
		"INSERT INTO cloudflare_accounts (id, team_id, name, account_id, api_token)
		VALUES ($1, $2, 'cf', 'acct', '\\x00')",
	)
	.bind(account)
	.bind(w.team)
	.execute(&db)
	.await
	.unwrap();
	sqlx::query("INSERT INTO backup_targets (id, team_id, name, endpoint, region, bucket, access_key_id, secret_access_key)
		VALUES (8002, $1, 's3', 'https://s3.example.com', 'eu', 'b', 'k', '\\x00')")
		.bind(w.team)
		.execute(&db)
		.await
		.unwrap();

	let (team, server) = (w.team, server);
	let cases: [(&str, String, &str, &str); 5] = [
		(
			"1 model file",
			format!("INSERT INTO model_files (id, team_id, server_id, repo, revision, selection, total_bytes, status, volume_name)
			VALUES (8003, {team}, {server}, 'org/model', 'main', '[]', 10, 'ready', 'weights-8003')"),
			"DELETE FROM model_files",
			"model files",
		),
		(
			"1 tunnel",
			format!("INSERT INTO server_tunnels (server_id, cloudflare_account_id, tunnel_id, tunnel_token)
			VALUES ({server}, 8001, 'tunnel', '\\x00')"),
			"DELETE FROM server_tunnels",
			"tunnels",
		),
		(
			"podkit's own backups use a server or backup target of bob: choose others under Settings → Registration → Backup of podkit itself first.",
			format!("INSERT INTO control_plane_backup_settings (server_id, container, pg_user, pg_database, schedule)
			VALUES ({server}, 'pg', 'podkit', 'podkit', '0 3 * * *')"),
			"DELETE FROM control_plane_backup_settings",
			"backup server",
		),
		(
			"podkit's own backups use a server or backup target of bob: choose others under Settings → Registration → Backup of podkit itself first.",
			"INSERT INTO control_plane_backup_settings (target_id, container, pg_user, pg_database, schedule)
			VALUES (8002, 'pg', 'podkit', 'podkit', '0 3 * * *')"
				.to_owned(),
			"DELETE FROM control_plane_backup_settings",
			"backup target",
		),
		(
			"1 DNS provider",
			format!("INSERT INTO dns_providers (id, team_id, name, config, zones)
			VALUES (8004, {team}, 'dns', '{{}}', ARRAY['example.com'])"),
			"DELETE FROM dns_providers",
			"DNS provider",
		),
	];
	for (said, insert, undo, label) in cases {
		if label == "DNS provider" {
			// Another team's `local` row still cleans the host up, so the providers are free to
			// go with the team: only the host's last `local` server makes them block.
			sqlx::query("DELETE FROM servers WHERE team_id = $1")
				.bind(alice_team)
				.execute(&db)
				.await
				.unwrap();
		}
		sqlx::query(sqlx::AssertSqlSafe(insert))
			.execute(&db)
			.await
			.unwrap();
		let (s, b) = delete(&w.app, &w.bob, w.team, "bob").await;
		assert_eq!(s, StatusCode::CONFLICT, "{label}: {b}");
		assert!(b["error"].as_str().unwrap().contains(said), "{label}: {b}");
		assert_eq!(rows(&db).await, before, "{label}");
		sqlx::query(undo).execute(&db).await.unwrap();
	}

	// With a second `local` row and providers, the team goes.
	sqlx::query(
		"INSERT INTO dns_providers (id, team_id, name, config, zones)
		VALUES (8004, $1, 'dns', '{}', ARRAY['example.com'])",
	)
	.bind(w.team)
	.execute(&db)
	.await
	.unwrap();
	crate::tests::server_id(&db, alice_team).await;
	let (s, b) = delete(&w.app, &w.bob, w.team, "bob").await;
	assert_eq!(s, StatusCode::NO_CONTENT, "{b}");
}

/// Tables with a foreign key to `parent` whose `ON DELETE` is one of `actions` (`confdeltype`).
async fn foreign_keys_to(db: &PgPool, parent: &str, actions: &[&str]) -> Vec<String> {
	sqlx::query_scalar(
		"SELECT DISTINCT c.conrelid::regclass::text FROM pg_constraint c
		WHERE c.contype = 'f' AND c.confrelid = ($1::text)::regclass
			AND c.confdeltype::text = ANY ($2) ORDER BY 1",
	)
	.bind(parent)
	.bind(actions)
	.fetch_all(db)
	.await
	.unwrap()
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn every_foreign_key_to_teams_cascades(db: PgPool) {
	// A table that must outlive its team goes here, with the reason.
	let allowed: [&str; 0] = [];
	let loose: Vec<String> = foreign_keys_to(&db, "teams", &["r", "a", "n", "d"])
		.await
		.into_iter()
		.filter(|t| !allowed.contains(&t.as_str()))
		.collect();
	assert!(
		loose.is_empty(),
		"{loose:?} point at teams without ON DELETE CASCADE, so deleting a team would fail or leave rows behind: cascade them, or handle them in admin::service::remove_team"
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn only_the_borrower_tables_restrict_a_server(db: PgPool) {
	let restricting = foreign_keys_to(&db, "servers", &["r", "a"]).await;
	assert_eq!(
		restricting,
		[
			"applications",
			"databases",
			"model_files",
			"models",
			"stacks"
		],
		"a table with a RESTRICT key to servers makes the delete of a lender answer 500 unless admin::service::borrowers counts it: add it there and here, or make the key CASCADE"
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn the_event_goes_to_a_team_where_the_caller_can_read_it(db: PgPool) {
	let app = app_of(db.clone()).await;
	user_with_team(&app, "alice").await;
	let (bob, team) = user_with_team(&app, "bob").await;
	let (dana, dana_team) = user_with_team(&app, "dana").await;
	// Bob is a Developer in dana's team, which has a lower id than his second team.
	let (s, b) = call(
		&app,
		"POST",
		&format!("{}/members", team_path(dana_team)),
		Some(&dana),
		Some(json!({ "email": "bob@example.com", "role_id": DEVELOPER })),
	)
	.await;
	assert!(s.is_success(), "{b}");
	let (s, second) = call(
		&app,
		"POST",
		"/api/v1/teams",
		Some(&bob),
		Some(json!({ "name": "bob-two", "slug": "bob-two" })),
	)
	.await;
	assert!(s.is_success(), "{second}");
	let second = second["id"].as_i64().unwrap();
	assert!(dana_team < second);

	let (s, b) = delete(&app, &bob, team, "bob").await;
	assert_eq!(s, StatusCode::NO_CONTENT, "{b}");
	let logged: Vec<i64> =
		sqlx::query_scalar("SELECT team_id FROM audit_events WHERE action = 'team.delete'")
			.fetch_all(&db)
			.await
			.unwrap();
	assert_eq!(
		logged,
		[second],
		"not dana's team, where bob cannot read it"
	);

	// Bob's last team: nobody can read the event, and the delete still happens.
	let (s, b) = delete(&app, &bob, second, "bob-two").await;
	assert_eq!(s, StatusCode::NO_CONTENT, "{b}");
	assert_eq!(teams(&db, "bob-two").await, 0);
	let logged: i64 = sqlx::query_scalar(
		"SELECT COUNT(*) FROM audit_events WHERE action = 'team.delete' AND summary = 'Deleted team bob-two'",
	)
	.fetch_one(&db)
	.await
	.unwrap();
	assert_eq!(logged, 0);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn the_slug_can_be_sent_in_the_query_string(db: PgPool) {
	let w = World::new(db).await;
	let path = |query: &str| format!("{}{query}", team_path(w.team));

	let (s, b) = call(&w.app, "DELETE", &path("?confirm=nope"), Some(&w.bob), None).await;
	assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
	assert_eq!(b["error"], "Type bob to confirm.");
	let (s, b) = call(&w.app, "DELETE", &path(""), Some(&w.bob), None).await;
	assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
	assert_eq!(
		b["error"],
		"Send the team's slug as confirm, in the query string or the JSON body."
	);
	assert_eq!(teams(&w.db, "bob").await, 1);

	let (s, b) = call(&w.app, "DELETE", &path("?confirm=bob"), Some(&w.bob), None).await;
	assert_eq!(s, StatusCode::NO_CONTENT, "{b}");
	assert_eq!(teams(&w.db, "bob").await, 0);
}

/// A `DELETE` with the given `Content-Type` and raw body, as a stray client sends it.
async fn delete_raw(
	app: &Router,
	token: &str,
	uri: &str,
	content_type: Option<&str>,
	body: &'static str,
) -> (StatusCode, Value) {
	use axum::body::Body;
	use axum::http::{Request, header};
	use tower::ServiceExt;
	let mut req = Request::builder()
		.method("DELETE")
		.uri(uri)
		.header(header::AUTHORIZATION, format!("Bearer {token}"));
	if let Some(ct) = content_type {
		req = req.header(header::CONTENT_TYPE, ct);
	}
	let resp = app
		.clone()
		.oneshot(req.body(Body::from(body)).unwrap())
		.await
		.unwrap();
	let status = resp.status();
	let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
		.await
		.unwrap();
	(
		status,
		serde_json::from_slice(&bytes).unwrap_or(Value::Null),
	)
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn the_query_form_survives_a_json_content_type_with_an_empty_body(db: PgPool) {
	let w = World::new(db).await;
	let path = |query: &str| format!("{}{query}", team_path(w.team));
	let json_type = Some("application/json");
	let sentence = "Send the team's slug as confirm, in the query string or the JSON body.";

	// No slug anywhere: the same sentence as with no header at all.
	let (s, b) = delete_raw(&w.app, &w.bob, &path(""), json_type, "").await;
	assert_eq!(
		(s, b["error"].as_str()),
		(StatusCode::BAD_REQUEST, Some(sentence))
	);
	// A body that is not JSON is refused, and so is JSON that is not a delete request.
	for bad in ["{", "nope", "{}"] {
		let (s, b) = delete_raw(&w.app, &w.bob, &path(""), json_type, bad).await;
		assert!(
			s == StatusCode::BAD_REQUEST || s == StatusCode::UNPROCESSABLE_ENTITY,
			"{bad:?}: {s} {b}"
		);
	}
	// A body with another content type is not read as JSON.
	let (s, b) = delete_raw(
		&w.app,
		&w.bob,
		&path(""),
		Some("text/plain"),
		r#"{"confirm":"bob"}"#,
	)
	.await;
	assert_eq!(s, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{b}");
	// The query wins over a body, and a wrong slug in the query is refused though the body is right.
	let (s, b) = delete_raw(
		&w.app,
		&w.bob,
		&path("?confirm=nope"),
		json_type,
		r#"{"confirm":"bob"}"#,
	)
	.await;
	assert_eq!(
		(s, b["error"].as_str()),
		(StatusCode::BAD_REQUEST, Some("Type bob to confirm."))
	);
	assert_eq!(teams(&w.db, "bob").await, 1);

	let (s, b) = delete_raw(&w.app, &w.bob, &path("?confirm=bob"), json_type, "").await;
	assert_eq!(s, StatusCode::NO_CONTENT, "{b}");
	assert_eq!(teams(&w.db, "bob").await, 0);
}

/// Waits until `n` statements of this database wait for a lock.
pub(crate) async fn until_waiting(db: &PgPool, n: i64) {
	for _ in 0..500 {
		let waiting: i64 = sqlx::query_scalar(
			"SELECT COUNT(*) FROM pg_stat_activity
			WHERE datname = current_database() AND wait_event_type = 'Lock'",
		)
		.fetch_one(db)
		.await
		.unwrap();
		if waiting >= n {
			return;
		}
		tokio::time::sleep(Duration::from_millis(20)).await;
	}
	panic!("fewer than {n} statements wait for a lock");
}

const INVITE_GONE: &str = "this invite is not valid any more; ask for a new one";

/// `bob`'s team `slug` with a pending invite for `dana`, who has an account. Returns the team
/// and the invite's token.
async fn invited(w: &World, slug: &str, dana: &str) -> (i64, String) {
	let team = {
		let (s, team) = call(
			&w.app,
			"POST",
			"/api/v1/teams",
			Some(&w.bob),
			Some(json!({ "name": slug, "slug": slug })),
		)
		.await;
		assert!(s.is_success(), "{team}");
		team["id"].as_i64().unwrap()
	};
	let (s, body) = call(
		&w.app,
		"POST",
		&format!("{}/invites", team_path(team)),
		Some(&w.bob),
		Some(json!({ "email": format!("{dana}@example.com"), "role_id": MEMBER })),
	)
	.await;
	assert!(s.is_success(), "{body}");
	let token = body["link"]
		.as_str()
		.unwrap()
		.rsplit('/')
		.next()
		.unwrap()
		.to_owned();
	(team, token)
}

async fn accept(app: &Router, who: &str, token: &str) -> (StatusCode, Value) {
	call(
		app,
		"POST",
		"/api/v1/auth/invites/accept",
		Some(who),
		Some(json!({ "token": token })),
	)
	.await
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn an_accept_holding_the_invite_makes_the_delete_wait_instead_of_deadlocking(db: PgPool) {
	let w = World::new(db.clone()).await;
	let dana = signup(&w.app, "dana").await;
	let dana_id = user_id(&db, "dana").await;
	for round in 0..12 {
		let slug = format!("hold-{round}");
		let (team, token) = invited(&w, &slug, "dana").await;

		// A row that blocks the accept's membership insert (the same user and team, uncommitted),
		// so the accept stands still holding its locks at the point where it wants the team.
		let mut blocker = db.begin().await.unwrap();
		sqlx::query(
			"INSERT INTO team_members (id, team_id, user_id, role_id) VALUES ($4, $1, $2, $3)",
		)
		.bind(team)
		.bind(dana_id)
		.bind(MEMBER)
		.bind(9100 + round)
		.execute(&mut *blocker)
		.await
		.unwrap();
		let accepted = tokio::spawn({
			let (app, token, dana) = (w.app.clone(), token.clone(), dana.clone());
			async move { accept(&app, &dana, &token).await }
		});
		until_waiting(&db, 1).await;
		let deleted = tokio::spawn({
			let db = db.clone();
			async move { admin::remove_team(&db, TeamId(team)).await }
		});
		until_waiting(&db, 2).await;
		blocker.rollback().await.unwrap();

		let both = async { (accepted.await.unwrap(), deleted.await.unwrap()) };
		let ((s, b), removed) = tokio::time::timeout(Duration::from_secs(30), both)
			.await
			.unwrap_or_else(|_| {
				panic!("round {round}: a deadlock: neither finished in 30 seconds")
			});
		assert_eq!(s, StatusCode::OK, "round {round}: {b}");
		assert_eq!(b["team_id"], team);
		removed.unwrap();
		assert_eq!(teams(&db, &slug).await, 0);
		assert_eq!(
			rows_pointing_at(&db, "teams", team).await,
			Vec::<String>::new()
		);
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn an_accept_after_the_delete_took_the_team_is_a_clean_not_found(db: PgPool) {
	let w = World::new(db.clone()).await;
	let dana = signup(&w.app, "dana").await;
	for round in 0..12 {
		let slug = format!("after-{round}");
		let (team, token) = invited(&w, &slug, "dana").await;

		// The delete holds the team row, as `remove_team` does, and has not deleted it yet.
		let mut delete = db.begin().await.unwrap();
		sqlx::query("SELECT id FROM teams WHERE id = $1 FOR UPDATE")
			.bind(team)
			.execute(&mut *delete)
			.await
			.unwrap();
		let accepted = tokio::spawn({
			let (app, token, dana) = (w.app.clone(), token.clone(), dana.clone());
			async move { accept(&app, &dana, &token).await }
		});
		until_waiting(&db, 1).await;
		let go = async {
			sqlx::query("DELETE FROM teams WHERE id = $1")
				.bind(team)
				.execute(&mut *delete)
				.await
				.unwrap();
			delete.commit().await.unwrap();
		};
		tokio::time::timeout(Duration::from_secs(30), go)
			.await
			.unwrap_or_else(|_| panic!("round {round}: a deadlock: the delete never finished"));
		let (s, b) = tokio::time::timeout(Duration::from_secs(30), accepted)
			.await
			.unwrap_or_else(|_| panic!("round {round}: a deadlock: the accept never finished"))
			.unwrap();
		assert_eq!(
			(s, b["error"].as_str()),
			(StatusCode::NOT_FOUND, Some(INVITE_GONE)),
			"round {round}"
		);
		assert_eq!(teams(&db, &slug).await, 0);
	}
	assert_eq!(count(&db, "team_invites").await, 0);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn an_accept_racing_a_delete_never_answers_500(db: PgPool) {
	let w = World::new(db.clone()).await;
	let dana = signup(&w.app, "dana").await;
	for round in 0..12 {
		let slug = format!("inv-{round}");
		let (team, token) = invited(&w, &slug, "dana").await;
		let (accepted, deleted) = together(
			{
				let (app, dana) = (w.app.clone(), dana.clone());
				async move { accept(&app, &dana, &token).await }
			},
			{
				let (app, bob, slug) = (w.app.clone(), w.bob.clone(), slug.clone());
				async move { delete(&app, &bob, team, &slug).await }
			},
		)
		.await;
		assert_eq!(
			deleted.0,
			StatusCode::NO_CONTENT,
			"round {round}: {deleted:?}"
		);
		match accepted.0 {
			StatusCode::OK => {}
			StatusCode::NOT_FOUND => assert_eq!(accepted.1["error"], INVITE_GONE, "round {round}"),
			other => panic!("round {round}: the accept answered {other}: {}", accepted.1),
		}
		assert_eq!(teams(&w.db, &slug).await, 0);
		assert_eq!(
			rows_pointing_at(&w.db, "teams", team).await,
			Vec::<String>::new()
		);
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_token_created_while_the_team_is_deleted_is_made_or_not_found(db: PgPool) {
	let w = World::new(db.clone()).await;
	let mut created = 0;
	for round in 0..20 {
		let slug = format!("tok-{round}");
		let (s, team) = call(
			&w.app,
			"POST",
			"/api/v1/teams",
			Some(&w.bob),
			Some(json!({ "name": slug, "slug": slug })),
		)
		.await;
		assert!(s.is_success(), "{team}");
		let team = team["id"].as_i64().unwrap();
		let (made, deleted) = together(
			{
				let (app, bob) = (w.app.clone(), w.bob.clone());
				async move {
					call(
						&app,
						"POST",
						&format!("{}/api-tokens", team_path(team)),
						Some(&bob),
						Some(json!({ "name": "ci", "scopes": ["read"] })),
					)
					.await
				}
			},
			{
				let (app, bob, slug) = (w.app.clone(), w.bob.clone(), slug.clone());
				async move { delete(&app, &bob, team, &slug).await }
			},
		)
		.await;
		assert_eq!(
			deleted.0,
			StatusCode::NO_CONTENT,
			"round {round}: {deleted:?}"
		);
		match made.0 {
			StatusCode::CREATED | StatusCode::OK => created += 1,
			StatusCode::NOT_FOUND => {}
			other => panic!(
				"round {round}: the token create answered {other}: {}",
				made.1
			),
		}
		assert_eq!(
			rows_pointing_at(&w.db, "teams", team).await,
			Vec::<String>::new()
		);
	}
	eprintln!("{created} of 20 token creates won the race");
}

/// Every create that adds a row pointing at the team, caught between its checks and its insert
/// by a delete that holds the team: each waits for the delete, then answers 404.
#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_create_that_lost_the_team_to_a_delete_is_a_404_whatever_it_makes(db: PgPool) {
	let w = World::new(db.clone()).await;
	signup(&w.app, "dana").await;
	let creates = [
		("projects", json!({ "name": "Web", "slug": "web" })),
		(
			"roles",
			json!({ "name": "QA", "permissions": [{ "action": "read", "resource": "project" }] }),
		),
		(
			"members",
			json!({ "email": "dana@example.com", "role_id": MEMBER }),
		),
		(
			"invites",
			json!({ "email": "erin@example.com", "role_id": MEMBER }),
		),
	];
	for (round, (path, body)) in creates.into_iter().enumerate() {
		let slug = format!("make-{round}");
		let (s, team) = call(
			&w.app,
			"POST",
			"/api/v1/teams",
			Some(&w.bob),
			Some(json!({ "name": slug, "slug": slug })),
		)
		.await;
		assert!(s.is_success(), "{team}");
		let team = team["id"].as_i64().unwrap();
		let mut delete = db.begin().await.unwrap();
		sqlx::query("SELECT id FROM teams WHERE id = $1 FOR UPDATE")
			.bind(team)
			.execute(&mut *delete)
			.await
			.unwrap();
		let made = tokio::spawn({
			let (app, bob) = (w.app.clone(), w.bob.clone());
			async move {
				call(
					&app,
					"POST",
					&format!("{}/{path}", team_path(team)),
					Some(&bob),
					Some(body),
				)
				.await
			}
		});
		until_waiting(&db, 1).await;
		sqlx::query("DELETE FROM teams WHERE id = $1")
			.bind(team)
			.execute(&mut *delete)
			.await
			.unwrap();
		delete.commit().await.unwrap();
		let (s, b) = made.await.unwrap();
		assert_eq!(s, StatusCode::NOT_FOUND, "{path}: {b}");
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_token_create_that_lost_to_the_delete_is_a_404_not_a_500(db: PgPool) {
	let w = World::new(db.clone()).await;
	for round in 0..12 {
		let (s, team) = call(
			&w.app,
			"POST",
			"/api/v1/teams",
			Some(&w.bob),
			Some(json!({ "name": format!("lost-{round}"), "slug": format!("lost-{round}") })),
		)
		.await;
		assert!(s.is_success(), "{team}");
		let team = team["id"].as_i64().unwrap();
		// The delete holds the team and has deleted it; the create, past its checks, wants the team.
		let mut delete = db.begin().await.unwrap();
		sqlx::query("SELECT id FROM teams WHERE id = $1 FOR UPDATE")
			.bind(team)
			.execute(&mut *delete)
			.await
			.unwrap();
		let made = tokio::spawn({
			let (app, bob) = (w.app.clone(), w.bob.clone());
			async move {
				call(
					&app,
					"POST",
					&format!("{}/api-tokens", team_path(team)),
					Some(&bob),
					Some(json!({ "name": "ci", "scopes": ["read"] })),
				)
				.await
			}
		});
		until_waiting(&db, 1).await;
		sqlx::query("DELETE FROM teams WHERE id = $1")
			.bind(team)
			.execute(&mut *delete)
			.await
			.unwrap();
		delete.commit().await.unwrap();
		let (s, b) = made.await.unwrap();
		assert_eq!(s, StatusCode::NOT_FOUND, "round {round}: {b}");
	}
}

/// A limit change that keeps one limit's row locked and adds another must not hold that row
/// while it waits for the team: the delete holds the team and wants the row.
#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_limit_change_racing_the_delete_waits_for_it_and_is_not_found(db: PgPool) {
	use crate::quotas::QuotaKind::{Applications, Databases};
	let w = World::new(db.clone()).await;
	let admin = UserId(user_id(&db, "alice").await);
	crate::quotas::service::set_limits(
		&state(db.clone()),
		admin,
		TeamId(w.second),
		&[(Applications, Some(5))],
	)
	.await
	.unwrap();

	let mut delete = db.begin().await.unwrap();
	sqlx::query("SELECT id FROM teams WHERE id = $1 FOR UPDATE")
		.bind(w.second)
		.execute(&mut *delete)
		.await
		.unwrap();
	let changed = tokio::spawn({
		let s = state(db.clone());
		let team = TeamId(w.second);
		async move {
			crate::quotas::service::set_limits(
				&s,
				admin,
				team,
				&[(Applications, Some(6)), (Databases, Some(1))],
			)
			.await
		}
	});
	until_waiting(&db, 1).await;
	tokio::time::timeout(Duration::from_secs(30), async {
		sqlx::query("DELETE FROM teams WHERE id = $1")
			.bind(w.second)
			.execute(&mut *delete)
			.await
			.expect("no deadlock with the limit change");
		delete.commit().await.unwrap();
	})
	.await
	.expect("the delete finished");
	let err = changed.await.unwrap().unwrap_err();
	assert!(matches!(err, ServerError::NotFound), "{err:?}");
}
