//! `TEAM_CREATION` and who gets the host as a server (#292, #293).

use axum::Router;
use axum::http::StatusCode;
use serde_json::{Value, json};

use crate::state::{Registration, TeamCreation};
use crate::tests::{
	PgPool, call, count, db_test, server_id, signup, state_with_team_creation, user_with_team,
};

const MEMBER: i64 = 2;

const REFUSAL: &str =
	"Only the instance administrator can create teams. Ask them to invite you to a team.";

async fn app_in(db: PgPool, mode: TeamCreation) -> Router {
	crate::routes::routes(state_with_team_creation(db, mode))
		.await
		.unwrap()
}

async fn create_team(app: &Router, token: &str, slug: &str) -> (StatusCode, Value) {
	call(
		app,
		"POST",
		"/api/v1/teams",
		Some(token),
		Some(json!({ "name": slug, "slug": slug })),
	)
	.await
}

async fn servers_of(db: &PgPool, team: i64) -> Vec<(String, bool)> {
	sqlx::query_as("SELECT name, is_local FROM servers WHERE team_id = $1 ORDER BY id")
		.bind(team)
		.fetch_all(db)
		.await
		.unwrap()
}

async fn team_count(db: &PgPool, slug: &str) -> i64 {
	sqlx::query_scalar("SELECT COUNT(*) FROM teams WHERE slug = $1")
		.bind(slug)
		.fetch_one(db)
		.await
		.unwrap()
}

async fn project_and_environment(app: &Router, token: &str, team: i64) -> (i64, i64) {
	let (s, project) = call(
		app,
		"POST",
		&format!("/api/v1/teams/{team}/projects"),
		Some(token),
		Some(json!({ "name": "web", "slug": "web" })),
	)
	.await;
	assert!(s.is_success(), "{project}");
	let project = project["id"].as_i64().unwrap();
	let (_, envs) = call(
		app,
		"GET",
		&format!("/api/v1/teams/{team}/projects/{project}/environments"),
		Some(token),
		None,
	)
	.await;
	(project, envs[0]["id"].as_i64().unwrap())
}

