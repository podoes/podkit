//! Removing a member from a team: what it closes, what it leaves alone, who may do it.
//! `cargo test -p podkit-core --lib -- members::remove_tests`

use axum::Router;
use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::error::ServerError;
use crate::ids::{AuthProviderId, RoleId, TeamId, TeamMemberId, UserId};
use crate::members::{self as core, Removal, service as members};
use crate::sso::providers::Provider;
use crate::sso::{Identity, Kind, signin};
use crate::tests::api_tokens::{make, secret};
use crate::tests::{
	app, call, count, db_test, join_by_invite, signup, state, user_id, user_with_team,
};

const OWNER: i64 = 1;
const MEMBER: i64 = 2;
const ADMIN: i64 = 3;
const DEVELOPER: i64 = 4;

fn member_url(team: i64, user: i64) -> String {
	format!("/api/v1/teams/{team}/members/{user}")
}

fn tokens_url(team: i64, user: i64) -> String {
	format!("{}/api-tokens", member_url(team, user))
}

async fn status(app: &Router, method: &str, uri: &str, who: &str) -> StatusCode {
	call(app, method, uri, Some(who), None).await.0
}

/// A team owned by alice with bob in it as a developer, and bob's other team (owned by zed)
/// where he is a member too. Each of bob's two teams has a token of his with every scope.
struct Scene {
	app: Router,
	alice: String,
	bob: String,
	zed: String,
	team: i64,
	other: i64,
	bob_id: i64,
	bob_token: Value,
	bob_other_token: Value,
}

