//! Failover against the database and the real sweep with stub agents: what a lease names, who
//! is due and when, one decision per application, what stays on a down server, and the stale
//! container of a server that is back.

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;
use time::{Duration, OffsetDateTime};

use super::{Mode, due, remove_stale, reschedule, reschedule_due};
use crate::ids::{ApplicationId, ServerId, TeamId};
use crate::servers::health::{self, Change, Probed, State};
use crate::state::AppState;
use crate::tests::{call, seed_key, state, user_with_team};

fn hardware() -> String {
	let mut hardware = proto::Hardware::default();
	hardware.memory.total_mb = 16384;
	hardware.memory.available_mb = 16000;
	hardware.cpu.threads = 8;
	serde_json::to_string(&hardware).unwrap()
}

struct World {
	state: AppState,
	app: Router,
	token: String,
	team: i64,
	project: i64,
	environment: i64,
	/// Where the application runs, and where it may go.
	a: i64,
	b: i64,
}

/// What a stub agent was sent.
#[derive(Default)]
struct Seen {
	leases: Vec<Value>,
	deleted: Vec<String>,
	/// Answer the lease with a 500, as a tunnel that drops after the agent applied it would.
	fail_lease: bool,
}

impl World {
	async fn new(db: PgPool) -> Self {
		let state = state(db);
		let app = crate::routes::routes(state.clone()).await.unwrap();
		let (token, team) = user_with_team(&app, "alice").await;
		let (s, project) = call(
			&app,
			"POST",
			&format!("/api/v1/teams/{team}/projects"),
			Some(&token),
			Some(json!({ "name": "web", "slug": "web" })),
		)
		.await;
		assert!(s.is_success(), "{project}");
		let project = project["id"].as_i64().unwrap();
		let (_, envs) = call(
			&app,
			"GET",
			&format!("/api/v1/teams/{team}/projects/{project}/environments"),
			Some(&token),
			None,
		)
		.await;
		let mut w = Self {
			environment: envs[0]["id"].as_i64().unwrap(),
			state,
			app,
			token,
			team,
			project,
			a: 0,
			b: 0,
		};
		w.a = w.server("alpha", Some(State::Healthy)).await;
		w.b = w.server("beta", Some(State::Healthy)).await;
		w.pool(&[w.a, w.b]).await;
		w
	}