async fn create_app(
	app: &Router,
	token: &str,
	team: i64,
	place: (i64, i64),
	slug: &str,
	server: Option<i64>,
) -> (StatusCode, Value) {
	let mut body = json!({
		"name": slug, "slug": slug, "environment_id": place.1,
		"repo_url": "https://github.com/traefik/whoami", "git_ref": "master",
		"container_port": 80,
	});
	if let Some(server) = server {
		body["server_id"] = json!(server);
	}
	call(
		app,
		"POST",
		&format!("/api/v1/teams/{team}/projects/{}/applications", place.0),
		Some(token),
		Some(body),
	)
	.await
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn with_admin_only_the_administrator_creates_teams_and_its_team_has_the_host(db: PgPool) {
	let app = app_in(db.clone(), TeamCreation::Admin).await;

	let alice = signup(&app, "alice").await;
	let (s, team) = create_team(&app, &alice, "alice").await;
	assert_eq!(
		s,
		StatusCode::OK,
		"the first account makes its first team: {team}"
	);
	assert_eq!(
		servers_of(&db, team["id"].as_i64().unwrap()).await,
		[("local".to_owned(), true)]
	);

	// Bob joins alice's team by invite.
	let (s, invite) = call(
		&app,
		"POST",
		&format!("/api/v1/teams/{}/invites", team["id"]),
		Some(&alice),
		Some(json!({ "email": "bob@example.com", "role_id": MEMBER })),
	)
	.await;
	assert_eq!(s, StatusCode::CREATED, "{invite}");
	let link = invite["link"].as_str().unwrap();
	let (s, body) = call(
		&app,
		"POST",
		"/api/v1/auth/register",
		None,
		Some(json!({
			"name": "bob", "email": "bob@example.com", "password": "correct horse battery",
			"invite": link.rsplit('/').next().unwrap(),
		})),
	)
	.await;
	assert_eq!(s, StatusCode::CREATED, "{body}");
	let (_, login) = call(
		&app,
		"POST",
		"/api/v1/auth/login",
		None,
		Some(json!({ "email": "bob@example.com", "password": "correct horse battery" })),
	)
	.await;
	let bob = login["token"].as_str().unwrap();

	let (s, refused) = create_team(&app, bob, "bobs").await;
	assert_eq!(s, StatusCode::FORBIDDEN, "{refused}");
	assert_eq!(refused["error"], REFUSAL);
	assert_eq!(team_count(&db, "bobs").await, 0);

	let (_, mine) = call(&app, "GET", "/api/v1/teams", Some(bob), None).await;
	assert_eq!(
		mine.as_array().unwrap().len(),
		1,
		"only the inviting team: {mine}"
	);
	assert_eq!(mine[0]["slug"], "alice");

	// The administrator can still make more.
	let (s, second) = create_team(&app, &alice, "second").await;
	assert_eq!(s, StatusCode::OK, "{second}");
	assert_eq!(
		servers_of(&db, second["id"].as_i64().unwrap()).await.len(),
		1
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn sign_up_on_an_open_instance_with_admin_only_makes_an_account_with_no_team(db: PgPool) {
	let mut state = state_with_team_creation(db.clone(), TeamCreation::Admin);
	let mut config = (*state.config).clone();
	config.registration = Registration::Open;
	state.config = std::sync::Arc::new(config);
	let app = crate::routes::routes(state).await.unwrap();

	let alice = signup(&app, "alice").await;
	create_team(&app, &alice, "alice").await;
	let carol = signup(&app, "carol").await;

	assert_eq!(count(&db, "users").await, 2);
	let (s, teams) = call(&app, "GET", "/api/v1/teams", Some(&carol), None).await;
	assert_eq!(s, StatusCode::OK);
	assert_eq!(teams, json!([]), "a new account is in no team");
	assert_eq!(count(&db, "teams").await, 1);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn with_anyone_a_second_users_team_has_no_server_until_it_is_lent_one(db: PgPool) {
	let app = app_in(db.clone(), TeamCreation::Anyone).await;
	let (alice, a_team) = user_with_team(&app, "alice").await;
	let (bob, b_team) = user_with_team(&app, "bob").await;

	assert_eq!(servers_of(&db, a_team).await, [("local".to_owned(), true)]);
	assert_eq!(servers_of(&db, b_team).await, []);
	let (_, listed) = call(
		&app,
		"GET",
		&format!("/api/v1/teams/{b_team}/servers"),
		Some(&bob),
		None,
	)
	.await;
	assert_eq!(listed, json!([]));

	let a_place = project_and_environment(&app, &alice, a_team).await;
	let b_place = project_and_environment(&app, &bob, b_team).await;
	let local = server_id(&db, a_team).await;

	let (s, body) = create_app(&app, &bob, b_team, b_place, "before", Some(local)).await;
	assert_eq!(
		s,
		StatusCode::NOT_FOUND,
		"the host is not bob's yet: {body}"
	);
	let (s, body) = create_app(&app, &bob, b_team, b_place, "auto", None).await;
	assert!(!s.is_success(), "no server to place on: {body}");

	let (s, grants) = call(
		&app,
		"POST",
		&format!("/api/v1/teams/{a_team}/servers/{local}/grants"),
		Some(&alice),
		Some(json!({ "team_slug": "bob" })),
	)
	.await;
	assert_eq!(
		s,
		StatusCode::CREATED,
		"the administrator's local server can be lent: {grants}"
	);
	let (s, made) = create_app(&app, &bob, b_team, b_place, "lent", Some(local)).await;
	assert_eq!(s, StatusCode::OK, "{made}");
	assert_eq!(made["server_id"], local);

	let (s, revoked) = call(
		&app,
		"DELETE",
		&format!("/api/v1/teams/{a_team}/servers/{local}/grants/{b_team}"),
		Some(&alice),
		None,
	)
	.await;
	assert_eq!(s, StatusCode::OK, "{revoked}");
	let (s, body) = create_app(&app, &bob, b_team, b_place, "after", Some(local)).await;
	assert_eq!(
		s,
		StatusCode::NOT_FOUND,
		"revoking takes the access back: {body}"
	);
	let _ = a_place;
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn the_cleanup_migration_removes_an_unused_local_server_of_a_team_without_the_administrator(
	db: PgPool,
) {
	let app = app_in(db.clone(), TeamCreation::Anyone).await;
	let (_, admin_team) = user_with_team(&app, "alice").await;
	let (_, unused_team) = user_with_team(&app, "bob").await;
	let (carol, used_team) = user_with_team(&app, "carol").await;
	let (_, lent_team) = user_with_team(&app, "dave").await;
	let (_, shared_team) = user_with_team(&app, "erin").await;
	let unused = server_id(&db, unused_team).await;
	let used = server_id(&db, used_team).await;
	let lent = server_id(&db, lent_team).await;
	let shared = server_id(&db, shared_team).await;

	let place = project_and_environment(&app, &carol, used_team).await;
	let (s, made) = create_app(&app, &carol, used_team, place, "web", Some(used)).await;
	assert_eq!(s, StatusCode::OK, "{made}");
	sqlx::query("INSERT INTO server_grants (server_id, team_id) VALUES ($1, $2)")
		.bind(lent)
		.bind(admin_team)
		.execute(&db)
		.await
		.unwrap();
	// The administrator is also a member of this team: its host stays.
	sqlx::query("INSERT INTO team_members (id, team_id, user_id, role_id) SELECT 777001, $1, (SELECT id FROM users ORDER BY created_at, id LIMIT 1), role_id FROM team_members WHERE team_id = $1")
		.bind(shared_team)
		.execute(&db)
		.await
		.unwrap();

	sqlx::raw_sql(include_str!("../../migrations/0105_team_host_gate.up.sql"))
		.execute(&db)
		.await
		.unwrap();

	let remaining: Vec<i64> =
		sqlx::query_scalar("SELECT id FROM servers WHERE is_local ORDER BY id")
			.fetch_all(&db)
			.await
			.unwrap();
	assert!(!remaining.contains(&unused), "an unused one goes");
	assert!(remaining.contains(&used), "one with an application stays");
	assert!(remaining.contains(&lent), "one that is lent stays");
	assert!(
		remaining.contains(&shared),
		"the administrator's own team keeps it"
	);
	assert_eq!(servers_of(&db, admin_team).await.len(), 1);
	assert_eq!(count(&db, "applications").await, 1);
}

#[test]
fn an_unknown_team_creation_value_is_refused_with_the_valid_ones() {
	assert_eq!("admin".parse(), Ok(TeamCreation::Admin));
	assert_eq!(" Anyone ".parse(), Ok(TeamCreation::Anyone));
	assert_eq!(
		"nobody".parse::<TeamCreation>(),
		Err("invalid team creation policy \"nobody\"; use admin or anyone".to_owned())
	);
}