async fn scene(db: &PgPool) -> Scene {
	let app = app(db.clone()).await;
	let (alice, team) = user_with_team(&app, "alice").await;
	let (zed, other) = user_with_team(&app, "zed").await;
	let bob = signup(&app, "bob").await;
	join_by_invite(&app, &alice, team, &bob, "bob@example.com", DEVELOPER).await;
	join_by_invite(&app, &zed, other, &bob, "bob@example.com", MEMBER).await;
	let bob_id = user_id(db, "bob").await;
	let all = json!({ "scopes": ["root"] });
	let bob_token = make(&app, &bob, team, all.clone()).await;
	let bob_other_token = make(&app, &bob, other, all).await;
	Scene {
		app,
		alice,
		bob,
		zed,
		team,
		other,
		bob_id,
		bob_token,
		bob_other_token,
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_removed_member_is_out_of_the_team_with_session_and_token(db: PgPool) {
	let sc = scene(&db).await;
	let (app, team) = (&sc.app, sc.team);
	let projects = format!("/api/v1/teams/{team}/projects");
	let token = secret(&sc.bob_token);
	assert_eq!(status(app, "GET", &projects, &sc.bob).await, StatusCode::OK);
	assert_eq!(status(app, "GET", &projects, token).await, StatusCode::OK);

	let s = status(app, "DELETE", &member_url(team, sc.bob_id), &sc.alice).await;
	assert_eq!(s, StatusCode::NO_CONTENT);

	// The session still signs bob in, but the team is not his: a stranger's 404.
	assert_eq!(
		status(app, "GET", &projects, &sc.bob).await,
		StatusCode::NOT_FOUND
	);
	// The token is gone with the membership, so it is not even a token any more.
	assert_eq!(
		status(app, "GET", &projects, token).await,
		StatusCode::UNAUTHORIZED
	);
	assert_eq!(
		status(app, "GET", "/api/v1/teams", token).await,
		StatusCode::UNAUTHORIZED
	);
	// They are not in the member list either.
	let (_, list) = call(
		app,
		"GET",
		&format!("/api/v1/teams/{team}/members"),
		Some(&sc.alice),
		None,
	)
	.await;
	assert_eq!(list.as_array().unwrap().len(), 1, "{list}");

	let audit: Vec<String> = sqlx::query_scalar(
		"SELECT action FROM audit_events WHERE team_id = $1 AND action IN ('member.remove', 'api_token.revoke')
		ORDER BY action",
	)
	.bind(team)
	.fetch_all(&db)
	.await
	.unwrap();
	assert_eq!(audit, ["api_token.revoke", "member.remove"]);
	let diff: Value = sqlx::query_scalar(
		"SELECT diff FROM audit_events WHERE team_id = $1 AND action = 'member.remove'",
	)
	.bind(team)
	.fetch_one(&db)
	.await
	.unwrap();
	assert!(diff.to_string().contains("tokens_revoked"), "{diff}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn removal_leaves_the_members_other_teams_alone(db: PgPool) {
	let sc = scene(&db).await;
	let app = &sc.app;
	status(app, "DELETE", &member_url(sc.team, sc.bob_id), &sc.alice).await;

	let other = format!("/api/v1/teams/{}/projects", sc.other);
	assert_eq!(status(app, "GET", &other, &sc.bob).await, StatusCode::OK);
	assert_eq!(
		status(app, "GET", &other, secret(&sc.bob_other_token)).await,
		StatusCode::OK
	);
	let tokens: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM api_tokens WHERE team_id = $1")
		.bind(sc.other)
		.fetch_one(&db)
		.await
		.unwrap();
	assert_eq!(tokens, 1);
	let (_, teams) = call(app, "GET", "/api/v1/teams", Some(&sc.bob), None).await;
	let ids: Vec<i64> = teams
		.as_array()
		.unwrap()
		.iter()
		.map(|t| t["id"].as_i64().unwrap())
		.collect();
	assert_eq!(ids, [sc.other]);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn joining_again_does_not_bring_the_old_token_back(db: PgPool) {
	let sc = scene(&db).await;
	let app = &sc.app;
	status(app, "DELETE", &member_url(sc.team, sc.bob_id), &sc.alice).await;
	join_by_invite(
		app,
		&sc.alice,
		sc.team,
		&sc.bob,
		"bob@example.com",
		DEVELOPER,
	)
	.await;
	let projects = format!("/api/v1/teams/{}/projects", sc.team);
	assert_eq!(status(app, "GET", &projects, &sc.bob).await, StatusCode::OK);
	assert_eq!(
		status(app, "GET", &projects, secret(&sc.bob_token)).await,
		StatusCode::UNAUTHORIZED
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_member_who_may_not_remove_cannot_and_neither_can_a_stranger(db: PgPool) {
	let sc = scene(&db).await;
	let app = &sc.app;
	let carol = signup(app, "carol").await;
	join_by_invite(
		app,
		&sc.alice,
		sc.team,
		&carol,
		"carol@example.com",
		DEVELOPER,
	)
	.await;
	let alice_id = user_id(&db, "alice").await;
	let carol_id = user_id(&db, "carol").await;

	// A developer holds no `delete membership`.
	assert_eq!(
		status(app, "DELETE", &member_url(sc.team, sc.bob_id), &carol).await,
		StatusCode::FORBIDDEN
	);
	// Nor reads the tokens of others, nor revokes one.
	assert_eq!(
		status(app, "GET", &tokens_url(sc.team, sc.bob_id), &carol).await,
		StatusCode::FORBIDDEN
	);
	let id = sc.bob_token["id"].as_i64().unwrap();
	assert_eq!(
		status(
			app,
			"DELETE",
			&format!("{}/{id}", tokens_url(sc.team, sc.bob_id)),
			&carol
		)
		.await,
		StatusCode::FORBIDDEN
	);
	// The Owner of another team is a stranger to this one: 404, as for anything of it.
	for (method, uri) in [
		("DELETE", member_url(sc.team, sc.bob_id)),
		("DELETE", member_url(sc.team, alice_id)),
		("GET", tokens_url(sc.team, sc.bob_id)),
		("DELETE", format!("{}/{id}", tokens_url(sc.team, sc.bob_id))),
	] {
		assert_eq!(
			status(app, method, &uri, &sc.zed).await,
			StatusCode::NOT_FOUND,
			"{method} {uri}"
		);
	}
	// Zed's own team has bob as a member, but the path names alice's team: still nothing.
	assert_eq!(
		status(app, "GET", &tokens_url(sc.other, carol_id), &sc.zed).await,
		StatusCode::NOT_FOUND
	);
	assert_eq!(count(&db, "team_members").await, 5);
	assert_eq!(count(&db, "api_tokens").await, 2);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn an_admin_removes_what_they_may_and_neither_an_owner_nor_their_tokens_view(db: PgPool) {
	let sc = scene(&db).await;
	let app = &sc.app;
	let dana = signup(app, "dana").await;
	join_by_invite(app, &sc.alice, sc.team, &dana, "dana@example.com", ADMIN).await;
	let alice_id = user_id(&db, "alice").await;

	// An Admin may not remove someone who can do more than they can.
	let (s, body) = call(
		app,
		"DELETE",
		&member_url(sc.team, alice_id),
		Some(&dana),
		None,
	)
	.await;
	assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
	// Tokens of others are the Owner's.
	assert_eq!(
		status(app, "GET", &tokens_url(sc.team, sc.bob_id), &dana).await,
		StatusCode::FORBIDDEN
	);
	// A developer, they remove.
	assert_eq!(
		status(app, "DELETE", &member_url(sc.team, sc.bob_id), &dana).await,
		StatusCode::NO_CONTENT
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn an_owner_cannot_remove_themselves_or_a_stranger_or_the_last_owner(db: PgPool) {
	let sc = scene(&db).await;
	let app = &sc.app;
	let alice_id = user_id(&db, "alice").await;
	let zed_id = user_id(&db, "zed").await;

	let (s, body) = call(
		app,
		"DELETE",
		&member_url(sc.team, alice_id),
		Some(&sc.alice),
		None,
	)
	.await;
	assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
	// Not in the team: nothing to remove.
	assert_eq!(
		status(app, "DELETE", &member_url(sc.team, zed_id), &sc.alice).await,
		StatusCode::NOT_FOUND
	);

	// With a second Owner, an Owner removes the other; the one left cannot remove themselves.
	let (s, _) = call(
		app,
		"PATCH",
		&member_url(sc.team, sc.bob_id),
		Some(&sc.alice),
		Some(json!({ "role_id": OWNER })),
	)
	.await;
	assert_eq!(s, StatusCode::NO_CONTENT);
	assert_eq!(
		status(app, "DELETE", &member_url(sc.team, alice_id), &sc.bob).await,
		StatusCode::NO_CONTENT
	);
	let (s, body) = call(
		app,
		"DELETE",
		&member_url(sc.team, sc.bob_id),
		Some(&sc.bob),
		None,
	)
	.await;
	assert_eq!(s, StatusCode::BAD_REQUEST, "yourself: {body}");
	assert_eq!(owners(&db, sc.team).await, 1);

	// The shared check itself, for a caller who is the only Owner and names themselves.
	let (team, bob) = (TeamId(sc.team), UserId(sc.bob_id));
	let r = core::remove(&db, team, bob, bob).await.unwrap();
	assert_eq!(r, Removal::LastOwner);
	assert_eq!(owners(&db, sc.team).await, 1);
}

async fn owners(db: &PgPool, team: i64) -> i64 {
	sqlx::query_scalar("SELECT COUNT(*) FROM team_members WHERE team_id = $1 AND role_id = $2")
		.bind(team)
		.bind(OWNER)
		.fetch_one(db)
		.await
		.unwrap()
}

/// Two Owners remove each other at the same instant: one goes, the other stays the Owner.
#[db_test(migrator = "crate::db::MIGRATOR")]
async fn two_owners_removing_each_other_leave_one(db: PgPool) {
	let sc = scene(&db).await;
	let (a, b) = (UserId(user_id(&db, "alice").await), UserId(sc.bob_id));
	for round in 0..15 {
		let team = TeamId::generate();
		sqlx::query("INSERT INTO teams (id, name, slug, logo) VALUES ($1, $2, $2, '')")
			.bind(team.0)
			.bind(format!("race{round}"))
			.execute(&db)
			.await
			.unwrap();
		for u in [a, b] {
			sqlx::query(
				"INSERT INTO team_members (id, team_id, user_id, role_id) VALUES ($1, $2, $3, $4)",
			)
			.bind(TeamMemberId::generate().0)
			.bind(team.0)
			.bind(u.0)
			.bind(OWNER)
			.execute(&db)
			.await
			.unwrap();
		}
		let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
		let (b1, b2) = (barrier.clone(), barrier);
		let (d1, d2) = (db.clone(), db.clone());
		let x = tokio::spawn(async move {
			b1.wait().await;
			core::remove(&d1, team, a, b).await
		});
		let y = tokio::spawn(async move {
			b2.wait().await;
			core::remove(&d2, team, b, a).await
		});
		let (x, y) = (x.await.unwrap().unwrap(), y.await.unwrap().unwrap());
		assert_eq!(owners(&db, team.0).await, 1, "round {round}: {x:?} {y:?}");
		let went = [&x, &y]
			.iter()
			.filter(|r| matches!(r, Removal::Removed { .. }))
			.count();
		assert_eq!(went, 1, "round {round}: {x:?} {y:?}");
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_developer_cannot_remove_an_owner_through_the_service(db: PgPool) {
	let sc = scene(&db).await;
	let alice = UserId(user_id(&db, "alice").await);
	let r = members::remove(&db, UserId(sc.bob_id), TeamId(sc.team), alice).await;
	assert!(matches!(r, Err(ServerError::Forbidden)), "{r:?}");
	assert_eq!(owners(&db, sc.team).await, 1);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn removal_ends_the_open_invites_to_the_member_and_the_ones_they_sent(db: PgPool) {
	let sc = scene(&db).await;
	let app = &sc.app;
	// bob (a developer) holds no `create membership`, so make him able to invite first.
	sqlx::query("UPDATE team_members SET role_id = $3 WHERE team_id = $1 AND user_id = $2")
		.bind(sc.team)
		.bind(sc.bob_id)
		.bind(ADMIN)
		.execute(&db)
		.await
		.unwrap();
	let (s, _) = call(
		app,
		"POST",
		&format!("/api/v1/teams/{}/invites", sc.team),
		Some(&sc.bob),
		Some(json!({ "email": "erin@example.com", "role_id": MEMBER })),
	)
	.await;
	assert!(s.is_success());
	// An invite to bob's own address, which an old link of his could still redeem.
	sqlx::query(
		"INSERT INTO team_invites (id, team_id, email, role_id, token_hash, invited_by, expires_at)
		VALUES (900, $1, 'bob@example.com', $2, $3, NULL, NOW() + INTERVAL '1 day')",
	)
	.bind(sc.team)
	.bind(MEMBER)
	.bind(vec![7u8; 32])
	.execute(&db)
	.await
	.unwrap();
	assert_eq!(count(&db, "team_invites").await, 2);

	assert_eq!(
		status(app, "DELETE", &member_url(sc.team, sc.bob_id), &sc.alice).await,
		StatusCode::NO_CONTENT
	);
	assert_eq!(count(&db, "team_invites").await, 0);
}

fn provider(team: TeamId) -> Provider {
	Provider {
		id: AuthProviderId(0),
		team: Some(team),
		kind: Kind::Oidc,
		slug: "corp".to_owned(),
		name: "Corp".to_owned(),
		issuer: None,
		client_id: "c".to_owned(),
		scopes: String::new(),
		jit: true,
		allow_unverified_email: false,
		group_claim: None,
		group_roles: Vec::new(),
		enabled: true,
	}
}

async fn is_member(db: &PgPool, team: i64, user: i64) -> bool {
	crate::auth::team_gate::is_member(db, UserId(user), TeamId(team))
		.await
		.unwrap()
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn the_teams_identity_provider_does_not_add_a_removed_member_back(db: PgPool) {
	let sc = scene(&db).await;
	let st = state(db.clone());
	let (team, bob) = (TeamId(sc.team), UserId(sc.bob_id));
	let provider = provider(team);
	status(
		&sc.app,
		"DELETE",
		&member_url(sc.team, sc.bob_id),
		&sc.alice,
	)
	.await;

	signin::apply_groups(&st, &provider, bob, &[])
		.await
		.unwrap();
	assert!(
		!is_member(&db, sc.team, sc.bob_id).await,
		"a sign-in through the team's provider re-added them"
	);

	// An Owner adding them is the decision that ends it; the provider then keeps them as usual.
	let (s, body) = call(
		&sc.app,
		"POST",
		&format!("/api/v1/teams/{}/members", sc.team),
		Some(&sc.alice),
		Some(json!({ "email": "bob@example.com", "role_id": MEMBER })),
	)
	.await;
	assert!(s.is_success(), "{s} {body}");
	assert!(is_member(&db, sc.team, sc.bob_id).await);
	assert_eq!(count(&db, "removed_team_members").await, 0);

	// A person the Owner never removed is still added by the provider.
	signup(&sc.app, "carol").await;
	let carol = UserId(user_id(&db, "carol").await);
	signin::apply_groups(&st, &provider, carol, &[])
		.await
		.unwrap();
	assert!(is_member(&db, sc.team, carol.0).await);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn an_owner_lists_and_revokes_the_tokens_of_a_member(db: PgPool) {
	let sc = scene(&db).await;
	let app = &sc.app;
	let id = sc.bob_token["id"].as_i64().unwrap();

	let (s, list) = call(
		app,
		"GET",
		&tokens_url(sc.team, sc.bob_id),
		Some(&sc.alice),
		None,
	)
	.await;
	assert_eq!(s, StatusCode::OK, "{list}");
	let list = list.as_array().unwrap();
	assert_eq!(list.len(), 1, "only bob's token of this team");
	assert_eq!(list[0]["id"], id);
	assert_eq!(list[0]["name"], "ci");
	assert!(list[0].get("secret").is_none() && list[0].get("hash").is_none());

	// A token of the other team is not this team's to revoke.
	let foreign = sc.bob_other_token["id"].as_i64().unwrap();
	let (s, _) = call(
		app,
		"DELETE",
		&format!("{}/{foreign}", tokens_url(sc.team, sc.bob_id)),
		Some(&sc.alice),
		None,
	)
	.await;
	assert_eq!(s, StatusCode::NOT_FOUND);

	let (s, _) = call(
		app,
		"DELETE",
		&format!("{}/{id}", tokens_url(sc.team, sc.bob_id)),
		Some(&sc.alice),
		None,
	)
	.await;
	assert_eq!(s, StatusCode::OK);
	// At once, and bob is still a member with a working session and other tokens.
	let projects = format!("/api/v1/teams/{}/projects", sc.team);
	assert_eq!(
		status(app, "GET", &projects, secret(&sc.bob_token)).await,
		StatusCode::UNAUTHORIZED
	);
	assert_eq!(status(app, "GET", &projects, &sc.bob).await, StatusCode::OK);
	let revoked: i64 = sqlx::query_scalar(
		"SELECT COUNT(*) FROM audit_events WHERE team_id = $1 AND action = 'api_token.revoke'",
	)
	.bind(sc.team)
	.fetch_one(&db)
	.await
	.unwrap();
	assert_eq!(revoked, 1);

	// Someone outside the team has none to list.
	let zed_id = user_id(&db, "zed").await;
	assert_eq!(
		status(app, "GET", &tokens_url(sc.team, zed_id), &sc.alice).await,
		StatusCode::NOT_FOUND
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn an_api_token_needs_root_to_remove_a_member_or_see_tokens(db: PgPool) {
	let sc = scene(&db).await;
	let app = &sc.app;
	let read = make(
		app,
		&sc.alice,
		sc.team,
		json!({ "name": "r", "scopes": ["read"] }),
	)
	.await;
	let delete = make(
		app,
		&sc.alice,
		sc.team,
		json!({ "name": "d", "scopes": ["read", "delete"] }),
	)
	.await;
	for t in [&read, &delete] {
		assert_eq!(
			status(app, "GET", &tokens_url(sc.team, sc.bob_id), secret(t)).await,
			StatusCode::FORBIDDEN
		);
		assert_eq!(
			status(app, "DELETE", &member_url(sc.team, sc.bob_id), secret(t)).await,
			StatusCode::FORBIDDEN
		);
	}
	let root = make(
		app,
		&sc.alice,
		sc.team,
		json!({ "name": "root", "scopes": ["root"] }),
	)
	.await;
	assert_eq!(
		status(app, "GET", &tokens_url(sc.team, sc.bob_id), secret(&root)).await,
		StatusCode::OK
	);
	assert_eq!(
		status(
			app,
			"DELETE",
			&member_url(sc.team, sc.bob_id),
			secret(&root)
		)
		.await,
		StatusCode::NO_CONTENT
	);
}

/// A token made while the member is being removed does not outlive the removal.
#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_token_made_beside_the_removal_does_not_survive_it(db: PgPool) {
	let sc = scene(&db).await;
	let (team, bob) = (TeamId(sc.team), UserId(sc.bob_id));
	let alice = UserId(user_id(&db, "alice").await);
	for round in 0..15 {
		// Bob is back in the team each round.
		sqlx::query("DELETE FROM team_members WHERE team_id = $1 AND user_id = $2")
			.bind(team.0)
			.bind(bob.0)
			.execute(&db)
			.await
			.unwrap();
		join_by_invite(
			&sc.app,
			&sc.alice,
			sc.team,
			&sc.bob,
			"bob@example.com",
			DEVELOPER,
		)
		.await;
		let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
		let (b1, b2) = (barrier.clone(), barrier);
		let (d1, d2) = (db.clone(), db.clone());
		let make = tokio::spawn(async move {
			b1.wait().await;
			crate::auth::tokens::service::create(
				&d1,
				bob,
				team,
				crate::auth::tokens::service::CreateInput {
					name: format!("race{round}"),
					scopes: vec![crate::auth::tokens::Scope::Read],
					project_ids: Vec::new(),
					ceiling: None,
					expires_at: None,
				},
			)
			.await
		});
		let remove = tokio::spawn(async move {
			b2.wait().await;
			members::remove(&d2, alice, team, bob).await
		});
		let (made, removed) = (make.await.unwrap(), remove.await.unwrap());
		removed.unwrap();
		let left: i64 = sqlx::query_scalar(
			"SELECT COUNT(*) FROM api_tokens WHERE team_id = $1 AND user_id = $2 AND name LIKE 'race%'",
		)
		.bind(team.0)
		.bind(bob.0)
		.fetch_one(&db)
		.await
		.unwrap();
		assert_eq!(left, 0, "round {round}: {:?}", made.map(|m| m.token.name));
	}
}

fn identity(subject: &str, email: &str) -> Identity {
	Identity {
		subject: subject.to_owned(),
		email: Some(email.to_owned()),
		email_verified: true,
		name: "Bob".to_owned(),
		groups: Vec::new(),
	}
}

/// A provider that spells the address in other case finds the account, so no second account is
/// made that the removal would not know.
#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_provider_spelling_the_address_in_other_case_finds_the_account(db: PgPool) {
	let sc = scene(&db).await;
	let st = state(db.clone());
	let provider = provider(TeamId(sc.team));
	let users = count(&db, "users").await;
	let found = signin::resolve(&st, &provider, &identity("sub-1", "BOB@example.com"))
		.await
		.unwrap();
	assert_eq!(found, signin::Resolved::Link(UserId(sc.bob_id)));
	assert_eq!(
		count(&db, "users").await,
		users,
		"a second account was made"
	);
}

/// Two accounts that differ only in case: the exact spelling wins, and with no exact one neither
/// is picked.
#[db_test(migrator = "crate::db::MIGRATOR")]
async fn accounts_differing_only_in_case_are_never_mixed_up(db: PgPool) {
	let sc = scene(&db).await;
	let st = state(db.clone());
	let provider = provider(TeamId(sc.team));
	let mut ids = Vec::new();
	for email in ["Dan@example.com", "dAN@example.com"] {
		let id = UserId::generate();
		sqlx::query(
			"INSERT INTO users (id, name, email, password_hash) VALUES ($1, 'dan', $2, 'x')",
		)
		.bind(id.0)
		.bind(email)
		.execute(&db)
		.await
		.unwrap();
		ids.push(id);
	}
	let exact = signin::resolve(&st, &provider, &identity("s-2", "dAN@example.com"))
		.await
		.unwrap();
	assert_eq!(exact, signin::Resolved::Link(ids[1]));
	let r = signin::resolve(&st, &provider, &identity("s-3", "DAN@example.com")).await;
	assert!(
		matches!(&r, Err(ServerError::Validation(m)) if m.contains("different letter case")),
		"{r:?}"
	);
}

/// The removal is remembered by address: deleting the account and signing up again does not let
/// the provider put the person back.
#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_removal_outlives_the_account(db: PgPool) {
	let sc = scene(&db).await;
	let st = state(db.clone());
	let (team, admin) = (TeamId(sc.team), UserId(user_id(&db, "alice").await));
	let provider = provider(team);
	status(
		&sc.app,
		"DELETE",
		&member_url(sc.team, sc.bob_id),
		&sc.alice,
	)
	.await;
	crate::admin::service::delete_user(&db, admin, UserId(sc.bob_id))
		.await
		.unwrap();
	signup(&sc.app, "bob").await;
	let again = UserId(user_id(&db, "bob").await);
	assert_ne!(again.0, sc.bob_id);
	signin::apply_groups(&st, &provider, again, &[])
		.await
		.unwrap();
	assert!(!is_member(&db, sc.team, again.0).await);
}

/// Holds the team's lock the way a writer in flight does while the caller is being removed.
async fn removed_while_waiting<T: std::fmt::Debug + Send + 'static>(
	db: &PgPool,
	team: i64,
	caller: i64,
	op: impl std::future::Future<Output = T> + Send + 'static,
) -> T {
	let mut tx = db.begin().await.unwrap();
	core::lock_team(&mut tx, TeamId(team)).await.unwrap();
	sqlx::query("DELETE FROM team_members WHERE team_id = $1 AND user_id = $2")
		.bind(team)
		.bind(caller)
		.execute(&mut *tx)
		.await
		.unwrap();
	let task = tokio::spawn(op);
	tokio::time::sleep(std::time::Duration::from_millis(400)).await;
	assert!(!task.is_finished(), "the writer did not wait for the lock");
	tx.commit().await.unwrap();
	task.await.unwrap()
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_member_removed_while_changing_a_role_or_adding_grants_nothing(db: PgPool) {
	let sc = scene(&db).await;
	let app = &sc.app;
	// bob manages members; carol shares zed's team with him, so he may add her.
	sqlx::query("UPDATE team_members SET role_id = $3 WHERE team_id = $1 AND user_id = $2")
		.bind(sc.team)
		.bind(sc.bob_id)
		.bind(ADMIN)
		.execute(&db)
		.await
		.unwrap();
	let carol = signup(app, "carol").await;
	join_by_invite(
		app,
		&sc.alice,
		sc.team,
		&carol,
		"carol@example.com",
		DEVELOPER,
	)
	.await;
	join_by_invite(app, &sc.zed, sc.other, &carol, "carol@example.com", MEMBER).await;
	let carol_id = user_id(&db, "carol").await;
	let (team, bob) = (TeamId(sc.team), UserId(sc.bob_id));

	let pool = db.clone();
	let r = removed_while_waiting(&db, sc.team, sc.bob_id, async move {
		members::update_role(&pool, bob, team, UserId(carol_id), RoleId(MEMBER)).await
	})
	.await;
	assert!(matches!(r, Err(ServerError::NotFound)), "{r:?}");
	assert_eq!(
		crate::tests::member_role(&db, sc.team, "carol").await,
		DEVELOPER
	);

	// Back in, as an Admin, then added to nothing while removed: dan joins zed's team too.
	let dan = signup(app, "dan").await;
	join_by_invite(app, &sc.zed, sc.other, &dan, "dan@example.com", MEMBER).await;
	sqlx::query("INSERT INTO team_members (id, team_id, user_id, role_id) VALUES ($1, $2, $3, $4)")
		.bind(TeamMemberId::generate().0)
		.bind(sc.team)
		.bind(sc.bob_id)
		.bind(ADMIN)
		.execute(&db)
		.await
		.unwrap();
	let pool = db.clone();
	let r = removed_while_waiting(&db, sc.team, sc.bob_id, async move {
		members::add(&pool, bob, team, "dan@example.com", RoleId(MEMBER)).await
	})
	.await;
	assert!(matches!(r, Err(ServerError::NotFound)), "{r:?}");
	assert!(!is_member(&db, sc.team, user_id(&db, "dan").await).await);
}

/// A removal beside the deletion or suspension of the people involved neither deadlocks nor
/// fails with a database error.
#[db_test(migrator = "crate::db::MIGRATOR")]
async fn removal_beside_an_account_deletion_does_not_deadlock(db: PgPool) {
	let sc = scene(&db).await;
	let admin = UserId(user_id(&db, "alice").await);
	let target = UserId(sc.bob_id);
	for round in 0..25 {
		// Two Owners: `a` removes bob while the administrator deletes `a`.
		let team = TeamId::generate();
		sqlx::query("INSERT INTO teams (id, name, slug, logo) VALUES ($1, $2, $2, '')")
			.bind(team.0)
			.bind(format!("dl{round}"))
			.execute(&db)
			.await
			.unwrap();
		let mut owners = Vec::new();
		for n in 0..2 {
			let id = UserId::generate();
			sqlx::query(
				"INSERT INTO users (id, name, email, password_hash) VALUES ($1, 'o', $2, 'x')",
			)
			.bind(id.0)
			.bind(format!("o{round}-{n}@example.com"))
			.execute(&db)
			.await
			.unwrap();
			sqlx::query(
				"INSERT INTO team_members (id, team_id, user_id, role_id) VALUES ($1, $2, $3, $4)",
			)
			.bind(TeamMemberId::generate().0)
			.bind(team.0)
			.bind(id.0)
			.bind(OWNER)
			.execute(&db)
			.await
			.unwrap();
			owners.push(id);
		}
		sqlx::query(
			"INSERT INTO team_members (id, team_id, user_id, role_id) VALUES ($1, $2, $3, $4)",
		)
		.bind(TeamMemberId::generate().0)
		.bind(team.0)
		.bind(target.0)
		.bind(MEMBER)
		.execute(&db)
		.await
		.unwrap();
		let a = owners[0];
		let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
		let (b1, b2) = (barrier.clone(), barrier);
		let (d1, d2) = (db.clone(), db.clone());
		let x = tokio::spawn(async move {
			b1.wait().await;
			core::remove(&d1, team, a, target).await
		});
		let y = tokio::spawn(async move {
			b2.wait().await;
			crate::admin::service::delete_user(&d2, admin, a).await
		});
		let (x, y) = (x.await.unwrap(), y.await.unwrap());
		assert!(x.is_ok(), "round {round}: remove failed: {x:?}");
		assert!(y.is_ok(), "round {round}: delete_user failed: {y:?}");
		// Put bob back for the next round's other team.
		sqlx::query("DELETE FROM team_members WHERE user_id = $1")
			.bind(target.0)
			.execute(&db)
			.await
			.unwrap();
	}
}

/// What the removal does after it commits fails: the member is out all the same, the events are
/// written and the answer is a 204.
#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_failed_prune_does_not_lose_the_audit_or_the_answer(db: PgPool) {
	let sc = scene(&db).await;
	sqlx::query("UPDATE team_members SET role_id = $3 WHERE team_id = $1 AND user_id = $2")
		.bind(sc.team)
		.bind(sc.bob_id)
		.bind(ADMIN)
		.execute(&db)
		.await
		.unwrap();
	let (s, _) = call(
		&sc.app,
		"POST",
		&format!("/api/v1/teams/{}/invites", sc.team),
		Some(&sc.bob),
		Some(json!({ "email": "erin@example.com", "role_id": MEMBER })),
	)
	.await;
	assert!(s.is_success());
	// The one thing that makes the prune fail: deleting that invite is refused.
	sqlx::query(
		"CREATE FUNCTION refuse_invite_delete() RETURNS trigger AS $$
		BEGIN RAISE EXCEPTION 'refused'; END $$ LANGUAGE plpgsql",
	)
	.execute(&db)
	.await
	.unwrap();
	sqlx::query(
		"CREATE TRIGGER refuse BEFORE DELETE ON team_invites
		FOR EACH ROW EXECUTE FUNCTION refuse_invite_delete()",
	)
	.execute(&db)
	.await
	.unwrap();
	assert_eq!(
		status(
			&sc.app,
			"DELETE",
			&member_url(sc.team, sc.bob_id),
			&sc.alice
		)
		.await,
		StatusCode::NO_CONTENT
	);
	assert!(!is_member(&db, sc.team, sc.bob_id).await);
	let actions: Vec<String> = sqlx::query_scalar(
		"SELECT action FROM audit_events WHERE team_id = $1 AND action IN ('member.remove', 'api_token.revoke')",
	)
	.bind(sc.team)
	.fetch_all(&db)
	.await
	.unwrap();
	assert!(actions.contains(&"member.remove".to_owned()), "{actions:?}");
	assert!(
		actions.contains(&"api_token.revoke".to_owned()),
		"{actions:?}"
	);
}

/// A custom role given the token permissions does not reach the tokens of a member who can do
/// more, as it does not remove them.
#[db_test(migrator = "crate::db::MIGRATOR")]
async fn token_permissions_do_not_reach_the_tokens_of_a_stronger_role(db: PgPool) {
	let sc = scene(&db).await;
	let app = &sc.app;
	crate::tests::team_role(&db, 901, sc.team, "Auditor").await;
	sqlx::query(
		"INSERT INTO role_permissions (role_id, permission_id)
		SELECT 901, id FROM permissions WHERE action = 'read' OR resource = 'api_token'",
	)
	.execute(&db)
	.await
	.unwrap();
	let carol = signup(app, "carol").await;
	join_by_invite(app, &sc.alice, sc.team, &carol, "carol@example.com", 901).await;
	let alice_id = user_id(&db, "alice").await;
	let owner_token = make(app, &sc.alice, sc.team, json!({ "name": "owner-ci" })).await;
	let id = owner_token["id"].as_i64().unwrap();

	let (s, body) = call(
		app,
		"GET",
		&tokens_url(sc.team, alice_id),
		Some(&carol),
		None,
	)
	.await;
	assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
	let (s, body) = call(
		app,
		"DELETE",
		&format!("{}/{id}", tokens_url(sc.team, alice_id)),
		Some(&carol),
		None,
	)
	.await;
	assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
	// The team-wide list leaves the Owner's tokens out and keeps a plain member's.
	let dan = signup(app, "dan").await;
	join_by_invite(app, &sc.alice, sc.team, &dan, "dan@example.com", MEMBER).await;
	make(app, &dan, sc.team, json!({ "name": "dan-ci" })).await;
	let dan_id = user_id(&db, "dan").await;
	let (s, list) = call(
		app,
		"GET",
		&format!("/api/v1/teams/{}/members", sc.team),
		Some(&carol),
		None,
	)
	.await;
	assert_eq!(s, StatusCode::OK, "{list}");
	let visible = crate::auth::tokens::service::list_of_members(
		&db,
		UserId(user_id(&db, "carol").await),
		TeamId(sc.team),
		None,
	)
	.await
	.unwrap();
	let owners: Vec<_> = visible.iter().map(|t| t.user_id.0).collect();
	assert!(!owners.contains(&alice_id), "{owners:?}");
	assert!(owners.contains(&dan_id), "{owners:?}");
	assert!(
		!owners.contains(&sc.bob_id),
		"a Developer outranks the Auditor: {owners:?}"
	);
}
