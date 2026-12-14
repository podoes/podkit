//! The address the local server is reached at from outside: what it accepts, that a refusal
//! changes nothing, what it names in the generated hostnames, who may set it.

use axum::http::StatusCode;
use serde_json::json;
use sqlx::PgPool;

use super::service::set_local_address;
use crate::applications::public_hostname;
use crate::error::ServerError;
use crate::ids::{ServerId, TeamId, UserId};
use crate::tests::{call, seed_key, server_id, state, user_id, user_with_team};

async fn hostname(db: &PgPool, id: ServerId) -> String {
	sqlx::query_scalar("SELECT hostname FROM servers WHERE id = $1")
		.bind(id)
		.fetch_one(db)
		.await
		.unwrap()
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn address_is_trimmed_audited_validated_and_names_the_generated_hostnames(db: PgPool) {
	let s = state(db.clone());
	let app = crate::routes::routes(s.clone()).await.unwrap();
	let (_, team) = user_with_team(&app, "alice").await;
	let (user, team, local) = (
		UserId(user_id(&db, "alice").await),
		TeamId(team),
		ServerId(server_id(&db, team).await),
	);
	assert_eq!(hostname(&db, local).await, "localhost");

	let set = set_local_address(&s, user, team, local, " 203.0.113.7 ")
		.await
		.unwrap();
	assert_eq!(set.hostname, "203.0.113.7");
	assert_eq!(hostname(&db, local).await, "203.0.113.7");
	assert_eq!(
		public_hostname("shop", &set),
		"shop.203-0-113-7.sslip.io",
		"the generated name now names the address, not loopback"
	);
	// A private address is an address: a home server is reached at one.
	set_local_address(&s, user, team, local, "192.168.1.40")
		.await
		.unwrap();
	// Saving what is already there is not a change.
	set_local_address(&s, user, team, local, "192.168.1.40")
		.await
		.unwrap();

	for bad in [
		"::1",
		"2001:db8::1",
		"127.0.0.1",
		"0.0.0.0",
		"224.0.0.1",
		"255.255.255.255",
		"app.example.com",
		"1.2.3",
		"203.0.113.7/24",
	] {
		assert!(
			matches!(
				set_local_address(&s, user, team, local, bad).await,
				Err(ServerError::Validation(_))
			),
			"{bad}"
		);
	}
	assert_eq!(
		hostname(&db, local).await,
		"192.168.1.40",
		"a refusal changes nothing"
	);

	let cleared = set_local_address(&s, user, team, local, "").await.unwrap();
	assert_eq!(cleared.hostname, "localhost");
	assert_eq!(public_hostname("shop", &cleared), "shop.127-0-0-1.sslip.io");

	let audited: Vec<(String, String)> = sqlx::query_as(
		"SELECT diff ->> 'from', diff ->> 'to' FROM audit_events
		WHERE action = 'server.address' AND target_id = $1 ORDER BY id",
	)
	.bind(local)
	.fetch_all(&db)
	.await
	.unwrap();
	assert_eq!(
		audited,
		[
			("localhost".to_owned(), "203.0.113.7".to_owned()),
			("203.0.113.7".to_owned(), "192.168.1.40".to_owned()),
			("192.168.1.40".to_owned(), "localhost".to_owned()),
		],
		"three changes, no repeat and no refusal"
	);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn address_belongs_to_the_local_server_of_the_team_whose_member_may_update_servers(
	db: PgPool,
) {
	let s = state(db.clone());
	let app = crate::routes::routes(s.clone()).await.unwrap();
	let (token, team) = user_with_team(&app, "alice").await;
	let (user, team_id, local) = (
		UserId(user_id(&db, "alice").await),
		TeamId(team),
		ServerId(server_id(&db, team).await),
	);

	// A remote server's address is its hostname: refused, and untouched.
	let key = seed_key(&db, team, "remote key").await;
	let remote = ServerId(crypto::generate_id());
	sqlx::query(
		"INSERT INTO servers (id, team_id, name, hostname, ssh_user, ssh_key_id, podman_socket_path,
			is_local, status)
		VALUES ($1, $2, 'remote', '198.51.100.9', 'root', $3, '/run/podman.sock', FALSE, 'active')",
	)
	.bind(remote)
	.bind(team)
	.bind(key)
	.execute(&db)
	.await
	.unwrap();
	let refused = set_local_address(&s, user, team_id, remote, "203.0.113.7").await;
	assert!(
		matches!(&refused, Err(ServerError::Validation(m)) if m.contains("Only the local server")),
		"{refused:?}"
	);
	assert_eq!(hostname(&db, remote).await, "198.51.100.9");

	// Another team's member does not see the server; a member who may not update servers
	// is refused.
	let (_, bob_team) = user_with_team(&app, "bob").await;
	let bob = UserId(user_id(&db, "bob").await);
	let theirs = set_local_address(&s, bob, team_id, local, "203.0.113.7").await;
	assert!(matches!(theirs, Err(ServerError::NotFound)), "{theirs:?}");
	let reader = UserId(crypto::generate_id());
	sqlx::query(
		"INSERT INTO users (id, name, email, password_hash) VALUES ($1, 'rita', 'rita@example.com', 'x')",
	)
	.bind(reader)
	.execute(&db)
	.await
	.unwrap();
	crate::tests::join_as_project_reader(&db, team, reader.0, crypto::generate_id()).await;
	let forbidden = set_local_address(&s, reader, team_id, local, "203.0.113.7").await;
	assert!(
		matches!(forbidden, Err(ServerError::Forbidden)),
		"{forbidden:?}"
	);
	let _ = bob_team;
	assert_eq!(hostname(&db, local).await, "localhost");

	// The API route says the same things, with the server in the answer.
	let path = format!("/api/v1/teams/{team}/servers/{}/address", local.0);
	let (status, body) = call(
		&app,
		"PUT",
		&path,
		Some(&token),
		Some(json!({ "address": "203.0.113.7" })),
	)
	.await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(body["hostname"], "203.0.113.7");
	assert_eq!(body["is_local"], true);
	let (status, body) = call(
		&app,
		"PUT",
		&path,
		Some(&token),
		Some(json!({ "address": "127.0.0.1" })),
	)
	.await;
	assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
	assert_eq!(hostname(&db, local).await, "203.0.113.7");
	let (status, body) = call(
		&app,
		"PUT",
		&format!("/api/v1/teams/{team}/servers/{}/address", remote.0),
		Some(&token),
		Some(json!({ "address": "203.0.113.7" })),
	)
	.await;
	assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}
