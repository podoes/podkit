//! A host and a wildcard that cover each other are refused when two teams hold them on the same
//! host, in both orders, and left alone for one team or for hosts that are apart.

use axum::Router;
use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::error::ServerError;
use crate::ids::{ApplicationId, ProjectId, TeamId, UserId};
use crate::previews::service::{self, SettingsInput};
use crate::state::AppState;
use crate::tests::{call, server_id, state, user_with_team};

struct Team {
	token: String,
	id: i64,
	project: i64,
}

impl Team {
	async fn new(app: &Router, name: &str) -> Self {
		let (token, id) = user_with_team(app, name).await;
		let (status, project) = call(
			app,
			"POST",
			&format!("/api/v1/teams/{id}/projects"),
			Some(&token),
			Some(json!({ "name": name, "slug": name })),
		)
		.await;
		assert!(status.is_success(), "{project}");
		Self {
			token,
			id,
			project: project["id"].as_i64().unwrap(),
		}
	}

	async fn call(
		&self,
		app: &Router,
		method: &str,
		path: &str,
		body: Value,
	) -> (StatusCode, Value) {
		call(
			app,
			method,
			&format!("/api/v1/teams/{}{path}", self.id),
			Some(&self.token),
			Some(body),
		)
		.await
	}

	async fn application(&self, app: &Router, server: i64, slug: &str) -> i64 {
		let (status, body) = self
			.call(
				app,
				"POST",
				&format!("/projects/{}/applications", self.project),
				json!({
					"name": slug, "slug": slug, "server_id": server,
					"repo_url": "https://github.com/acme/shop", "git_ref": "main",
					"container_port": 3000,
				}),
			)
			.await;
		assert!(status.is_success(), "{body}");
		body["id"].as_i64().unwrap()
	}

	async fn provider(&self, app: &Router, zone: &str) -> i64 {
		let (status, body) = self
			.call(
				app,
				"POST",
				"/dns-providers",
				json!({
					"name": "hook", "zones": [zone],
					"config": { "kind": "webhook", "url": format!("https://dns.{zone}/hook") },
					"secret": "pw-pw-pw-pw",
				}),
			)
			.await;
		assert_eq!(status, StatusCode::OK, "{body}");
		body["provider"]["id"].as_i64().unwrap()
	}

	async fn domain(&self, app: &Router, application: i64, body: Value) -> (StatusCode, Value) {
		self.call(
			app,
			"POST",
			&format!(
				"/projects/{}/applications/{application}/domains",
				self.project
			),
			body,
		)
		.await
	}
}

struct Rig {
	s: AppState,
	app: Router,
	db: PgPool,
	alice: Team,
	bob: Team,
	alice_app: i64,
	bob_app: i64,
	alice_provider: i64,
	bob_provider: i64,
}

impl Rig {
	async fn new(db: PgPool) -> Self {
		let mut s = state(db.clone());
		std::sync::Arc::make_mut(&mut s.config).acme_email = Some("ops@example.com".to_owned());
		let app = crate::routes::routes(s.clone()).await.unwrap();
		let _admin = user_with_team(&app, "admin").await;
		let alice = Team::new(&app, "alice").await;
		let bob = Team::new(&app, "bob").await;
		let lent = server_id(&db, alice.id).await;
		sqlx::query("INSERT INTO server_grants (server_id, team_id) VALUES ($1, $2)")
			.bind(lent)
			.bind(bob.id)
			.execute(&db)
			.await
			.unwrap();
		let alice_app = alice.application(&app, lent, "shop").await;
		let bob_app = bob.application(&app, lent, "blog").await;
		let alice_provider = alice.provider(&app, "corp.example").await;
		let bob_provider = bob.provider(&app, "corp.example").await;
		Self {
			s,
			app,
			db,
			alice,
			bob,
			alice_app,
			bob_app,
			alice_provider,
			bob_provider,
		}
	}
}

const UNDER_A_WILDCARD: &str =
	"login.corp.example is under a wildcard that another team holds on this server";