	async fn server(&self, name: &str, health: Option<State>) -> i64 {
		let id = crypto::generate_id();
		let key = seed_key(&self.state.db, self.team, &format!("{name} key")).await;
		sqlx::query(
			"INSERT INTO servers (id, team_id, name, hostname, ssh_user, ssh_key_id, podman_socket_path,
				is_local, status, agent_version, health, health_since, last_seen_at, hardware)
			VALUES ($1, $2, $3, $3 || '.test', 'root', $4, '/run/podman.sock', FALSE, 'active',
				'0.0.9', $5, NOW(), NOW(), $6::JSONB)",
		)
		.bind(id)
		.bind(self.team)
		.bind(name)
		.bind(key)
		.bind(health.map(State::as_str))
		.bind(hardware())
		.execute(&self.state.db)
		.await
		.unwrap();
		id
	}

	async fn pool(&self, servers: &[i64]) {
		sqlx::query("DELETE FROM environment_servers WHERE environment_id = $1")
			.bind(self.environment)
			.execute(&self.state.db)
			.await
			.unwrap();
		for server in servers {
			sqlx::query(
				"INSERT INTO environment_servers (environment_id, server_id) VALUES ($1, $2)",
			)
			.bind(self.environment)
			.bind(server)
			.execute(&self.state.db)
			.await
			.unwrap();
		}
	}

	fn base(&self) -> String {
		format!("/api/v1/teams/{}/projects/{}", self.team, self.project)
	}

	async fn create_app(&self, slug: &str, server: i64) -> i64 {
		let (s, body) = call(
			&self.app,
			"POST",
			&format!("{}/applications", self.base()),
			Some(&self.token),
			Some(json!({
				"name": slug, "slug": slug, "server_id": server, "environment_id": self.environment,
				"image": "traefik/whoami:v1.10", "container_port": 80,
			})),
		)
		.await;
		assert_eq!(s, StatusCode::OK, "{body}");
		body["id"].as_i64().unwrap()
	}

	async fn running(&self, app: i64, commit: Option<&str>) {
		sqlx::query(
			"INSERT INTO deployments (id, application_id, status, image_tag, container_id, commit_sha)
			VALUES ($1, $2, 'running', 'docker.io/traefik/whoami@sha256:abc', 'c0', $3)",
		)
		.bind(crypto::generate_id())
		.bind(app)
		.bind(commit)
		.execute(&self.state.db)
		.await
		.unwrap();
	}

	async fn set_mode(&self, app: i64, mode: &str) -> (StatusCode, Value) {
		call(
			&self.app,
			"PUT",
			&format!("{}/applications/{app}/failover", self.base()),
			Some(&self.token),
			Some(json!({ "mode": mode })),
		)
		.await
	}

	/// An application that opted in, on a server whose agent has fenced it.
	async fn auto_app(&self, slug: &str, server: i64) -> i64 {
		self.fenced(server, 600).await;
		let app = self.create_app(slug, server).await;
		self.running(app, Some("c0ffee")).await;
		let (s, body) = self.set_mode(app, "auto").await;
		assert_eq!(s, StatusCode::OK, "{body}");
		// It opted in before the lease that named it was renewed.
		sqlx::query(
			"UPDATE applications SET failover_since = NOW() - interval '20 minutes' WHERE id = $1",
		)
		.bind(app)
		.execute(&self.state.db)
		.await
		.unwrap();
		app
	}

	/// The agent of `server` took a lease `ago` seconds back, listing everything then.
	async fn fenced(&self, server: i64, ago: i64) {
		sqlx::query(
			"UPDATE servers SET lease_renewed_at = NOW() - make_interval(secs => $2),
				lease_listed_at = NOW() - make_interval(secs => $2) WHERE id = $1",
		)
		.bind(server)
		.bind(ago as f64)
		.execute(&self.state.db)
		.await
		.unwrap();
	}

	async fn lease_listed_after_enabling(&self, server: i64) {
		sqlx::query("UPDATE servers SET lease_listed_at = NOW() WHERE id = $1")
			.bind(server)
			.execute(&self.state.db)
			.await
			.unwrap();
	}

	/// `server` has been down since `minutes` ago and last answered then.
	async fn down(&self, server: i64, minutes: i64) {
		sqlx::query(
			"UPDATE servers SET health = 'down', status = 'unreachable',
				health_since = NOW() - make_interval(secs => $2),
				last_seen_at = NOW() - make_interval(secs => $2) WHERE id = $1",
		)
		.bind(server)
		.bind((minutes * 60) as f64)
		.execute(&self.state.db)
		.await
		.unwrap();
	}

	async fn db_now(&self) -> OffsetDateTime {
		sqlx::query_scalar("SELECT NOW()")
			.fetch_one(&self.state.db)
			.await
			.unwrap()
	}

	async fn moves(&self, app: i64) -> Vec<(String, Option<String>, Option<i64>, i64, i64)> {
		sqlx::query_as(
			"SELECT method, failover_reason, requested_by, from_server_id, to_server_id
			FROM application_moves WHERE application_id = $1 ORDER BY id",
		)
		.bind(app)
		.fetch_all(&self.state.db)
		.await
		.unwrap()
	}

	async fn events(&self, kind: &str) -> i64 {
		sqlx::query_scalar(
			"SELECT COALESCE(SUM(count), 0)::BIGINT FROM notification_events WHERE kind = $1",
		)
		.bind(kind)
		.fetch_one(&self.state.db)
		.await
		.unwrap()
	}

	/// A stub agent for `server` that answers health with `features` and keeps what it is sent.
	fn agent(&self, server: i64, features: &'static [&'static str]) -> Arc<Mutex<Seen>> {
		let seen = Arc::new(Mutex::new(Seen::default()));
		let socket = tempfile::tempdir().unwrap().keep().join("agent.sock");
		let (lease, delete) = (Arc::clone(&seen), Arc::clone(&seen));
		let router = Router::new()
			.route(
				"/v1/health",
				axum::routing::get(move || async move {
					axum::Json(json!({
						"version": "0.0.9", "podman_version": "5", "features": features,
					}))
				}),
			)
			.route(
				"/v1/lease",
				axum::routing::put(move |axum::Json(body): axum::Json<Value>| {
					let seen = Arc::clone(&lease);
					async move {
						let mut seen = seen.lock().unwrap();
						seen.leases.push(body);
						if seen.fail_lease {
							StatusCode::INTERNAL_SERVER_ERROR
						} else {
							StatusCode::NO_CONTENT
						}
					}
				}),
			)
			.route(
				"/v1/services/{service}",
				axum::routing::delete(
					move |axum::extract::Path(service): axum::extract::Path<String>| {
						let seen = Arc::clone(&delete);
						async move {
							seen.lock().unwrap().deleted.push(service);
							StatusCode::NO_CONTENT
						}
					},
				),
			);
		let listener = tokio::net::UnixListener::bind(&socket).unwrap();
		tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
		self.state.agents.route_to(ServerId(server), socket);
		seen
	}
}

