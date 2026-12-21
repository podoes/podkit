//! Sleeping when idle against the database: the settings and what refuses them, and the event
//! feed of a stub agent turning into the `sleeping` flag.

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::http::StatusCode;
use proto::{PodgateEvent, PodgateEventRecord, PodgateEvents};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::events::{Cursor, Effect, Plan, application_of, effect, plan};
use super::{Settings, Update};
use crate::change::Change;
use crate::ids::ServerId;
use crate::state::AppState;
use crate::tests::{call, seed_key, state, user_with_team};

fn record(seq: u64, event: PodgateEvent) -> PodgateEventRecord {
	PodgateEventRecord { seq, at: 0, event }
}

fn idle(app: i64) -> PodgateEvent {
	PodgateEvent::AppIdle {
		app: format!("podkit-app-{app}"),
	}
}

fn wake(app: i64) -> PodgateEvent {
	PodgateEvent::WakeRequested {
		app: format!("podkit-app-{app}"),
	}
}

fn batch(boot_id: &str, latest: u64, events: Vec<PodgateEventRecord>) -> PodgateEvents {
	PodgateEvents {
		boot_id: boot_id.to_owned(),
		latest,
		events,
	}
}

fn cursor(boot_id: &str, seq: u64) -> Cursor {
	Cursor {
		boot_id: boot_id.to_owned(),
		seq,
	}
}