const WOULD_COVER: &str =
	"another team already serves a host on this server that *.corp.example would cover";

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn a_team_cannot_take_a_host_under_a_wildcard_another_team_holds_on_the_server(db: PgPool) {
	let r = Rig::new(db).await;
	let (status, body) = r
		.alice
		.domain(
			&r.app,
			r.alice_app,
			json!({ "hostname": "*.corp.example", "dns_provider_id": r.alice_provider }),
		)
		.await;
	assert_eq!(status, StatusCode::OK, "{body}");

	let (status, body) = r
		.bob
		.domain(
			&r.app,
			r.bob_app,
			json!({ "hostname": "login.corp.example" }),
		)
		.await;
	assert_eq!(status, StatusCode::CONFLICT, "{body}");
	assert_eq!(body["error"], UNDER_A_WILDCARD);

	// The wildcard covers one label: two labels down and the apex are not under it.
	for host in ["a.login.corp.example", "corp.example"] {
		let (status, body) = r
			.bob
			.domain(&r.app, r.bob_app, json!({ "hostname": host }))
			.await;
		assert_eq!(status, StatusCode::OK, "{host}: {body}");
	}
	let held: i64 = sqlx::query_scalar(
		"SELECT COUNT(*) FROM custom_domains WHERE hostname = 'login.corp.example'",
	)
	.fetch_one(&r.db)
	.await
	.unwrap();
	assert_eq!(held, 0);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn a_team_cannot_take_a_wildcard_over_a_host_another_team_serves_on_the_server(db: PgPool) {
	let r = Rig::new(db).await;
	let (status, body) = r
		.bob
		.domain(
			&r.app,
			r.bob_app,
			json!({ "hostname": "login.corp.example" }),
		)
		.await;
	assert_eq!(status, StatusCode::OK, "{body}");

	let (status, body) = r
		.alice
		.domain(
			&r.app,
			r.alice_app,
			json!({ "hostname": "*.corp.example", "dns_provider_id": r.alice_provider }),
		)
		.await;
	assert_eq!(status, StatusCode::CONFLICT, "{body}");
	assert_eq!(body["error"], WOULD_COVER);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn the_wildcard_of_previews_counts_as_a_wildcard(db: PgPool) {
	let r = Rig::new(db.clone()).await;
	sqlx::query(
		"INSERT INTO preview_settings (application_id, wildcard_domain, dns_provider_id)
		VALUES ($1, 'corp.example', $2)",
	)
	.bind(r.alice_app)
	.bind(r.alice_provider)
	.execute(&db)
	.await
	.unwrap();
	let (status, body) = r
		.bob
		.domain(
			&r.app,
			r.bob_app,
			json!({ "hostname": "login.corp.example" }),
		)
		.await;
	assert_eq!(status, StatusCode::CONFLICT, "{body}");
	assert_eq!(body["error"], UNDER_A_WILDCARD);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn saving_a_preview_wildcard_over_hosts_or_a_wildcard_of_another_team_is_refused(db: PgPool) {
	let r = Rig::new(db.clone()).await;
	let bob_user: i64 = sqlx::query_scalar("SELECT id FROM users WHERE name = 'bob'")
		.fetch_one(&db)
		.await
		.unwrap();
	let save = |domain: &str| {
		let input = SettingsInput {
			max_concurrent: "3".to_owned(),
			ttl_days: "7".to_owned(),
			wildcard_domain: domain.to_owned(),
			dns_provider: r.bob_provider.to_string(),
			..SettingsInput::default()
		};
		let (s, team, project, app) = (
			r.s.clone(),
			TeamId(r.bob.id),
			ProjectId(r.bob.project),
			ApplicationId(r.bob_app),
		);
		async move { service::save(&s, UserId(bob_user), team, project, app, &input).await }
	};
	let (status, body) = r
		.alice
		.domain(
			&r.app,
			r.alice_app,
			json!({ "hostname": "login.corp.example" }),
		)
		.await;
	assert_eq!(status, StatusCode::OK, "{body}");
	match save("corp.example").await {
		Err(ServerError::Conflict(m)) => assert_eq!(m, WOULD_COVER),
		other => panic!("{other:?}"),
	}
	assert!(save("x.corp.example").await.is_ok());
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn one_team_may_keep_an_exact_host_beside_its_own_wildcard(db: PgPool) {
	let r = Rig::new(db).await;
	let (status, body) = r
		.alice
		.domain(
			&r.app,
			r.alice_app,
			json!({ "hostname": "*.corp.example", "dns_provider_id": r.alice_provider }),
		)
		.await;
	assert_eq!(status, StatusCode::OK, "{body}");
	let (status, body) = r
		.alice
		.domain(
			&r.app,
			r.alice_app,
			json!({ "hostname": "api.corp.example" }),
		)
		.await;
	assert_eq!(status, StatusCode::OK, "{body}");
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn teams_on_different_hosts_do_not_conflict(db: PgPool) {
	let r = Rig::new(db.clone()).await;
	let (status, body) = r
		.alice
		.domain(
			&r.app,
			r.alice_app,
			json!({ "hostname": "*.corp.example", "dns_provider_id": r.alice_provider }),
		)
		.await;
	assert_eq!(status, StatusCode::OK, "{body}");
	sqlx::query(
		"INSERT INTO ssh_keys (id, team_id, name, algorithm, private_key) VALUES (9000, $1, 'k', 'ed25519', '\\x00')",
	)
	.bind(r.bob.id)
	.execute(&db)
	.await
	.unwrap();
	let remote: i64 = sqlx::query_scalar(
		"INSERT INTO servers (id, team_id, name, hostname, ssh_user, ssh_key_id, podman_socket_path,
			is_local, status)
		VALUES (9001, $1, 'edge', 'edge.example.net', 'root', 9000, '/run/podman.sock', FALSE, 'active')
		RETURNING id",
	)
	.bind(r.bob.id)
	.fetch_one(&db)
	.await
	.unwrap();
	let elsewhere = r.bob.application(&r.app, remote, "elsewhere").await;
	let (status, body) = r
		.bob
		.domain(
			&r.app,
			elsewhere,
			json!({ "hostname": "login.corp.example" }),
		)
		.await;
	assert_eq!(status, StatusCode::OK, "{body}");
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn teams_that_each_have_the_local_server_share_one_host(db: PgPool) {
	let r = Rig::new(db.clone()).await;
	let (status, body) = r
		.alice
		.domain(
			&r.app,
			r.alice_app,
			json!({ "hostname": "*.corp.example", "dns_provider_id": r.alice_provider }),
		)
		.await;
	assert_eq!(status, StatusCode::OK, "{body}");
	let bobs_local = server_id(&db, r.bob.id).await;
	let on_own_row = r.bob.application(&r.app, bobs_local, "mine").await;
	let (status, body) = r
		.bob
		.domain(
			&r.app,
			on_own_row,
			json!({ "hostname": "login.corp.example" }),
		)
		.await;
	assert_eq!(status, StatusCode::CONFLICT, "{body}");
	assert_eq!(body["error"], UNDER_A_WILDCARD);
}

/// A remote row of `team` that reaches the agent at `socket` on `edge.example.net`.
async fn remote_row(db: &PgPool, team: i64, id: i64, socket: &str) -> i64 {
	sqlx::query(
		"INSERT INTO ssh_keys (id, team_id, name, algorithm, private_key)
		VALUES ($1, $2, 'k', 'ed25519', '\\x00')",
	)
	.bind(id + 5000)
	.bind(team)
	.execute(db)
	.await
	.unwrap();
	sqlx::query_scalar(
		"INSERT INTO servers (id, team_id, name, hostname, ssh_user, ssh_key_id, podman_socket_path,
			agent_socket_path, is_local, status)
		VALUES ($1, $2, 'edge-' || $1, 'Edge.Example.Net', 'root', $3, '/run/podman.sock', $4, FALSE, 'active')
		RETURNING id",
	)
	.bind(id)
	.bind(team)
	.bind(id + 5000)
	.bind(socket)
	.fetch_one(db)
	.await
	.unwrap()
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn two_remote_rows_that_reach_one_agent_are_one_host(db: PgPool) {
	let r = Rig::new(db.clone()).await;
	let a = remote_row(&db, r.alice.id, 9102, "/run/podkit/agent.sock").await;
	let b = remote_row(&db, r.bob.id, 9103, "/run/podkit/agent.sock").await;
	let c = remote_row(&db, r.bob.id, 9104, "/run/podkit/other.sock").await;
	let alice_app = r.alice.application(&r.app, a, "edge-a").await;
	let bob_app = r.bob.application(&r.app, b, "edge-b").await;
	let other_agent = r.bob.application(&r.app, c, "edge-c").await;
	let (status, body) = r
		.alice
		.domain(
			&r.app,
			alice_app,
			json!({ "hostname": "*.corp.example", "dns_provider_id": r.alice_provider }),
		)
		.await;
	assert_eq!(status, StatusCode::OK, "{body}");
	let (status, body) = r
		.bob
		.domain(&r.app, bob_app, json!({ "hostname": "login.corp.example" }))
		.await;
	assert_eq!(status, StatusCode::CONFLICT, "{body}");
	assert_eq!(body["error"], UNDER_A_WILDCARD);
	// Same name, another agent: another host.
	let (status, body) = r
		.bob
		.domain(
			&r.app,
			other_agent,
			json!({ "hostname": "login.corp.example" }),
		)
		.await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(
		crate::servers::host_ids(&db, crate::ids::ServerId(a))
			.await
			.unwrap(),
		[crate::ids::ServerId(a), crate::ids::ServerId(b)]
	);
}
