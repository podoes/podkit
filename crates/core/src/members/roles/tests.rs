//! Built-in and custom roles: what the built-in roles hold, making, editing and deleting a
//! team's own, and the rule that nobody gives more than they hold.
//! `cargo test -p podkit-core -- members::roles`

use std::collections::BTreeSet;
use std::fmt::Write;

use axum::Router;
use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::auth::permission::{Action, Resource, authorize, granted};
use crate::error::ServerError;
use crate::ids::{TeamId, UserId};
use crate::tests::{app, call, count, db_test, signup, user_id, user_with_team};

const OWNER: i64 = 1;
const MEMBER: i64 = 2;
const ADMIN: i64 = 3;
const DEVELOPER: i64 = 4;
const VIEWER: i64 = 5;

const START: &str = "<!-- matrix:start -->";
const END: &str = "<!-- matrix:end -->";

async fn held(db: &PgPool, role: i64) -> BTreeSet<String> {
	sqlx::query_scalar::<_, String>(
		"SELECT p.action || ' ' || p.resource FROM role_permissions rp
		JOIN permissions p ON p.id = rp.permission_id WHERE rp.role_id = $1",
	)
	.bind(role)
	.fetch_all(db)
	.await
	.unwrap()
	.into_iter()
	.collect()
}

fn grants(list: &[&str]) -> Value {
	Value::Array(
		list.iter()
			.map(|g| {
				let (action, resource) = g.split_once(' ').unwrap();
				json!({ "action": action, "resource": resource })
			})
			.collect(),
	)
}

fn role_path(team: i64) -> String {
	format!("/api/v1/teams/{team}/roles")
}

async fn make_role(
	app: &Router,
	token: &str,
	team: i64,
	name: &str,
	perms: &[&str],
) -> (StatusCode, Value) {
	call(
		app,
		"POST",
		&role_path(team),
		Some(token),
		Some(json!({ "name": name, "permissions": grants(perms) })),
	)
	.await
}

/// Registers `name` and adds them to `team` with `role`; returns their token.
async fn join(app: &Router, owner: &str, team: i64, name: &str, role: i64) -> String {
	let token = signup(app, name).await;
	let (s, body) = call(
		app,
		"POST",
		&format!("/api/v1/teams/{team}/members"),
		Some(owner),
		Some(json!({ "email": format!("{name}@example.com"), "role_id": role })),
	)
	.await;
	assert_eq!(s, StatusCode::OK, "{body}");
	token
}

async fn audit_count(db: &PgPool, action: &str) -> i64 {
	sqlx::query_scalar("SELECT COUNT(*) FROM audit_events WHERE action = $1")
		.bind(action)
		.fetch_one(db)
		.await
		.unwrap()
}

/// The role matrix as docs/roles.md shows it: a row per resource, a column per role, and in
/// a cell one letter per action (create, read, update, delete) or a dash.
async fn render_matrix(db: &PgPool) -> String {
	let roles = [
		("Owner", OWNER),
		("Admin", ADMIN),
		("Developer", DEVELOPER),
		("Member", MEMBER),
		("Viewer", VIEWER),
	];
	let mut sets = Vec::new();
	for (_, id) in roles {
		sets.push(held(db, id).await);
	}
	let mut out = String::from("| Resource |");
	for (name, _) in roles {
		let _ = write!(out, " {name} |");
	}
	out.push_str("\n| --- |");
	for _ in roles {
		out.push_str(" --- |");
	}
	out.push('\n');
	for resource in Resource::ALL {
		let _ = write!(out, "| {} |", resource.noun());
		for set in &sets {
			let cell: String = Action::ALL
				.into_iter()
				.zip(['C', 'R', 'U', 'D'])
				.map(|(a, letter)| {
					if set.contains(&format!("{} {}", a.as_str(), resource.as_str())) {
						letter
					} else {
						'-'
					}
				})
				.collect();
			let _ = write!(out, " `{cell}` |");
		}
		out.push('\n');
	}
	out
}