fn error(body: &Value) -> &str {
	body["error"].as_str().unwrap_or_default()
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn failover_a_lease_names_the_auto_applications_and_an_agent_that_cannot_fence_is_never_rescheduled(
	db: PgPool,
) {
	let w = World::new(db).await;
	let seen = w.agent(w.a, &[proto::FEATURE_LEASE]);
	let app = w.auto_app("shop", w.a).await;
	let other = w.create_app("plain", w.a).await;
	sqlx::query("UPDATE servers SET lease_renewed_at = NULL, lease_listed_at = NULL")
		.execute(&w.state.db)
		.await
		.unwrap();
	let server = crate::servers::find(&w.state.db, ServerId(w.a))
		.await
		.unwrap()
		.unwrap();
	let client = w.state.agents.client(&w.state, &server).await.unwrap();

	let health = client.health().await.unwrap();
	super::renew(&w.state, &server, &client, &health).await;
	let mut resident = [format!("app-{app}"), format!("app-{other}")];
	resident.sort();
	assert_eq!(
		seen.lock().unwrap().leases,
		[json!({ "ttl_s": 120, "services": [format!("app-{app}")], "resident": resident })],
		"only the application that opted in is fenced, `plain` ({other}) is only resident"
	);
	let marked: (bool, bool) = sqlx::query_as(
		"SELECT lease_renewed_at IS NOT NULL, lease_listed_at <= lease_renewed_at FROM servers WHERE id = $1",
	)
	.bind(w.a)
	.fetch_one(&w.state.db)
	.await
	.unwrap();
	assert_eq!(marked, (true, true));

	// An agent without the feature takes no lease, and what it had is forgotten.
	let health = proto::Health {
		features: vec![],
		..health
	};
	super::renew(&w.state, &server, &client, &health).await;
	assert_eq!(seen.lock().unwrap().leases.len(), 1);
	let proof: bool =
		sqlx::query_scalar("SELECT lease_renewed_at IS NULL FROM servers WHERE id = $1")
			.bind(w.a)
			.fetch_one(&w.state.db)
			.await
			.unwrap();
	assert!(proof);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn failover_auto_is_refused_for_a_volume_a_single_server_pool_and_an_agent_that_cannot_fence(
	db: PgPool,
) {
	let w = World::new(db).await;
	let app = w.create_app("shop", w.a).await;

	let (s, refused) = w.set_mode(app, "auto").await;
	assert_eq!(s, StatusCode::BAD_REQUEST, "{refused}");
	assert!(
		error(&refused).contains("does not keep a lease yet"),
		"{refused}"
	);

	w.fenced(w.a, 10).await;
	w.pool(&[w.a]).await;
	let (s, refused) = w.set_mode(app, "auto").await;
	assert_eq!(s, StatusCode::BAD_REQUEST, "{refused}");
	assert!(
		error(&refused).contains("at least two healthy servers"),
		"{refused}"
	);

	w.pool(&[w.a, w.b]).await;
	sqlx::query("UPDATE servers SET health = 'suspect' WHERE id = $1")
		.bind(w.b)
		.execute(&w.state.db)
		.await
		.unwrap();
	let (s, refused) = w.set_mode(app, "auto").await;
	assert_eq!(
		s,
		StatusCode::BAD_REQUEST,
		"a suspect server does not count: {refused}"
	);
	sqlx::query("UPDATE servers SET health = 'healthy' WHERE id = $1")
		.bind(w.b)
		.execute(&w.state.db)
		.await
		.unwrap();

	let (s, volume) = call(
		&w.app,
		"POST",
		&format!("{}/applications/{app}/volumes", w.base()),
		Some(&w.token),
		Some(json!({ "mount_path": "/data" })),
	)
	.await;
	assert_eq!(s, StatusCode::OK, "{volume}");
	let (s, refused) = w.set_mode(app, "auto").await;
	assert_eq!(s, StatusCode::BAD_REQUEST, "{refused}");
	assert!(error(&refused).contains("It has a volume"), "{refused}");
	let (_, view) = call(
		&w.app,
		"GET",
		&format!("{}/applications/{app}/failover", w.base()),
		Some(&w.token),
		None,
	)
	.await;
	assert_eq!(view["mode"], "off");
	assert!(view["refusals"].as_array().unwrap().len() == 1, "{view}");

	// Without the volume it is accepted, and then a volume cannot be added.
	sqlx::query("DELETE FROM volume_mounts WHERE application_id = $1")
		.bind(app)
		.execute(&w.state.db)
		.await
		.unwrap();
	let (s, set) = w.set_mode(app, "auto").await;
	assert_eq!(s, StatusCode::OK, "{set}");
	assert_eq!(set["mode"], "auto");
	let (s, blocked) = call(
		&w.app,
		"POST",
		&format!("{}/applications/{app}/volumes", w.base()),
		Some(&w.token),
		Some(json!({ "mount_path": "/data" })),
	)
	.await;
	assert_eq!(s, StatusCode::BAD_REQUEST, "{blocked}");
	assert!(
		error(&blocked).contains("Turn failover off first"),
		"{blocked}"
	);

	let (s, off) = w.set_mode(app, "off").await;
	assert_eq!(s, StatusCode::OK, "{off}");
	assert_eq!(off["mode"], "off");
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn failover_is_due_only_after_the_lease_and_its_margin_and_only_for_what_a_renewal_listed(
	db: PgPool,
) {
	let w = World::new(db).await;
	let app = w.auto_app("shop", w.a).await;
	w.down(w.a, 5).await;

	// The last renewal was 100 s ago: the agent's lease (120 s) has not lapsed for sure.
	w.fenced(w.a, 100).await;
	w.lease_listed_after_enabling(w.a).await;
	sqlx::query(
		"UPDATE servers SET lease_renewed_at = NOW() - interval '100 seconds' WHERE id = $1",
	)
	.bind(w.a)
	.execute(&w.state.db)
	.await
	.unwrap();
	let now = w.db_now().await;
	assert!(due(&w.state.db, now).await.unwrap().is_empty());
	// 120 s plus a 30 s margin after that renewal.
	let later = now + Duration::seconds(51);
	let list = due(&w.state.db, later).await.unwrap();
	assert_eq!(list.len(), 1);
	assert_eq!(list[0].application_id, ApplicationId(app));

	// A lease that was renewed before the application opted in did not name it: the agent
	// would not stop it, so it is not moved.
	sqlx::query("UPDATE servers SET lease_listed_at = NOW() - interval '1 hour' WHERE id = $1")
		.bind(w.a)
		.execute(&w.state.db)
		.await
		.unwrap();
	assert!(due(&w.state.db, later).await.unwrap().is_empty());
	w.lease_listed_after_enabling(w.a).await;

	// Suspect and recovering servers are not down.
	for state in ["suspect", "recovering", "healthy"] {
		sqlx::query("UPDATE servers SET health = $2 WHERE id = $1")
			.bind(w.a)
			.bind(state)
			.execute(&w.state.db)
			.await
			.unwrap();
		assert!(due(&w.state.db, later).await.unwrap().is_empty(), "{state}");
	}
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn failover_one_move_per_application_whatever_the_number_of_sweeps_and_it_says_why(
	db: PgPool,
) {
	let w = World::new(db).await;
	let app = w.auto_app("shop", w.a).await;
	w.down(w.a, 5).await;
	let now = w.db_now().await;

	// Two sweeps at once place it once.
	let list = due(&w.state.db, now).await.unwrap();
	assert_eq!(list.len(), 1);
	let (x, y) = tokio::join!(
		reschedule(&w.state, &list[0], now),
		reschedule(&w.state, &list[0], now)
	);
	x.unwrap();
	y.unwrap();
	reschedule_due(&w.state, now).await;
	reschedule_due(&w.state, now).await;

	let moves = w.moves(app).await;
	assert_eq!(moves.len(), 1, "{moves:?}");
	let (method, reason, requested_by, from, to) = &moves[0];
	assert_eq!(method, "rebuild");
	assert_eq!(*requested_by, None);
	assert_eq!((*from, *to), (w.a, w.b));
	let reason = reason.as_deref().unwrap();
	assert!(
		reason.starts_with("rescheduled from alpha to beta because alpha was down for "),
		"{reason}"
	);
	assert!(reason.ends_with(" min"), "{reason}");
	let audited: i64 = sqlx::query_scalar(
		"SELECT COUNT(*) FROM audit_events WHERE action = 'app.failover' AND target_id = $1 AND actor_kind = 'system'",
	)
	.bind(app)
	.fetch_one(&w.state.db)
	.await
	.unwrap();
	assert_eq!(audited, 1);
	let attempt: (String, bool) = sqlx::query_as(
		"SELECT outcome, move_id IS NOT NULL FROM failover_attempts WHERE application_id = $1",
	)
	.bind(app)
	.fetch_one(&w.state.db)
	.await
	.unwrap();
	assert_eq!(attempt, ("moving".to_owned(), true));
}

/// A decision holds no connection while it asks the pool for more: on a pool of one it used to
/// open a transaction and time out waiting for a second connection, both for a move and for a
/// report that nothing can take the application.
#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn failover_a_decision_needs_one_connection_at_a_time(db: PgPool) {
	let w = World::new(db.clone()).await;
	let app = w.auto_app("shop", w.a).await;
	w.down(w.a, 5).await;
	let now = w.db_now().await;
	let list = due(&w.state.db, now).await.unwrap();
	assert_eq!(list.len(), 1);

	let mut small = w.state.clone();
	small.db = sqlx::postgres::PgPoolOptions::new()
		.max_connections(1)
		.acquire_timeout(std::time::Duration::from_secs(5))
		.connect_with((*db.connect_options()).clone())
		.await
		.unwrap();
	sqlx::query("UPDATE servers SET health = 'suspect' WHERE id = $1")
		.bind(w.b)
		.execute(&db)
		.await
		.unwrap();
	reschedule(&small, &list[0], now).await.unwrap();
	let outcome: String =
		sqlx::query_scalar("SELECT outcome FROM failover_attempts WHERE application_id = $1")
			.bind(app)
			.fetch_one(&db)
			.await
			.unwrap();
	assert_eq!(outcome, "waiting");

	sqlx::query("UPDATE servers SET health = 'healthy' WHERE id = $1")
		.bind(w.b)
		.execute(&db)
		.await
		.unwrap();
	reschedule(&small, &list[0], now).await.unwrap();
	assert_eq!(w.moves(app).await.len(), 1);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn failover_with_no_server_to_take_it_is_reported_once_and_tried_again_when_one_can(
	db: PgPool,
) {
	let w = World::new(db).await;
	let app = w.auto_app("shop", w.a).await;
	sqlx::query("UPDATE servers SET health = 'suspect' WHERE id = $1")
		.bind(w.b)
		.execute(&w.state.db)
		.await
		.unwrap();
	w.down(w.a, 5).await;
	let now = w.db_now().await;

	reschedule_due(&w.state, now).await;
	reschedule_due(&w.state, now).await;
	assert!(w.moves(app).await.is_empty());
	assert_eq!(
		w.events("failover_failed").await,
		1,
		"told once, not every sweep"
	);
	let waiting: (String, String) =
		sqlx::query_as("SELECT outcome, detail FROM failover_attempts WHERE application_id = $1")
			.bind(app)
			.fetch_one(&w.state.db)
			.await
			.unwrap();
	assert_eq!(waiting.0, "waiting");
	assert_eq!(waiting.1, "No server in the pool is healthy.");

	sqlx::query("UPDATE servers SET health = 'healthy' WHERE id = $1")
		.bind(w.b)
		.execute(&w.state.db)
		.await
		.unwrap();
	reschedule_due(&w.state, now).await;
	assert_eq!(w.moves(app).await.len(), 1);
	assert_eq!(w.events("failover_failed").await, 1);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn failover_a_target_that_would_refuse_a_move_is_passed_over_with_its_reason(db: PgPool) {
	let w = World::new(db).await;
	let app = w.auto_app("shop", w.a).await;
	// The same slug on the only other server: a move there is refused.
	w.create_app("shop", w.b).await;
	w.down(w.a, 5).await;
	let now = w.db_now().await;

	reschedule_due(&w.state, now).await;
	assert!(w.moves(app).await.is_empty());
	let detail: String =
		sqlx::query_scalar("SELECT detail FROM failover_attempts WHERE application_id = $1")
			.bind(app)
			.fetch_one(&w.state.db)
			.await
			.unwrap();
	assert_eq!(
		detail,
		"beta: Another application on beta is called `shop`. Rename one of them first."
	);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn failover_the_guard_keeps_every_server_suspect_so_nothing_is_rescheduled(db: PgPool) {
	let w = World::new(db).await;
	let app = w.auto_app("shop", w.a).await;
	// Both servers missed the sweep, and have been silent for longer than the grace window.
	sqlx::query(
		"UPDATE servers SET health = 'suspect', health_since = NOW() - interval '20 minutes',
			last_seen_at = NOW() - interval '20 minutes' WHERE team_id = $1",
	)
	.bind(w.team)
	.execute(&w.state.db)
	.await
	.unwrap();
	let probed = |id: i64| Probed {
		server: ServerId(id),
		team: TeamId(w.team),
		name: "x".to_owned(),
		reached: false,
	};
	let changes = health::record(&w.state, &[probed(w.a), probed(w.b)], w.db_now().await).await;
	assert!(changes.is_empty(), "{changes:?}");
	super::sweep(&w.state, &changes).await;
	assert!(w.moves(app).await.is_empty());
	assert_eq!(w.events("server_down").await, 0);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn failover_a_database_on_a_down_server_stays_and_the_team_is_told_what_stays(db: PgPool) {
	let w = World::new(db).await;
	let app = w.auto_app("shop", w.a).await;
	let pinned = w.create_app("pinned", w.a).await;
	sqlx::query(
		"INSERT INTO databases (id, project_id, environment_id, server_id, name, engine, version, credentials, status)
		VALUES ($1, $2, $3, $4, 'orders', 'postgres', '17', 'x', 'running')",
	)
	.bind(crypto::generate_id())
	.bind(w.project)
	.bind(w.environment)
	.bind(w.a)
	.execute(&w.state.db)
	.await
	.unwrap_or_else(|e| panic!("insert database: {e}"));
	w.down(w.a, 5).await;

	let change = Change {
		server: ServerId(w.a),
		from: Some(State::Suspect),
		to: State::Down,
	};
	super::sweep(&w.state, &[change]).await;

	let (title, body): (String, String) =
		sqlx::query_as("SELECT title, body FROM notification_events WHERE kind = 'server_down'")
			.fetch_one(&w.state.db)
			.await
			.unwrap();
	assert_eq!(title, "Server alpha is down");
	assert!(
		body.contains("Failover is starting these elsewhere: application shop."),
		"{body}"
	);
	assert!(body.contains("database orders"), "{body}");
	assert!(body.contains("application pinned"), "{body}");
	let on_a: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM databases WHERE server_id = $1")
		.bind(w.a)
		.fetch_one(&w.state.db)
		.await
		.unwrap();
	assert_eq!(on_a, 1, "a database is never moved");
	assert!(w.moves(pinned).await.is_empty());
	assert_eq!(
		w.moves(app).await.len(),
		1,
		"only the application that opted in moves"
	);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn failover_the_real_sweep_renews_leases_then_moves_the_application_once_its_server_is_down(
	db: PgPool,
) {
	let w = World::new(db).await;
	let features: &[&str] = &[proto::FEATURE_LEASE, proto::FEATURE_COMMIT_PIN];
	let seen_a = w.agent(w.a, features);
	let _seen_b = w.agent(w.b, features);
	// The local server of the fixture team answers too, and is not in the pool.
	let socket = w.state.config.local_agent_socket.clone();
	let listener = tokio::net::UnixListener::bind(&socket).unwrap();
	let router = Router::new().route(
		"/v1/health",
		axum::routing::get(|| async {
			axum::Json(json!({ "version": "0.0.9", "podman_version": "5" }))
		}),
	);
	tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

	w.fenced(w.a, 0).await;
	let app = w.create_app("shop", w.a).await;
	w.running(app, Some("c0ffee")).await;
	sqlx::query("UPDATE servers SET lease_renewed_at = NULL, lease_listed_at = NULL")
		.execute(&w.state.db)
		.await
		.unwrap();
	// Both servers answer: each sweep renews, and the opt-in is accepted once a lease exists.
	crate::servers::sync::sweep(&w.state).await;
	let (s, set) = w.set_mode(app, "auto").await;
	assert_eq!(s, StatusCode::OK, "{set}");
	crate::servers::sync::sweep(&w.state).await;
	let leases = seen_a.lock().unwrap().leases.clone();
	assert_eq!(
		leases.last().unwrap(),
		&json!({ "ttl_s": 120, "services": [format!("app-{app}")], "resident": [format!("app-{app}")] })
	);

	// Alpha stops answering: it has been silent past its grace window and its lease has lapsed.
	w.state.agents.route_to(
		ServerId(w.a),
		tempfile::tempdir().unwrap().keep().join("gone.sock"),
	);
	sqlx::query(
		"UPDATE servers SET health = 'suspect', last_seen_at = NOW() - interval '10 minutes',
			health_since = NOW() - interval '10 minutes',
			lease_renewed_at = NOW() - interval '10 minutes' WHERE id = $1",
	)
	.bind(w.a)
	.execute(&w.state.db)
	.await
	.unwrap();
	crate::servers::sync::sweep(&w.state).await;
	let health = health::get(&w.state.db, ServerId(w.a))
		.await
		.unwrap()
		.unwrap();
	assert_eq!(health.state, Some(State::Down));
	let moves = w.moves(app).await;
	assert_eq!(moves.len(), 1, "{moves:?}");
	assert_eq!((moves[0].3, moves[0].4), (w.a, w.b));
	assert_eq!(w.events("server_down").await, 1);

	// Another sweep decides nothing new.
	crate::servers::sync::sweep(&w.state).await;
	assert_eq!(w.moves(app).await.len(), 1);
	assert_eq!(w.events("server_down").await, 1);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn failover_the_deploy_after_a_failover_builds_the_commit_that_was_live_and_no_image(
	db: PgPool,
) {
	let w = World::new(db).await;
	let app = w.create_app("shop", w.b).await;
	w.running(app, Some("c0ffee")).await;
	let application = crate::applications::find_by_id(&w.state.db, ApplicationId(app))
		.await
		.unwrap()
		.unwrap();

	let deployment = crate::deployments::queue_for_failover(&w.state, &application)
		.await
		.unwrap();
	assert_eq!(deployment.commit_sha.as_deref(), Some("c0ffee"));
	assert_eq!(
		deployment.image_tag, None,
		"the old server's image is not there"
	);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn failover_a_server_that_is_back_loses_the_container_of_an_application_that_lives_elsewhere(
	db: PgPool,
) {
	let w = World::new(db).await;
	let seen = w.agent(w.a, &[proto::FEATURE_LEASE]);
	let moved = w.create_app("moved", w.b).await;
	let back = w.create_app("back", w.a).await;
	let manual = w.create_app("manual", w.b).await;
	let insert = |app: i64, method: &'static str| {
		let db = w.state.db.clone();
		let (from, to) = (w.a, w.b);
		async move {
			sqlx::query(
				"INSERT INTO application_moves (id, application_id, from_server_id, to_server_id,
					from_server_name, to_server_name, method, status, step)
				VALUES ($1, $2, $3, $4, 'alpha', 'beta', $5, 'succeeded', 'on beta')",
			)
			.bind(crypto::generate_id())
			.bind(app)
			.bind(from)
			.bind(to)
			.bind(method)
			.execute(&db)
			.await
			.unwrap();
		}
	};
	insert(moved, "rebuild").await;
	insert(back, "rebuild").await;
	insert(manual, "redeploy").await;

	// While the server is still on probation nothing is removed.
	sqlx::query("UPDATE servers SET health = 'recovering' WHERE id = $1")
		.bind(w.a)
		.execute(&w.state.db)
		.await
		.unwrap();
	remove_stale(&w.state).await;
	assert!(seen.lock().unwrap().deleted.is_empty());

	sqlx::query("UPDATE servers SET health = 'healthy' WHERE id = $1")
		.bind(w.a)
		.execute(&w.state.db)
		.await
		.unwrap();
	remove_stale(&w.state).await;
	remove_stale(&w.state).await;
	assert_eq!(
		seen.lock().unwrap().deleted,
		[format!("app-{moved}")],
		"once, and not the application that is on alpha again or the move that copied its image"
	);
	let pending: i64 = sqlx::query_scalar(
		"SELECT COUNT(*) FROM application_moves WHERE stale_removed_at IS NULL AND method = 'rebuild'",
	)
	.fetch_one(&w.state.db)
	.await
	.unwrap();
	assert_eq!(pending, 0);
}

#[test]
fn failover_a_mode_is_what_the_api_spells() {
	assert_eq!(serde_json::to_value(Mode::Auto).unwrap(), json!("auto"));
	assert_eq!(
		serde_json::from_value::<Mode>(json!("off")).unwrap(),
		Mode::Off
	);
	assert!(serde_json::from_value::<Mode>(json!("on")).is_err());
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn failover_a_renewal_that_fails_may_still_have_reached_the_agent_so_the_wait_starts_over(
	db: PgPool,
) {
	let w = World::new(db).await;
	let seen = w.agent(w.a, &[proto::FEATURE_LEASE]);
	let app = w.auto_app("shop", w.a).await;
	w.down(w.a, 5).await;
	let now = w.db_now().await;
	assert_eq!(due(&w.state.db, now).await.unwrap().len(), 1);
	let listed_before: OffsetDateTime =
		sqlx::query_scalar("SELECT lease_listed_at FROM servers WHERE id = $1")
			.bind(w.a)
			.fetch_one(&w.state.db)
			.await
			.unwrap();

	seen.lock().unwrap().fail_lease = true;
	let server = crate::servers::find(&w.state.db, ServerId(w.a))
		.await
		.unwrap()
		.unwrap();
	let client = w.state.agents.client(&w.state, &server).await.unwrap();
	let health = proto::Health {
		version: String::new(),
		podman_version: String::new(),
		features: vec![proto::FEATURE_LEASE.to_owned()],
		rootless: None,
		egress: None,
		runtimes: Vec::new(),
		default_runtime: None,
		unfiltered_routes: Vec::new(),
	};
	super::renew(&w.state, &server, &client, &health).await;

	let renewed_at = w.db_now().await;
	assert!(
		due(&w.state.db, renewed_at).await.unwrap().is_empty(),
		"the agent may have applied it just now, so the wait starts again ({app})"
	);
	assert_eq!(
		due(&w.state.db, renewed_at + Duration::seconds(151))
			.await
			.unwrap()
			.len(),
		1
	);
	let listed: OffsetDateTime =
		sqlx::query_scalar("SELECT lease_listed_at FROM servers WHERE id = $1")
			.bind(w.a)
			.fetch_one(&w.state.db)
			.await
			.unwrap();
	assert_eq!(listed, listed_before, "a failed renewal listed nothing new");
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn failover_a_target_without_a_private_address_is_passed_over_for_an_edge_served_application(
	db: PgPool,
) {
	let w = World::new(db).await;
	let app = w.auto_app("shop", w.a).await;
	let edge = w.server("edge", Some(State::Healthy)).await;
	sqlx::query("UPDATE applications SET edge_server_id = $2 WHERE id = $1")
		.bind(app)
		.bind(edge)
		.execute(&w.state.db)
		.await
		.unwrap();
	w.down(w.a, 5).await;
	let now = w.db_now().await;

	reschedule_due(&w.state, now).await;
	assert!(w.moves(app).await.is_empty());
	let detail: String =
		sqlx::query_scalar("SELECT detail FROM failover_attempts WHERE application_id = $1")
			.bind(app)
			.fetch_one(&w.state.db)
			.await
			.unwrap();
	assert!(
		detail.starts_with("beta: beta has no private address, so edge cannot reach it."),
		"{detail}"
	);

	sqlx::query("UPDATE servers SET private_address = '10.0.0.8' WHERE id = $1")
		.bind(w.b)
		.execute(&w.state.db)
		.await
		.unwrap();
	reschedule_due(&w.state, now).await;
	assert_eq!(w.moves(app).await.len(), 1);
}

/// Two rows of one host are one agent, which replaces the whole set at each renewal: either
/// row's renewal fences both teams' applications, and counts for both rows.
#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn failover_a_lease_names_the_applications_of_every_row_of_the_host(db: PgPool) {
	let w = World::new(db).await;
	let seen = w.agent(w.a, &[proto::FEATURE_LEASE]);
	let mine = w.auto_app("shop", w.a).await;
	let twins = w.auto_app("blog", w.b).await;
	sqlx::query(
		"UPDATE servers SET hostname = (SELECT hostname FROM servers WHERE id = $1) WHERE id = $2",
	)
	.bind(w.a)
	.bind(w.b)
	.execute(&w.state.db)
	.await
	.unwrap();
	sqlx::query("UPDATE servers SET lease_renewed_at = NULL, lease_listed_at = NULL")
		.execute(&w.state.db)
		.await
		.unwrap();
	let server = crate::servers::find(&w.state.db, ServerId(w.a))
		.await
		.unwrap()
		.unwrap();
	let client = w.state.agents.client(&w.state, &server).await.unwrap();
	let health = client.health().await.unwrap();
	super::renew(&w.state, &server, &client, &health).await;
	let mut both = [format!("app-{mine}"), format!("app-{twins}")];
	both.sort();
	assert_eq!(seen.lock().unwrap().leases[0]["services"], json!(both));
	let marked: bool =
		sqlx::query_scalar("SELECT lease_renewed_at IS NOT NULL FROM servers WHERE id = $1")
			.bind(w.b)
			.fetch_one(&w.state.db)
			.await
			.unwrap();
	assert!(marked, "the other row's lease runs from the same renewal");
}