#[test]
fn an_update_keeps_what_it_leaves_out_and_null_turns_sleeping_off() {
	let current = Settings {
		sleep_after_s: Some(600),
		wake_timeout_s: 45,
	};
	let parse = |json: &str| serde_json::from_str::<Update>(json).unwrap().apply(current);
	assert_eq!(parse("{}"), current);
	assert_eq!(
		parse(r#"{"wake_timeout_s": 10}"#),
		Settings {
			sleep_after_s: Some(600),
			wake_timeout_s: 10
		}
	);
	assert_eq!(
		parse(r#"{"sleep_after_s": null}"#),
		Settings {
			sleep_after_s: None,
			wake_timeout_s: 45
		}
	);
	assert_eq!(
		parse(r#"{"sleep_after_s": 120}"#),
		Settings {
			sleep_after_s: Some(120),
			wake_timeout_s: 45
		}
	);
	assert_eq!(Update::default().sleep_after_s, Change::Keep);
}

#[test]
fn the_limits_are_sixty_seconds_to_a_day_and_one_second_to_an_hour() {
	let ok = |idle, wake| {
		Settings {
			sleep_after_s: idle,
			wake_timeout_s: wake,
		}
		.validate()
		.is_ok()
	};
	assert!(ok(None, 30));
	assert!(ok(Some(60), 1));
	assert!(ok(Some(86_400), 3600));
	assert!(!ok(Some(59), 30));
	assert!(!ok(Some(86_401), 30));
	assert!(!ok(Some(60), 0));
	assert!(!ok(Some(60), 3601));
}

#[test]
fn the_agent_is_told_the_times_only_when_sleeping_is_on() {
	let on = Settings {
		sleep_after_s: Some(300),
		wake_timeout_s: 20,
	};
	assert_eq!(
		on.spec(),
		Some(proto::Sleep {
			idle_secs: 300,
			wake_timeout_secs: 20
		})
	);
	assert_eq!(
		Settings {
			sleep_after_s: None,
			..on
		}
		.spec(),
		None
	);
}

#[test]
fn podgate_app_ids_name_the_application() {
	assert_eq!(
		application_of("podkit-app-42"),
		Some(crate::ids::ApplicationId(42))
	);
	assert_eq!(application_of("podkit-stack-3-web"), None);
	assert_eq!(application_of("app-42"), None);
	assert_eq!(application_of("podkit-app-x"), None);
}

#[test]
fn idle_and_wake_flip_the_flag_and_canary_events_go_to_the_canary_hook() {
	assert_eq!(
		effect(&idle(7)),
		Effect::Sleeping {
			app: crate::ids::ApplicationId(7),
			asleep: true
		}
	);
	assert_eq!(
		effect(&wake(7)),
		Effect::Sleeping {
			app: crate::ids::ApplicationId(7),
			asleep: false
		}
	);
	let regressed = PodgateEvent::CanaryRegressed {
		app: "podkit-app-7".into(),
		revision: "d-9".into(),
		error_permille: 120,
	};
	let drained = PodgateEvent::RevisionDrained {
		app: "podkit-app-7".into(),
		revision: "d-8".into(),
	};
	assert_eq!(effect(&regressed), Effect::Canary);
	assert_eq!(effect(&drained), Effect::Canary);
	assert_eq!(effect(&PodgateEvent::Other), Effect::Nothing);
	assert_eq!(effect(&idle(7)), effect(&idle(7)));
	assert_eq!(
		effect(&PodgateEvent::AppIdle {
			app: "other".into()
		}),
		Effect::Nothing
	);
}

#[test]
fn a_server_not_seen_before_a_new_boot_and_an_old_position_start_from_the_newest_event() {
	let events = vec![record(1, idle(7)), record(2, wake(7))];
	assert_eq!(
		plan(None, batch("b1", 2, events.clone())),
		Plan::Resync(cursor("b1", 2)),
		"a first sight replays nothing"
	);
	assert_eq!(
		plan(Some(&cursor("b0", 90)), batch("b1", 2, events)),
		Plan::Resync(cursor("b1", 2)),
		"the agent restarted, its numbers started over"
	);
}

#[test]
fn the_same_boot_hands_over_only_what_came_after_the_cursor() {
	let events = vec![record(3, idle(7)), record(4, wake(7)), record(5, idle(8))];
	assert_eq!(
		plan(Some(&cursor("b1", 3)), batch("b1", 5, events)),
		Plan::Handle(vec![wake(7), idle(8)], cursor("b1", 5))
	);
	assert_eq!(
		plan(Some(&cursor("b1", 5)), batch("b1", 5, Vec::new())),
		Plan::Handle(Vec::new(), cursor("b1", 5)),
		"nothing new keeps the position"
	);
}

// --- the database ----------------------------------------------------------------------------

struct World {
	state: AppState,
	app: Router,
	token: String,
	team: i64,
	project: i64,
	environment: i64,
	server: i64,
}

#[derive(Default)]
struct Seen {
	/// The `after` of each events request.
	asked: Vec<u64>,
	/// What the stub answers next, oldest first: a status and a body.
	answers: Vec<(u16, Value)>,
	containers: Vec<Value>,
}

impl World {
	/// A team with one remote server running `proxy`.
	async fn new(db: PgPool, proxy: Option<&str>) -> Self {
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
		let server = crypto::generate_id();
		let key = seed_key(&state.db, team, "key").await;
		sqlx::query(
			"INSERT INTO servers (id, team_id, name, hostname, ssh_user, ssh_key_id, podman_socket_path,
				is_local, status, agent_version, ingress_proxy)
			VALUES ($1, $2, 'alpha', '203.0.113.7', 'root', $3, '/run/podman.sock', FALSE, 'active',
				'0.0.9', $4)",
		)
		.bind(server)
		.bind(team)
		.bind(key)
		.bind(proxy)
		.execute(&state.db)
		.await
		.unwrap();
		Self {
			environment: envs[0]["id"].as_i64().unwrap(),
			state,
			app,
			token,
			team,
			project,
			server,
		}
	}

	fn base(&self) -> String {
		format!("/api/v1/teams/{}/projects/{}", self.team, self.project)
	}

	async fn create_app(&self, slug: &str) -> i64 {
		let (s, body) = call(
			&self.app,
			"POST",
			&format!("{}/applications", self.base()),
			Some(&self.token),
			Some(json!({
				"name": slug, "slug": slug, "server_id": self.server,
				"environment_id": self.environment,
				"image": "traefik/whoami:v1.10", "container_port": 80,
			})),
		)
		.await;
		assert_eq!(s, StatusCode::OK, "{body}");
		body["id"].as_i64().unwrap()
	}

	async fn sleep(&self, app: i64, body: Value) -> (StatusCode, Value) {
		call(
			&self.app,
			"PUT",
			&format!("{}/applications/{app}/sleep", self.base()),
			Some(&self.token),
			Some(body),
		)
		.await
	}

	async fn get(&self, app: i64) -> Value {
		let (s, body) = call(
			&self.app,
			"GET",
			&format!("{}/applications/{app}/sleep", self.base()),
			Some(&self.token),
			None,
		)
		.await;
		assert_eq!(s, StatusCode::OK, "{body}");
		body
	}

	async fn sleeping(&self, app: i64) -> bool {
		sqlx::query_scalar("SELECT sleeping FROM applications WHERE id = $1")
			.bind(app)
			.fetch_one(&self.state.db)
			.await
			.unwrap()
	}

	async fn cursor(&self) -> (Option<String>, Option<i64>) {
		sqlx::query_as(
			"SELECT podgate_events_boot_id, podgate_events_seq FROM servers WHERE id = $1",
		)
		.bind(self.server)
		.fetch_one(&self.state.db)
		.await
		.unwrap()
	}

	fn agent(&self) -> Arc<Mutex<Seen>> {
		let seen = Arc::new(Mutex::new(Seen::default()));
		let socket = tempfile::tempdir().unwrap().keep().join("agent.sock");
		let (events, containers) = (Arc::clone(&seen), Arc::clone(&seen));
		let router = Router::new()
			.route(
				"/v1/health",
				axum::routing::get(|| async {
					axum::Json(json!({
						"version": "0.0.9", "podman_version": "5",
						"features": [proto::FEATURE_PODGATE_EVENTS],
					}))
				}),
			)
			.route(
				"/v1/podgate/events",
				axum::routing::get(
					move |axum::extract::Query(q): axum::extract::Query<
						std::collections::HashMap<String, String>,
					>| {
						let seen = Arc::clone(&events);
						async move {
							let mut seen = seen.lock().unwrap();
							seen.asked.push(q["after"].parse().unwrap());
							let (status, body) = seen.answers.remove(0);
							(StatusCode::from_u16(status).unwrap(), axum::Json(body))
						}
					},
				),
			)
			.route(
				"/v1/containers",
				axum::routing::get(move || {
					let seen = Arc::clone(&containers);
					async move { axum::Json(seen.lock().unwrap().containers.clone()) }
				}),
			);
		let listener = tokio::net::UnixListener::bind(&socket).unwrap();
		tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
		self.state.agents.route_to(ServerId(self.server), socket);
		seen
	}

	async fn pull(&self) {
		let server = crate::servers::find(&self.state.db, ServerId(self.server))
			.await
			.unwrap()
			.unwrap();
		let client = self
			.state
			.agents
			.client(&self.state, &server)
			.await
			.unwrap();
		let health = client.health().await.unwrap();
		super::events::pull(&self.state, &server, &client, &health).await;
	}
}

fn message(body: &Value) -> &str {
	body["error"].as_str().unwrap_or_default()
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn sleeping_is_refused_on_traefik_and_accepted_on_podgate(db: PgPool) {
	let traefik = World::new(db.clone(), Some("traefik")).await;
	let app = traefik.create_app("shop").await;
	let (status, body) = traefik.sleep(app, json!({ "sleep_after_s": 300 })).await;
	assert!(!status.is_success(), "{body}");
	assert_eq!(
		message(&body),
		"Sleeping when idle needs podgate on this server."
	);
	assert_eq!(traefik.get(app).await["sleep_after_s"], Value::Null);
	assert_eq!(
		traefik.get(app).await["refusals"],
		json!(["Sleeping when idle needs podgate on this server."])
	);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn the_settings_keep_what_a_request_leaves_out(db: PgPool) {
	let w = World::new(db, Some("podgate")).await;
	let app = w.create_app("shop").await;
	let first = w.get(app).await;
	assert_eq!(first["sleep_after_s"], Value::Null);
	assert_eq!(first["wake_timeout_s"], 30);
	assert_eq!(first["refusals"], json!([]));

	let (status, body) = w
		.sleep(app, json!({ "sleep_after_s": 300, "wake_timeout_s": 45 }))
		.await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(
		(
			body["sleep_after_s"].clone(),
			body["wake_timeout_s"].clone()
		),
		(json!(300), json!(45))
	);

	let (_, body) = w.sleep(app, json!({ "wake_timeout_s": 10 })).await;
	assert_eq!(
		(
			body["sleep_after_s"].clone(),
			body["wake_timeout_s"].clone()
		),
		(json!(300), json!(10)),
		"the idle time was left out and stays"
	);
	let (_, body) = w.sleep(app, json!({})).await;
	assert_eq!(
		(
			body["sleep_after_s"].clone(),
			body["wake_timeout_s"].clone()
		),
		(json!(300), json!(10))
	);
	let (_, body) = w.sleep(app, json!({ "sleep_after_s": null })).await;
	assert_eq!(
		(
			body["sleep_after_s"].clone(),
			body["wake_timeout_s"].clone()
		),
		(Value::Null, json!(10))
	);

	for bad in [
		json!({ "sleep_after_s": 30 }),
		json!({ "sleep_after_s": 100_000 }),
		json!({ "wake_timeout_s": 0 }),
		json!({ "wake_timeout_s": 4000 }),
	] {
		let (status, body) = w.sleep(app, bad.clone()).await;
		assert!(!status.is_success(), "{bad}: {body}");
	}
	assert_eq!(
		w.get(app).await["sleep_after_s"],
		Value::Null,
		"a refused change stores nothing"
	);
	let audited: i64 =
		sqlx::query_scalar("SELECT COUNT(*) FROM audit_events WHERE action = 'app.sleep'")
			.fetch_one(&w.state.db)
			.await
			.unwrap();
	assert_eq!(audited, 3, "the three changes that changed something");
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn sleeping_and_replicas_or_failover_exclude_each_other(db: PgPool) {
	let w = World::new(db, Some("podgate")).await;
	let app = w.create_app("shop").await;
	sqlx::query("INSERT INTO application_replicas (application_id, replicas) VALUES ($1, 2)")
		.bind(app)
		.execute(&w.state.db)
		.await
		.unwrap();
	let (status, body) = w.sleep(app, json!({ "sleep_after_s": 300 })).await;
	assert!(!status.is_success());
	assert_eq!(message(&body), "Sleeping when idle needs one replica.");

	sqlx::query("DELETE FROM application_replicas WHERE application_id = $1")
		.bind(app)
		.execute(&w.state.db)
		.await
		.unwrap();
	sqlx::query("UPDATE applications SET failover = 'auto' WHERE id = $1")
		.bind(app)
		.execute(&w.state.db)
		.await
		.unwrap();
	let (status, body) = w.sleep(app, json!({ "sleep_after_s": 300 })).await;
	assert!(!status.is_success());
	assert_eq!(
		message(&body),
		"Sleeping when idle and automatic failover cannot be combined."
	);

	sqlx::query("UPDATE applications SET failover = 'off' WHERE id = $1")
		.bind(app)
		.execute(&w.state.db)
		.await
		.unwrap();
	assert_eq!(
		w.sleep(app, json!({ "sleep_after_s": 300 })).await.0,
		StatusCode::OK
	);
	let user = crate::tests::user_id(&w.state.db, "alice").await;
	let err = crate::replicas::service::save(
		&w.state,
		crate::ids::UserId(user),
		crate::ids::TeamId(w.team),
		crate::ids::ProjectId(w.project),
		crate::ids::ApplicationId(app),
		&crate::replicas::ReplicaConfig {
			replicas: 3,
			..crate::replicas::ReplicaConfig::default()
		},
	)
	.await
	.unwrap_err();
	assert_eq!(err.to_string(), "Sleeping when idle needs one replica.");
	let err = crate::failover::set(
		&w.state,
		crate::ids::UserId(user),
		crate::ids::TeamId(w.team),
		crate::ids::ProjectId(w.project),
		crate::ids::ApplicationId(app),
		crate::failover::Mode::Auto,
	)
	.await
	.unwrap_err();
	assert!(
		err.to_string()
			.contains("Sleeping when idle and automatic failover cannot be combined."),
		"{err}"
	);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn a_server_cannot_go_back_to_traefik_while_an_application_sleeps_on_it(db: PgPool) {
	let w = World::new(db, Some("podgate")).await;
	let app = w.create_app("shop").await;
	assert_eq!(
		w.sleep(app, json!({ "sleep_after_s": 300 })).await.0,
		StatusCode::OK
	);
	let user = crate::ids::UserId(crate::tests::user_id(&w.state.db, "alice").await);
	let err = crate::servers::service::set_ingress_proxy(
		&w.state,
		user,
		crate::ids::TeamId(w.team),
		ServerId(w.server),
		Some(proto::Proxy::Traefik),
	)
	.await
	.unwrap_err();
	assert_eq!(
		err.to_string(),
		"Turn off sleeping when idle on this server's applications before switching it to Traefik."
	);
	let proxy: Option<String> =
		sqlx::query_scalar("SELECT ingress_proxy FROM servers WHERE id = $1")
			.bind(w.server)
			.fetch_one(&w.state.db)
			.await
			.unwrap();
	assert_eq!(proxy.as_deref(), Some("podgate"));

	assert_eq!(
		w.sleep(app, json!({ "sleep_after_s": null })).await.0,
		StatusCode::OK
	);
	crate::servers::service::set_ingress_proxy(
		&w.state,
		user,
		crate::ids::TeamId(w.team),
		ServerId(w.server),
		Some(proto::Proxy::Traefik),
	)
	.await
	.unwrap();
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn the_agents_events_flip_the_flag_from_the_stored_position(db: PgPool) {
	let w = World::new(db, Some("podgate")).await;
	let app = w.create_app("shop").await;
	let other = w.create_app("blog").await;
	assert_eq!(
		w.sleep(app, json!({ "sleep_after_s": 300 })).await.0,
		StatusCode::OK
	);
	let seen = w.agent();

	// First sight: only the newest position is learned, and the containers say who sleeps.
	{
		let mut seen = seen.lock().unwrap();
		seen.answers.push((
			200,
			json!({ "boot_id": "b1", "latest": 4, "events": [
				{ "seq": 3, "at": 0, "event": { "kind": "app_idle", "app": format!("podkit-app-{app}") } },
				{ "seq": 4, "at": 0, "event": { "kind": "wake_requested", "app": format!("podkit-app-{app}") } },
			]}),
		));
		seen.containers = vec![json!({
			"id": "c1", "name": format!("podkit-app-{app}-7"), "state": "exited",
			"exit_code": 0, "gave_up": false, "sleeping": true,
		})];
	}
	w.pull().await;
	assert_eq!(seen.lock().unwrap().asked, [u64::MAX]);
	assert_eq!(w.cursor().await, (Some("b1".to_owned()), Some(4)));
	assert!(
		w.sleeping(app).await,
		"read back from the sleeping container"
	);
	assert!(!w.sleeping(other).await);

	// The application wakes and another goes idle: the flag follows, the position moves.
	seen.lock().unwrap().answers.push((
		200,
		json!({ "boot_id": "b1", "latest": 6, "events": [
			{ "seq": 5, "at": 0, "event": { "kind": "wake_requested", "app": format!("podkit-app-{app}") } },
			{ "seq": 6, "at": 0, "event": { "kind": "canary_regressed", "app": "podkit-app-1", "revision": "d-1", "error_permille": 90 } },
		]}),
	));
	w.pull().await;
	assert_eq!(
		seen.lock().unwrap().asked,
		[u64::MAX, 4],
		"it asks from the stored position"
	);
	assert!(!w.sleeping(app).await);
	assert_eq!(w.cursor().await.1, Some(6));

	seen.lock().unwrap().answers.push((
		200,
		json!({ "boot_id": "b1", "latest": 7, "events": [
			{ "seq": 7, "at": 0, "event": { "kind": "app_idle", "app": format!("podkit-app-{app}") } },
			{ "seq": 8, "at": 0, "event": { "kind": "app_idle", "app": format!("podkit-app-{other}") } },
		]}),
	));
	w.pull().await;
	assert!(w.sleeping(app).await);
	assert!(
		!w.sleeping(other).await,
		"an application that does not sleep when idle never shows as sleeping"
	);
}

/// One entry of the agent's log that this build cannot read (a kind it knows, without the field
/// it needs) must not hold up the entries behind it: the sweep read the whole batch as one
/// document, failed, and tried the same batch again every 30 s for good.
#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn an_unreadable_event_is_skipped_and_the_one_behind_it_is_applied(db: PgPool) {
	let w = World::new(db, Some("podgate")).await;
	let app = w.create_app("shop").await;
	assert_eq!(
		w.sleep(app, json!({ "sleep_after_s": 300 })).await.0,
		StatusCode::OK
	);
	let seen = w.agent();
	sqlx::query(
		"UPDATE servers SET podgate_events_boot_id = 'b1', podgate_events_seq = 4 WHERE id = $1",
	)
	.bind(w.server)
	.execute(&w.state.db)
	.await
	.unwrap();

	seen.lock().unwrap().answers.push((
		200,
		json!({ "boot_id": "b1", "latest": 6, "events": [
			{ "seq": 5, "at": 0, "event": { "kind": "app_idle" } },
			{ "seq": 6, "at": 0, "event": { "kind": "app_idle", "app": format!("podkit-app-{app}") } },
		]}),
	));
	w.pull().await;
	assert!(
		w.sleeping(app).await,
		"the event behind the poisoned one was applied"
	);
	assert_eq!(w.cursor().await.1, Some(6), "the position moved past both");

	// A poisoned entry at the end of a batch is passed as well, so it is not read again.
	seen.lock().unwrap().answers.push((
		200,
		json!({ "boot_id": "b1", "latest": 7, "events": [
			{ "seq": 7, "at": 0, "event": { "kind": "wake_requested" } },
		]}),
	));
	w.pull().await;
	assert_eq!(w.cursor().await.1, Some(7));
	assert!(
		w.sleeping(app).await,
		"an event nobody can read changes nothing"
	);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn a_new_boot_or_a_410_resumes_from_the_newest_without_replaying(db: PgPool) {
	let w = World::new(db, Some("podgate")).await;
	let app = w.create_app("shop").await;
	assert_eq!(
		w.sleep(app, json!({ "sleep_after_s": 300 })).await.0,
		StatusCode::OK
	);
	let seen = w.agent();
	sqlx::query(
		"UPDATE servers SET podgate_events_boot_id = 'old', podgate_events_seq = 50 WHERE id = $1",
	)
	.bind(w.server)
	.execute(&w.state.db)
	.await
	.unwrap();
	sqlx::query("UPDATE applications SET sleeping = TRUE WHERE id = $1")
		.bind(app)
		.execute(&w.state.db)
		.await
		.unwrap();

	// The agent restarted: its log starts over, and the one idle event in it is not replayed;
	// the containers (none sleeping) are what counts.
	seen.lock().unwrap().answers.push((
		200,
		json!({ "boot_id": "new", "latest": 1, "events": [
			{ "seq": 1, "at": 0, "event": { "kind": "app_idle", "app": format!("podkit-app-{app}") } },
		]}),
	));
	w.pull().await;
	assert_eq!(w.cursor().await, (Some("new".to_owned()), Some(1)));
	assert!(
		!w.sleeping(app).await,
		"the stale flag was repaired from the containers"
	);

	// The position fell out of the agent's log.
	{
		let mut seen = seen.lock().unwrap();
		seen.answers
			.push((410, json!({ "boot_id": "new", "oldest": 900 })));
		seen.answers.push((
			200,
			json!({ "boot_id": "new", "latest": 1500, "events": [] }),
		));
	}
	w.pull().await;
	assert_eq!(seen.lock().unwrap().asked, [50, 1, u64::MAX]);
	assert_eq!(w.cursor().await, (Some("new".to_owned()), Some(1500)));
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn a_server_on_traefik_is_not_asked_for_events(db: PgPool) {
	let w = World::new(db, Some("traefik")).await;
	let seen = w.agent();
	w.pull().await;
	assert!(seen.lock().unwrap().asked.is_empty());
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn an_event_that_cannot_be_applied_keeps_the_position_and_is_read_again(db: PgPool) {
	let w = World::new(db, Some("podgate")).await;
	let app = w.create_app("shop").await;
	assert_eq!(
		w.sleep(app, json!({ "sleep_after_s": 300 })).await.0,
		StatusCode::OK
	);
	let seen = w.agent();
	sqlx::query(
		"UPDATE servers SET podgate_events_boot_id = 'b1', podgate_events_seq = 4 WHERE id = $1",
	)
	.bind(w.server)
	.execute(&w.state.db)
	.await
	.unwrap();
	let batch = json!({ "boot_id": "b1", "latest": 5, "events": [
		{ "seq": 5, "at": 0, "event": { "kind": "app_idle", "app": format!("podkit-app-{app}") } },
	]});
	{
		let mut seen = seen.lock().unwrap();
		seen.answers.push((200, batch.clone()));
		seen.answers.push((200, batch));
	}
	// The database refuses the update, as it would while it is down.
	sqlx::query(
		"CREATE FUNCTION refuse_sleep() RETURNS trigger AS $$ BEGIN RAISE EXCEPTION 'no'; END $$ LANGUAGE plpgsql",
	)
	.execute(&w.state.db)
	.await
	.unwrap();
	sqlx::query(
		"CREATE TRIGGER refuse_sleep BEFORE UPDATE OF sleeping ON applications
		FOR EACH ROW EXECUTE FUNCTION refuse_sleep()",
	)
	.execute(&w.state.db)
	.await
	.unwrap();
	w.pull().await;
	assert_eq!(
		w.cursor().await,
		(Some("b1".to_owned()), Some(4)),
		"the failed event is not skipped"
	);
	assert!(!w.sleeping(app).await);

	sqlx::query("DROP TRIGGER refuse_sleep ON applications")
		.execute(&w.state.db)
		.await
		.unwrap();
	w.pull().await;
	assert_eq!(
		seen.lock().unwrap().asked,
		[4, 4],
		"read again from the same position"
	);
	assert!(w.sleeping(app).await);
	assert_eq!(w.cursor().await.1, Some(5));
}
