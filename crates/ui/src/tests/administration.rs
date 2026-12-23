//! Settings → Administration: who sees it, what its pages list, and the typed confirmation in
//! front of each action. The rules themselves are tested with the service, in
//! `podkit_core::admin`. `cargo test -p podkit-ui -- administration`.

use axum::http::StatusCode;
use serde_json::json;

use crate::testing::{
	assert_contains, assert_not_contains, get_html, page_main, post_signals, ui_session,
};
use crate::tests::{PgPool, app, db_test, execute};

const PASSWORD: &str = "correct horse battery";

fn at(team: i64, rest: &str) -> String {
	format!("/teams/{team}/settings/administration{rest}")
}

async fn scalar<T>(db: &PgPool, sql: &str) -> T
where
	T: for<'r> sqlx::Decode<'r, sqlx::Postgres> + sqlx::Type<sqlx::Postgres> + Send + Unpin,
{
	sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_owned()))
		.fetch_one(db)
		.await
		.unwrap()
}

async fn user_id(db: &PgPool, name: &str) -> i64 {
	scalar(db, &format!("SELECT id FROM users WHERE name = '{name}'")).await
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn only_the_administrator_has_the_menu_entry_and_the_pages(db: PgPool) {
	let app = app(db.clone()).await;
	let (alice, alice_team) = ui_session(&app, "alice").await;
	let (bob, bob_team) = ui_session(&app, "bob").await;
	let (alice_id, bob_id) = (user_id(&db, "alice").await, user_id(&db, "bob").await);

	// The menu: a link for the administrator, none for anyone else.
	let (_, _, settings) =
		get_html(&app, &format!("/teams/{alice_team}/settings"), Some(&alice)).await;
	assert_contains(&settings, &format!("href=\"{}\"", at(alice_team, "")));
	let (_, _, settings) = get_html(&app, &format!("/teams/{bob_team}/settings"), Some(&bob)).await;
	assert_not_contains(&settings, "settings/administration");

	// The pages: lists, details, for the administrator.
	for (path, needle) in [
		(at(alice_team, ""), "bob@example.com"),
		(
			at(alice_team, &format!("/users/{bob_id}")),
			"Two-step verification",
		),
		(at(alice_team, "/teams"), "bob"),
		(at(alice_team, &format!("/teams/{bob_team}")), "Suspend"),
	] {
		let (s, _, body) = get_html(&app, &path, Some(&alice)).await;
		assert_eq!(s, StatusCode::OK, "{path}");
		assert_contains(page_main(&body), needle);
	}
	// Search narrows the list.
	let (_, _, body) = get_html(&app, &at(alice_team, "?q=BOB"), Some(&alice)).await;
	assert_contains(page_main(&body), "bob@example.com");
	assert_not_contains(page_main(&body), "alice@example.com");

	// Everyone else gets the page that says there is nothing here, on every page.
	for path in [
		at(bob_team, ""),
		at(bob_team, &format!("/users/{alice_id}")),
		at(bob_team, "/teams"),
		at(bob_team, &format!("/teams/{alice_team}")),
	] {
		let (s, _, body) = get_html(&app, &path, Some(&bob)).await;
		assert_eq!(s, StatusCode::NOT_FOUND, "{path}");
		assert_not_contains(&body, "alice@example.com");
	}
	// And the actions do nothing for them.
	for (path, signals) in [
		(
			at(bob_team, &format!("/users/{alice_id}/suspend")),
			json!({ "confirm": "alice@example.com" }),
		),
		(
			at(bob_team, &format!("/users/{alice_id}/reset-second-factor")),
			json!({ "confirm": "alice@example.com" }),
		),
		(
			at(bob_team, &format!("/users/{alice_id}/delete")),
			json!({ "confirm": "alice@example.com" }),
		),
		(
			at(bob_team, &format!("/teams/{alice_team}/suspend")),
			json!({ "confirm": "alice" }),
		),
		(
			at(bob_team, &format!("/teams/{alice_team}/delete")),
			json!({ "confirm": "alice" }),
		),
		(
			at(bob_team, &format!("/users/{bob_id}/transfer")),
			json!({ "confirm": "bob@example.com", "password": PASSWORD }),
		),
	] {
		let (_, _, body) = post_signals(&app, &path, Some(&bob), &signals).await;
		assert_not_contains(&body, "window.location.assign");
	}
	assert_eq!(
		scalar::<i64>(
			&db,
			"SELECT COUNT(*) FROM users WHERE suspended_at IS NOT NULL"
		)
		.await,
		0
	);
	assert_eq!(
		scalar::<i64>(
			&db,
			"SELECT COUNT(*) FROM teams WHERE suspended_at IS NOT NULL"
		)
		.await,
		0
	);
	assert_eq!(scalar::<i64>(&db, "SELECT COUNT(*) FROM users").await, 2);
	assert_eq!(
		scalar::<String>(&db, "SELECT name FROM users WHERE instance_admin").await,
		"alice"
	);
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn each_action_needs_the_name_typed_and_then_does_its_work(db: PgPool) {
	let app = app(db.clone()).await;
	let (alice, alice_team) = ui_session(&app, "alice").await;
	let (_, bob_team) = ui_session(&app, "bob").await;
	let (_, carol_team) = ui_session(&app, "carol").await;
	let (bob_id, carol_id) = (user_id(&db, "bob").await, user_id(&db, "carol").await);
	let suspended = |name: &'static str| {
		let db = db.clone();
		async move {
			scalar::<bool>(
				&db,
				&format!("SELECT suspended_at IS NOT NULL FROM users WHERE name = '{name}'"),
			)
			.await
		}
	};

	// The wrong text, or none: refused, nothing happens.
	for typed in ["", "bob", "BOB@EXAMPLE.COM", "bob@example.com "] {
		let (_, _, body) = post_signals(
			&app,
			&at(alice_team, &format!("/users/{bob_id}/suspend")),
			Some(&alice),
			&json!({ "confirm": typed }),
		)
		.await;
		if typed.trim() == "bob@example.com" {
			assert_contains(&body, "window.location.assign");
			assert!(suspended("bob").await);
			post_signals(
				&app,
				&at(alice_team, &format!("/users/{bob_id}/unsuspend")),
				Some(&alice),
				&json!({}),
			)
			.await;
		} else {
			assert_contains(&body, "Type bob@example.com to confirm.");
			assert!(!suspended("bob").await, "{typed:?}");
		}
	}
	// The dialog on the detail page asks for exactly that text.
	let (_, _, page) = get_html(
		&app,
		&at(alice_team, &format!("/users/{bob_id}")),
		Some(&alice),
	)
	.await;
	assert_contains(&page, "bob@example.com");
	assert_contains(&page, "suspend-user");
	assert_contains(&page, "transfer-admin");

	// Second factors: offered only to an account that has one.
	assert_not_contains(&page, "reset-second-factor");
	execute(
		&db,
		"INSERT INTO passkeys (id, user_id, name, credential_id, credential)
		SELECT 1, id, 'laptop', '\\x01'::bytea, '{}'::jsonb FROM users WHERE name = 'bob'",
	)
	.await;
	let detail = at(alice_team, &format!("/users/{bob_id}"));
	let (_, _, page) = get_html(&app, &detail, Some(&alice)).await;
	assert_contains(page_main(&page), "Remove second factors");
	let (_, _, body) = post_signals(
		&app,
		&format!("{detail}/reset-second-factor"),
		Some(&alice),
		&json!({ "confirm": "bob@example.com" }),
	)
	.await;
	assert_contains(&body, "window.location.assign");
	assert_eq!(scalar::<i64>(&db, "SELECT COUNT(*) FROM passkeys").await, 0);

	// Suspend, then lift.
	let (_, _, body) = post_signals(
		&app,
		&at(alice_team, &format!("/users/{bob_id}/suspend")),
		Some(&alice),
		&json!({ "confirm": "bob@example.com" }),
	)
	.await;
	assert_contains(&body, "window.location.assign");
	assert!(suspended("bob").await);
	let (_, _, page) = get_html(
		&app,
		&at(alice_team, &format!("/users/{bob_id}")),
		Some(&alice),
	)
	.await;
	assert_contains(page_main(&page), "Suspended");
	assert_contains(page_main(&page), "Lift suspension");
	post_signals(
		&app,
		&at(alice_team, &format!("/users/{bob_id}/unsuspend")),
		Some(&alice),
		&json!({}),
	)
	.await;
	assert!(!suspended("bob").await);

	// A team: suspend (typed slug), then it shows, then lift.
	let (_, _, body) = post_signals(
		&app,
		&at(alice_team, &format!("/teams/{bob_team}/suspend")),
		Some(&alice),
		&json!({ "confirm": "nope", "stop": false }),
	)
	.await;
	assert_contains(&body, "Type bob to confirm.");
	post_signals(
		&app,
		&at(alice_team, &format!("/teams/{bob_team}/suspend")),
		Some(&alice),
		&json!({ "confirm": "bob", "stop": false }),
	)
	.await;
	assert!(
		scalar::<bool>(
			&db,
			&format!("SELECT suspended_at IS NOT NULL FROM teams WHERE id = {bob_team}")
		)
		.await
	);
	let (_, _, list) = get_html(&app, &at(alice_team, "/teams"), Some(&alice)).await;
	assert_contains(page_main(&list), "Suspended");
	post_signals(
		&app,
		&at(alice_team, &format!("/teams/{bob_team}/unsuspend")),
		Some(&alice),
		&json!({}),
	)
	.await;
	assert!(
		!scalar::<bool>(
			&db,
			&format!("SELECT suspended_at IS NOT NULL FROM teams WHERE id = {bob_team}")
		)
		.await
	);

	// Deleting a person who is the only Owner of a team is refused with the team's name; the
	// team goes first, then the person.
	let (_, _, body) = post_signals(
		&app,
		&at(alice_team, &format!("/users/{carol_id}/delete")),
		Some(&alice),
		&json!({ "confirm": "carol@example.com" }),
	)
	.await;
	assert_contains(&body, "only Owner of carol");
	assert_eq!(scalar::<i64>(&db, "SELECT COUNT(*) FROM users").await, 3);
	let (_, _, body) = post_signals(
		&app,
		&at(alice_team, &format!("/teams/{carol_team}/delete")),
		Some(&alice),
		&json!({ "confirm": "carol" }),
	)
	.await;
	assert_contains(&body, "window.location.assign");
	let (_, _, body) = post_signals(
		&app,
		&at(alice_team, &format!("/users/{carol_id}/delete")),
		Some(&alice),
		&json!({ "confirm": "carol@example.com" }),
	)
	.await;
	assert_contains(&body, "window.location.assign");
	assert_eq!(scalar::<i64>(&db, "SELECT COUNT(*) FROM users").await, 2);

	// The role: the password is asked for, whatever the typed text.
	let path = at(alice_team, &format!("/users/{bob_id}/transfer"));
	let (_, _, body) = post_signals(
		&app,
		&path,
		Some(&alice),
		&json!({ "confirm": "bob@example.com", "password": "wrong wrong wrong" }),
	)
	.await;
	assert_contains(&body, "not right");
	assert_eq!(
		scalar::<String>(&db, "SELECT name FROM users WHERE instance_admin").await,
		"alice"
	);
	let (_, _, body) = post_signals(
		&app,
		&path,
		Some(&alice),
		&json!({ "confirm": "bob@example.com", "password": PASSWORD }),
	)
	.await;
	assert_contains(&body, "window.location.assign");
	assert_eq!(
		scalar::<String>(&db, "SELECT name FROM users WHERE instance_admin").await,
		"bob"
	);
	// Alice lost the menu and the pages at once, with the same session.
	let (s, _, _) = get_html(&app, &at(alice_team, ""), Some(&alice)).await;
	assert_eq!(s, StatusCode::NOT_FOUND);
	let (_, _, settings) =
		get_html(&app, &format!("/teams/{alice_team}/settings"), Some(&alice)).await;
	assert_not_contains(&settings, "settings/administration");
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn the_pages_show_no_secret(db: PgPool) {
	let app = app(db.clone()).await;
	let (alice, alice_team) = ui_session(&app, "alice").await;
	let (_, bob_team) = ui_session(&app, "bob").await;
	let bob_id = user_id(&db, "bob").await;
	let hash: String = scalar(&db, "SELECT password_hash FROM users WHERE name = 'bob'").await;
	for path in [
		at(alice_team, ""),
		at(alice_team, &format!("/users/{bob_id}")),
		at(alice_team, "/teams"),
		at(alice_team, &format!("/teams/{bob_team}")),
	] {
		let (_, _, body) = get_html(&app, &path, Some(&alice)).await;
		for needle in [
			hash.as_str(),
			"$argon2",
			"password_hash",
			"secret",
			"token_hash",
		] {
			assert_not_contains(page_main(&body), needle);
		}
	}
}

#[db_test(migrator = "podkit_core::db::MIGRATOR")]
async fn the_team_page_says_what_stops_its_deletion(db: PgPool) {
	let app = app(db.clone()).await;
	let (alice, alice_team) = ui_session(&app, "alice").await;
	let (_, bob_team) = ui_session(&app, "bob").await;
	let path = at(alice_team, &format!("/teams/{bob_team}"));

	let (_, _, body) = get_html(&app, &path, Some(&alice)).await;
	assert_contains(&body, "Its members, settings and audit log go.");
	assert_not_contains(&body, "cannot be deleted yet");

	let server = 8002_i64;
	sqlx::query(
		"INSERT INTO servers (id, team_id, name, hostname, podman_socket_path, is_local, status)
		VALUES ($1, $2, 'edge', 'edge.example.com', '/run/podman.sock', TRUE, 'ready')",
	)
	.bind(server)
	.bind(bob_team)
	.execute(&db)
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO model_files (id, team_id, server_id, repo, revision, selection, total_bytes, status, volume_name)
		VALUES (8003, $1, $2, 'org/model', 'main', '[]', 10, 'ready', 'weights-8003')",
	)
	.bind(bob_team)
	.bind(server)
	.execute(&db)
	.await
	.unwrap();
	let (_, _, body) = get_html(&app, &path, Some(&alice)).await;
	assert_contains(&body, "It cannot be deleted yet.");
	assert_contains(&body, "1 model file");
	assert_not_contains(&body, "Its members, settings and audit log go.");
}