/// docs/roles.md carries the matrix this renders from the migrations. Run with
/// `UPDATE_ROLES_DOC=1` to rewrite it after a change.
#[db_test(migrator = "crate::db::MIGRATOR")]
async fn the_roles_doc_shows_the_matrix_of_the_database(db: PgPool) {
	let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/roles.md");
	let doc = std::fs::read_to_string(path).unwrap();
	let (head, rest) = doc.split_once(START).expect("start marker");
	let (_, tail) = rest.split_once(END).expect("end marker");
	let matrix = render_matrix(&db).await;
	if std::env::var_os("UPDATE_ROLES_DOC").is_some() {
		std::fs::write(path, format!("{head}{START}\n{matrix}{END}{tail}")).unwrap();
		return;
	}
	assert_eq!(
		rest.split_once(END).unwrap().0.trim(),
		matrix.trim(),
		"docs/roles.md is out of date: UPDATE_ROLES_DOC=1 cargo test -p podkit-core -- the_roles_doc"
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn built_in_roles_hold_what_the_docs_say(db: PgPool) {
	let owner = held(&db, OWNER).await;
	let admin = held(&db, ADMIN).await;
	let developer = held(&db, DEVELOPER).await;
	let member = held(&db, MEMBER).await;
	let viewer = held(&db, VIEWER).await;

	// Admin is Owner without the two permissions on a team's existence, and without the sight
	// of other members' API tokens, which is the Owner's alone.
	let missing: BTreeSet<_> = owner.difference(&admin).cloned().collect();
	assert_eq!(
		missing,
		BTreeSet::from([
			"create team".to_owned(),
			"delete api_token".to_owned(),
			"delete team".to_owned(),
			"read api_token".to_owned(),
		])
	);
	assert!(admin.is_subset(&owner));

	// Viewer is Member under another name.
	assert_eq!(viewer, member);
	assert_eq!(member.len(), 27);
	assert!(!member.contains("read audit"));

	// Developer reads what Member reads and deploys, but runs nothing of the team itself.
	assert!(member.is_subset(&developer));
	assert!(developer.is_subset(&admin));
	for yes in [
		"create application",
		"update env_var",
		"delete database",
		"create deployment",
		"create backup",
		"create terminal",
		"read server",
		"read registry",
	] {
		assert!(developer.contains(yes), "{yes}");
	}
	for no in [
		"create membership",
		"update membership",
		"delete membership",
		"create role",
		"update role",
		"delete role",
		"create server",
		"update server",
		"delete server",
		"update team",
		"delete team",
		"create ssh_key",
		"create registry",
		"update notification",
		"delete backup",
		"read audit",
	] {
		assert!(!developer.contains(no), "{no}");
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn an_admin_cannot_touch_an_owner_and_a_developer_manages_nothing(db: PgPool) {
	let app = app(db.clone()).await;
	let (alice, team) = user_with_team(&app, "alice").await;
	let admin = join(&app, &alice, team, "adam", ADMIN).await;
	join(&app, &alice, team, "dev", DEVELOPER).await;
	signup(&app, "carol").await;

	let adam = UserId(user_id(&db, "adam").await);
	let perms = granted(&db, adam, TeamId(team)).await.unwrap();
	assert!(perms.can(Action::Create, Resource::Role));
	assert!(!perms.can(Action::Delete, Resource::Team));

	// Changing the Owner's role, or making someone Owner, is more than an Admin holds.
	let alice_id = user_id(&db, "alice").await;
	let (s, body) = call(
		&app,
		"PATCH",
		&format!("/api/v1/teams/{team}/members/{alice_id}"),
		Some(&admin),
		Some(json!({ "role_id": MEMBER })),
	)
	.await;
	assert_eq!(s, StatusCode::BAD_REQUEST);
	assert_eq!(
		body["error"],
		"You can't change the role of someone who can do more than you."
	);
	let (s, _) = call(
		&app,
		"POST",
		&format!("/api/v1/teams/{team}/members"),
		Some(&admin),
		Some(json!({ "email": "carol@example.com", "role_id": OWNER })),
	)
	.await;
	assert_eq!(s, StatusCode::BAD_REQUEST);

	// A Developer manages neither members nor roles nor servers.
	let dev = UserId(user_id(&db, "dev").await);
	let perms = granted(&db, dev, TeamId(team)).await.unwrap();
	for (action, resource) in [
		(Action::Create, Resource::Membership),
		(Action::Create, Resource::Role),
		(Action::Update, Resource::Role),
		(Action::Create, Resource::Server),
		(Action::Update, Resource::Server),
		(Action::Update, Resource::Team),
	] {
		assert!(!perms.can(action, resource), "{action:?} {resource:?}");
	}
	assert!(perms.can(Action::Read, Resource::Server));
	assert!(perms.can(Action::Create, Resource::Deployment));
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_custom_role_is_made_assigned_and_followed_when_edited(db: PgPool) {
	let app = app(db.clone()).await;
	let (alice, team) = user_with_team(&app, "alice").await;

	let (s, made) = make_role(
		&app,
		&alice,
		team,
		"  QA  ",
		&["read project", "create deployment", "read project"],
	)
	.await;
	assert_eq!(s, StatusCode::CREATED, "{made}");
	assert_eq!(made["name"], "QA");
	assert_eq!(made["built_in"], false);
	assert_eq!(made["members"], 0);
	assert_eq!(
		made["permissions"],
		grants(&["read project", "create deployment"])
	);
	let qa = made["id"].as_i64().unwrap();

	// Through a member's role change and through an invite.
	join(&app, &alice, team, "bob", MEMBER).await;
	let bob = UserId(user_id(&db, "bob").await);
	let (s, _) = call(
		&app,
		"PATCH",
		&format!("/api/v1/teams/{team}/members/{bob}"),
		Some(&alice),
		Some(json!({ "role_id": qa })),
	)
	.await;
	assert_eq!(s, StatusCode::NO_CONTENT);
	let (s, invite) = call(
		&app,
		"POST",
		&format!("/api/v1/teams/{team}/invites"),
		Some(&alice),
		Some(json!({ "email": "newbie@example.com", "role_id": qa })),
	)
	.await;
	assert_eq!(s, StatusCode::CREATED, "{invite}");
	assert_eq!(invite["role_name"], "QA");

	let team_id = TeamId(team);
	authorize(&db, bob, team_id, Action::Create, Resource::Deployment)
		.await
		.unwrap();
	assert!(matches!(
		authorize(&db, bob, team_id, Action::Read, Resource::Server).await,
		Err(ServerError::Forbidden)
	));

	// Edited, the new permissions are in force for the next request, the old ones are gone.
	let (s, edited) = call(
		&app,
		"PUT",
		&format!("{}/{qa}", role_path(team)),
		Some(&alice),
		Some(json!({ "name": "Testers", "permissions": grants(&["read server", "read project"]) })),
	)
	.await;
	assert_eq!(s, StatusCode::OK, "{edited}");
	assert_eq!(edited["name"], "Testers");
	assert_eq!(edited["members"], 1);
	authorize(&db, bob, team_id, Action::Read, Resource::Server)
		.await
		.unwrap();
	assert!(matches!(
		authorize(&db, bob, team_id, Action::Create, Resource::Deployment).await,
		Err(ServerError::Forbidden)
	));

	let (_, list) = call(&app, "GET", &role_path(team), Some(&alice), None).await;
	let names: Vec<&str> = list
		.as_array()
		.unwrap()
		.iter()
		.map(|r| r["name"].as_str().unwrap())
		.collect();
	assert_eq!(
		names,
		["Owner", "Member", "Admin", "Developer", "Viewer", "Testers"]
	);
	assert_eq!(list[5]["members"], 1);
	assert_eq!(list[0]["built_in"], true);

	assert_eq!(audit_count(&db, "role.create").await, 1);
	assert_eq!(audit_count(&db, "role.update").await, 1);
	assert_eq!(audit_count(&db, "member.update").await, 1);
	assert_eq!(audit_count(&db, "invite.create").await, 1);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn nobody_grants_a_role_more_than_they_hold(db: PgPool) {
	let app = app(db.clone()).await;
	let (alice, team) = user_with_team(&app, "alice").await;
	let (_, keeper) = make_role(
		&app,
		&alice,
		team,
		"Keeper",
		&["read role", "create role", "update role", "read project"],
	)
	.await;
	let (_, strong) = make_role(
		&app,
		&alice,
		team,
		"Strong",
		&["delete project", "read project"],
	)
	.await;
	let keeper_id = keeper["id"].as_i64().unwrap();
	let strong_id = strong["id"].as_i64().unwrap();
	let bob = join(&app, &alice, team, "bob", keeper_id).await;

	let (s, body) = make_role(
		&app,
		&bob,
		team,
		"Sneaky",
		&["read project", "delete project", "delete team"],
	)
	.await;
	assert_eq!(s, StatusCode::FORBIDDEN);
	assert_eq!(
		body["error"],
		"You can't give a role permissions you don't hold yourself: delete project, delete team."
	);
	assert_eq!(count(&db, "roles").await, 7);

	let (s, ok) = make_role(&app, &bob, team, "Reader", &["read project"]).await;
	assert_eq!(s, StatusCode::CREATED, "{ok}");

	// Editing a role past one's own, or one that can already do more, is refused too.
	let (s, _) = call(
		&app,
		"PUT",
		&format!("{}/{}", role_path(team), ok["id"]),
		Some(&bob),
		Some(json!({ "name": "Reader", "permissions": grants(&["delete project"]) })),
	)
	.await;
	assert_eq!(s, StatusCode::FORBIDDEN);
	let (s, body) = call(
		&app,
		"PUT",
		&format!("{}/{strong_id}", role_path(team)),
		Some(&bob),
		Some(json!({ "name": "Strong", "permissions": grants(&["read project"]) })),
	)
	.await;
	assert_eq!(s, StatusCode::FORBIDDEN);
	assert_eq!(
		body["error"],
		"You can't change a role that can do more than yours."
	);
	assert_eq!(
		held(&db, strong_id).await,
		BTreeSet::from(["delete project".to_owned(), "read project".to_owned()])
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn built_in_roles_cannot_be_changed_or_deleted(db: PgPool) {
	let app = app(db.clone()).await;
	let (alice, team) = user_with_team(&app, "alice").await;
	let before = held(&db, ADMIN).await;
	for id in [OWNER, MEMBER, ADMIN, DEVELOPER, VIEWER] {
		let (s, body) = call(
			&app,
			"PUT",
			&format!("{}/{id}", role_path(team)),
			Some(&alice),
			Some(json!({ "name": "Anything", "permissions": grants(&["read project"]) })),
		)
		.await;
		assert_eq!(s, StatusCode::CONFLICT, "{id}");
		assert_eq!(body["error"], "Built-in roles can't be changed or deleted.");
		let (s, _) = call(
			&app,
			"DELETE",
			&format!("{}/{id}", role_path(team)),
			Some(&alice),
			None,
		)
		.await;
		assert_eq!(s, StatusCode::CONFLICT, "{id}");
	}
	assert_eq!(held(&db, ADMIN).await, before);
	assert_eq!(count(&db, "roles").await, 5);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_role_in_use_is_not_deleted(db: PgPool) {
	let app = app(db.clone()).await;
	let (alice, team) = user_with_team(&app, "alice").await;
	let (_, made) = make_role(&app, &alice, team, "Temp", &["read project"]).await;
	let temp = made["id"].as_i64().unwrap();
	let url = format!("{}/{temp}", role_path(team));
	join(&app, &alice, team, "bob", temp).await;
	join(&app, &alice, team, "carol", temp).await;

	let (s, body) = call(&app, "DELETE", &url, Some(&alice), None).await;
	assert_eq!(s, StatusCode::CONFLICT);
	assert_eq!(
		body["error"],
		"2 members hold this role. Give them another role first."
	);

	for who in ["bob", "carol"] {
		let id = user_id(&db, who).await;
		let (s, _) = call(
			&app,
			"PATCH",
			&format!("/api/v1/teams/{team}/members/{id}"),
			Some(&alice),
			Some(json!({ "role_id": MEMBER })),
		)
		.await;
		assert_eq!(s, StatusCode::NO_CONTENT);
	}

	// An open invite holds the role too.
	let (s, _) = call(
		&app,
		"POST",
		&format!("/api/v1/teams/{team}/invites"),
		Some(&alice),
		Some(json!({ "email": "newbie@example.com", "role_id": temp })),
	)
	.await;
	assert_eq!(s, StatusCode::CREATED);
	let (s, body) = call(&app, "DELETE", &url, Some(&alice), None).await;
	assert_eq!(s, StatusCode::CONFLICT);
	assert_eq!(
		body["error"],
		"1 open invite(s) use this role. Revoke them first."
	);
	crate::tests::execute(&db, "DELETE FROM team_invites").await;

	let (s, _) = call(&app, "DELETE", &url, Some(&alice), None).await;
	assert_eq!(s, StatusCode::NO_CONTENT);
	assert_eq!(count(&db, "roles").await, 5);
	assert_eq!(audit_count(&db, "role.delete").await, 1);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn names_are_trimmed_short_and_unique_per_team(db: PgPool) {
	let app = app(db.clone()).await;
	let (alice, team) = user_with_team(&app, "alice").await;
	let (zed, other) = user_with_team(&app, "zed").await;
	let read = ["read project"];

	for bad in ["", "   ", &"x".repeat(31)] {
		let (s, body) = make_role(&app, &alice, team, bad, &read).await;
		assert_eq!(s, StatusCode::BAD_REQUEST, "{bad:?}");
		assert_eq!(body["error"], "A role's name is 1 to 30 characters.");
	}
	let (s, _) = make_role(&app, &alice, team, &"x".repeat(30), &read).await;
	assert_eq!(s, StatusCode::CREATED);

	let (s, _) = make_role(&app, &alice, team, "QA", &read).await;
	assert_eq!(s, StatusCode::CREATED);
	let (s, body) = make_role(&app, &alice, team, " qa ", &read).await;
	assert_eq!(s, StatusCode::CONFLICT);
	assert_eq!(body["error"], "This team already has a role called qa.");
	for builtin in ["Owner", "admin", "DEVELOPER", "viewer", "Member"] {
		let (s, _) = make_role(&app, &alice, team, builtin, &read).await;
		assert_eq!(s, StatusCode::CONFLICT, "{builtin}");
	}
	// Another team may use the same name.
	let (s, _) = make_role(&app, &zed, other, "QA", &read).await;
	assert_eq!(s, StatusCode::CREATED);

	// Renaming onto a taken name fails, and keeping one's own name is fine.
	let (_, second) = make_role(&app, &alice, team, "Second", &read).await;
	let url = format!("{}/{}", role_path(team), second["id"]);
	let (s, _) = call(
		&app,
		"PUT",
		&url,
		Some(&alice),
		Some(json!({ "name": "qa", "permissions": grants(&read) })),
	)
	.await;
	assert_eq!(s, StatusCode::CONFLICT);
	let (s, _) = call(
		&app,
		"PUT",
		&url,
		Some(&alice),
		Some(json!({ "name": "Second", "permissions": grants(&read) })),
	)
	.await;
	assert_eq!(s, StatusCode::OK);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn permissions_are_known_not_empty_and_never_create_team(db: PgPool) {
	let app = app(db.clone()).await;
	let (alice, team) = user_with_team(&app, "alice").await;

	let (s, list) = call(&app, "GET", "/api/v1/permissions", Some(&alice), None).await;
	assert_eq!(s, StatusCode::OK);
	let list = list.as_array().unwrap();
	assert_eq!(list.len(), 106);
	assert!(
		!list
			.iter()
			.any(|p| p["action"] == "create" && p["resource"] == "team")
	);
	assert!(
		list.contains(&json!({ "action": "read", "resource": "server", "label": "View servers" }))
	);
	assert!(list.contains(
		&json!({ "action": "delete", "resource": "team", "label": "Delete team settings" })
	));
	let (s, _) = call(&app, "GET", "/api/v1/permissions", None, None).await;
	assert_eq!(s, StatusCode::BAD_REQUEST);

	// Even the Owner, who holds it, cannot put create team in a role.
	let (s, body) = make_role(&app, &alice, team, "Maker", &["create team"]).await;
	assert_eq!(s, StatusCode::BAD_REQUEST);
	assert_eq!(
		body["error"],
		"A role can't include create team: only the instance administrator creates teams."
	);
	let (s, body) = make_role(&app, &alice, team, "Odd", &["fly server"]).await;
	assert_eq!(s, StatusCode::BAD_REQUEST);
	assert_eq!(body["error"], "No such permission: fly server.");
	let (s, body) = make_role(&app, &alice, team, "Empty", &[]).await;
	assert_eq!(s, StatusCode::BAD_REQUEST);
	assert_eq!(body["error"], "Pick at least one permission.");
	assert_eq!(count(&db, "roles").await, 5);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn one_teams_roles_are_not_seen_or_used_by_another(db: PgPool) {
	let app = app(db.clone()).await;
	let (alice, team_a) = user_with_team(&app, "alice").await;
	let (zed, team_b) = user_with_team(&app, "zed").await;
	let (_, made) = make_role(&app, &alice, team_a, "Secret", &["read project"]).await;
	let secret = made["id"].as_i64().unwrap();

	// Team B's owner sees only built-in roles, and A's role is not there to edit or delete,
	// through B's own address or A's.
	let (_, list) = call(&app, "GET", &role_path(team_b), Some(&zed), None).await;
	assert_eq!(list.as_array().unwrap().len(), 5);
	for (method, team) in [
		("PUT", team_b),
		("DELETE", team_b),
		("PUT", team_a),
		("DELETE", team_a),
	] {
		let (s, _) = call(
			&app,
			method,
			&format!("{}/{secret}", role_path(team)),
			Some(&zed),
			Some(json!({ "name": "Mine", "permissions": grants(&["read project"]) })),
		)
		.await;
		assert_eq!(s, StatusCode::NOT_FOUND, "{method} team {team}");
	}
	let (s, _) = call(&app, "GET", &role_path(team_a), Some(&zed), None).await;
	assert_eq!(s, StatusCode::NOT_FOUND);

	// Team A's owner cannot reach team B's role through A either, and B cannot hand out A's.
	let (_, theirs) = make_role(&app, &zed, team_b, "Theirs", &["read project"]).await;
	let (s, _) = call(
		&app,
		"DELETE",
		&format!("{}/{}", role_path(team_a), theirs["id"]),
		Some(&alice),
		None,
	)
	.await;
	assert_eq!(s, StatusCode::NOT_FOUND);
	signup(&app, "carol").await;
	let (s, _) = call(
		&app,
		"POST",
		&format!("/api/v1/teams/{team_b}/members"),
		Some(&zed),
		Some(json!({ "email": "carol@example.com", "role_id": secret })),
	)
	.await;
	assert_eq!(s, StatusCode::BAD_REQUEST);
	assert_eq!(count(&db, "team_members").await, 2);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn managing_roles_needs_the_permission(db: PgPool) {
	let app = app(db.clone()).await;
	let (alice, team) = user_with_team(&app, "alice").await;
	let (_, made) = make_role(&app, &alice, team, "Temp", &["read project"]).await;
	let temp = made["id"].as_i64().unwrap();
	let viewer = join(&app, &alice, team, "vera", VIEWER).await;

	// A viewer reads the list and nothing more.
	let (s, _) = call(&app, "GET", &role_path(team), Some(&viewer), None).await;
	assert_eq!(s, StatusCode::OK);
	let (s, _) = make_role(&app, &viewer, team, "Mine", &["read project"]).await;
	assert_eq!(s, StatusCode::FORBIDDEN);
	let url = format!("{}/{temp}", role_path(team));
	let (s, _) = call(
		&app,
		"PUT",
		&url,
		Some(&viewer),
		Some(json!({ "name": "Mine", "permissions": grants(&["read project"]) })),
	)
	.await;
	assert_eq!(s, StatusCode::FORBIDDEN);
	let (s, _) = call(&app, "DELETE", &url, Some(&viewer), None).await;
	assert_eq!(s, StatusCode::FORBIDDEN);
	assert_eq!(
		audit_count(&db, "role.update").await + audit_count(&db, "role.delete").await,
		0
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_role_that_does_more_than_yours_is_not_deleted_by_you(db: PgPool) {
	let app = app(db.clone()).await;
	let (alice, team) = user_with_team(&app, "alice").await;
	let (_, keeper) = make_role(
		&app,
		&alice,
		team,
		"Keeper",
		&["read role", "delete role", "read project"],
	)
	.await;
	let (_, strong) = make_role(&app, &alice, team, "Strong", &["delete project"]).await;
	let bob = join(&app, &alice, team, "bob", keeper["id"].as_i64().unwrap()).await;

	let url = format!("{}/{}", role_path(team), strong["id"]);
	let (s, body) = call(&app, "DELETE", &url, Some(&bob), None).await;
	assert_eq!(s, StatusCode::FORBIDDEN);
	assert_eq!(
		body["error"],
		"You can't delete a role that can do more than yours."
	);
	let (s, _) = call(&app, "DELETE", &url, Some(&alice), None).await;
	assert_eq!(s, StatusCode::NO_CONTENT);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn the_only_owner_cannot_demote_themselves_but_one_of_two_can(db: PgPool) {
	let app = app(db.clone()).await;
	let (alice, team) = user_with_team(&app, "alice").await;
	let alice_id = user_id(&db, "alice").await;
	let url = format!("/api/v1/teams/{team}/members/{alice_id}");

	let (s, body) = call(
		&app,
		"PATCH",
		&url,
		Some(&alice),
		Some(json!({ "role_id": MEMBER })),
	)
	.await;
	assert_eq!(s, StatusCode::BAD_REQUEST);
	assert_eq!(
		body["error"],
		"The team's only Owner can't be given another role. Make someone else Owner first."
	);
	assert_eq!(crate::tests::member_role(&db, team, "alice").await, OWNER);

	join(&app, &alice, team, "bob", OWNER).await;
	let (s, _) = call(
		&app,
		"PATCH",
		&url,
		Some(&alice),
		Some(json!({ "role_id": MEMBER })),
	)
	.await;
	assert_eq!(s, StatusCode::NO_CONTENT);
	assert_eq!(crate::tests::member_role(&db, team, "alice").await, MEMBER);
}
