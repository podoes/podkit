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
	db: PgPool,
	bob: String,
	team: i64,
	second: i64,
}

impl World {
	async fn new(db: PgPool) -> Self {
		let app = app_of(db.clone()).await;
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

#[db_test]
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

#[db_test]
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

#[db_test]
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

#[db_test]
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

#[db_test]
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

#[db_test]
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

#[db_test]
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
	let err = admin::delete_team(&w.db, alice, TeamId(w.team))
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

#[db_test]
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
async fn together<A, B>(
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

#[db_test]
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

#[db_test]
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
