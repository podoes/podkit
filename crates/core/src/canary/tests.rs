//! Canary rollouts: the policy and what refuses it, what the deploy hands the agent and does with
//! what the agent says, and the deploy diff. The agent is a fake that plays a script.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::post;
use proto::PodgateEvent;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

use super::{DEFAULT, Patch, Policy, Update};
use crate::change::Change;
use crate::deployments::{self, Deployment, DeploymentStatus};
use crate::ids::{ApplicationId, ProjectId, ServerId, TeamId, UserId};
use crate::jobs::{self, JobFailure, JobKind};
use crate::state::AppState;
use crate::tests::{call, seed_key, state, user_id, user_with_team};

fn policy(step_percent: u32, interval_secs: u32, max_error_permille: u32) -> Policy {
	Policy {
		step_percent,
		interval_secs,
		max_error_permille,
	}
}

fn update(json: &str) -> Update {
	serde_json::from_str(json).unwrap()
}

#[test]
fn an_update_keeps_what_it_leaves_out_and_null_turns_the_canary_off() {
	let current = Some(policy(10, 60, 5));
	assert_eq!(update("{}").apply(current), current);
	assert_eq!(update("{}").apply(None), None);
	assert_eq!(update(r#"{"canary": null}"#).apply(current), None);
	assert_eq!(
		update(r#"{"canary": {"interval_secs": 15}}"#).apply(current),
		Some(policy(10, 15, 5)),
		"the fields left out stay"
	);
	assert_eq!(
		update(r#"{"canary": {}}"#).apply(current),
		current,
		"an empty object changes nothing"
	);
	assert_eq!(
		update(r#"{"canary": {"step_percent": 50}}"#).apply(None),
		Some(policy(
			50,
			DEFAULT.interval_secs,
			DEFAULT.max_error_permille
		)),
		"a canary that was off starts from the defaults"
	);
	assert_eq!(Update::default().canary, Change::Keep);
	assert!(
		serde_json::from_str::<Update>(r#"{"canary": {"step": 10}}"#).is_err(),
		"a misspelt field is refused, not ignored"
	);
	assert_eq!(Patch::default().step_percent, None);
}

#[test]
fn the_limits_follow_podgates() {
	let ok = |p: Policy| p.validate().is_ok();
	assert!(ok(policy(1, 1, 1)));
	assert!(ok(policy(100, 86_400, 1000)));
	assert!(!ok(policy(0, 30, 20)));
	assert!(!ok(policy(101, 30, 20)));
	assert!(!ok(policy(20, 0, 20)));
	assert!(!ok(policy(20, 86_401, 20)));
	assert!(!ok(policy(20, 30, 0)));
	assert!(!ok(policy(20, 30, 1001)));
}

#[test]
fn a_rollout_may_take_every_step_plus_five_minutes() {
	assert_eq!(policy(20, 30, 20).timeout_secs(), 5 * 30 + 300);
	assert_eq!(policy(30, 10, 20).timeout_secs(), 4 * 10 + 300);
	assert_eq!(policy(100, 1, 20).timeout_secs(), 301);
	assert_eq!(policy(1, 60, 20).timeout_secs(), 100 * 60 + 300);
	assert_eq!(
		policy(25, 10, 30).spec(),
		proto::Canary {
			step_percent: 25,
			interval_secs: 10,
			max_error_permille: 30
		}
	);
}

// --- the database ----------------------------------------------------------------------------

/// What the fake agent does with the deploys it is asked for, oldest first.
type Script = Arc<Mutex<VecDeque<Vec<Value>>>>;

struct World {
	state: AppState,
	app: Router,
	db: PgPool,
	token: String,
	team: i64,
	project: i64,
	server: i64,
	script: Script,
	seen: Arc<Mutex<Vec<Value>>>,
	/// The features the fake agent reports.
	features: Arc<Mutex<Vec<String>>>,
}

fn deployed(container: &str) -> Vec<Value> {
	vec![
		json!({ "type": "phase", "phase": "starting" }),
		json!({ "type": "phase", "phase": "health_check" }),
		json!({ "type": "phase", "phase": "canary" }),
		json!({ "type": "phase", "phase": "swapping" }),
		json!({ "type": "deployed", "container_id": container,
			"image": "docker.io/traefik/whoami:v1.10", "commit_sha": null }),
	]
}

fn failed(message: &str) -> Vec<Value> {
	vec![
		json!({ "type": "phase", "phase": "starting" }),
		json!({ "type": "phase", "phase": "canary" }),
		json!({ "type": "failed", "message": message }),
	]
}

impl World {
	/// A team with the local server running `proxy`, and a fake agent on its socket.
	async fn new(db: PgPool, proxy: &str) -> Self {
		let state = state(db.clone());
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
		assert!(s.is_success(), "create project: {s}");
		let (_, servers) = call(
			&app,
			"GET",
			&format!("/api/v1/teams/{team}/servers"),
			Some(&token),
			None,
		)
		.await;
		let server = servers[0]["id"].as_i64().unwrap();
		sqlx::query("UPDATE servers SET ingress_proxy = $2 WHERE id = $1")
			.bind(server)
			.bind(proxy)
			.execute(&db)
			.await
			.unwrap();
		let script: Script = Arc::default();
		let seen = Arc::new(Mutex::new(Vec::new()));
		let (plays, recorder) = (script.clone(), seen.clone());
		let features = Arc::new(Mutex::new(vec![proto::FEATURE_CANARY.to_owned()]));
		let reported = features.clone();
		let agent = Router::new()
			.route(
				"/v1/health",
				axum::routing::get(move || async move {
					axum::Json(proto::Health {
						version: "0.1.0".to_owned(),
						podman_version: "6.0.0".to_owned(),
						features: reported.lock().unwrap().clone(),
						rootless: None,
						egress: None,
						runtimes: Vec::new(),
						default_runtime: None,
						unfiltered_routes: Vec::new(),
					})
				}),
			)
			.route(
				"/v1/deploy",
				post(move |body: Bytes| async move {
					recorder
						.lock()
						.unwrap()
						.push(serde_json::from_slice(&body).unwrap());
					let events = plays.lock().unwrap().pop_front().unwrap_or_default();
					let body = events.iter().fold(String::new(), |mut out, e| {
						out.push_str(&e.to_string());
						out.push('\n');
						out
					});
					([(header::CONTENT_TYPE, "application/x-ndjson")], body).into_response()
				}),
			);
		let listener = tokio::net::UnixListener::bind(&state.config.local_agent_socket).unwrap();
		tokio::spawn(async move { axum::serve(listener, agent).await.unwrap() });
		Self {
			state,
			app,
			db,
			token,
			team,
			project: project["id"].as_i64().unwrap(),
			server,
			script,
			seen,
			features,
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
				"name": slug, "slug": slug, "server_id": self.server, "container_port": 8080,
				"image": "docker.io/traefik/whoami:v1.10",
			})),
		)
		.await;
		assert_eq!(s, StatusCode::OK, "{body}");
		body["id"].as_i64().unwrap()
	}

	async fn canary(&self, app: i64, body: Value) -> (StatusCode, Value) {
		call(
			&self.app,
			"PUT",
			&format!("{}/applications/{app}/canary", self.base()),
			Some(&self.token),
			Some(body),
		)
		.await
	}

	async fn get(&self, app: i64) -> Value {
		let (s, body) = call(
			&self.app,
			"GET",
			&format!("{}/applications/{app}/canary", self.base()),
			Some(&self.token),
			None,
		)
		.await;
		assert_eq!(s, StatusCode::OK, "{body}");
		body
	}

	async fn env(&self, app: i64, key: &str, value: &str) {
		let (s, body) = call(
			&self.app,
			"POST",
			&format!("{}/applications/{app}/env-vars", self.base()),
			Some(&self.token),
			Some(json!({ "key": key, "value": value })),
		)
		.await;
		assert_eq!(s, StatusCode::OK, "{body}");
	}

	async fn stored(&self, id: i64) -> crate::applications::Application {
		crate::applications::find_by_id(&self.db, ApplicationId(id))
			.await
			.unwrap()
			.unwrap()
	}

	async fn user(&self) -> UserId {
		UserId(user_id(&self.db, "alice").await)
	}

	/// Queues a deploy, plays `events` for it, and runs its job the way the worker does.
	async fn deploy(&self, app: i64, events: Vec<Value>) -> (Deployment, Result<(), JobFailure>) {
		self.script.lock().unwrap().push_back(events);
		let queued = deployments::queue(&self.state, &self.stored(app).await, None, None)
			.await
			.unwrap();
		let job = jobs::latest_for(&self.db, JobKind::Deploy, queued.id.0)
			.await
			.unwrap()
			.expect("a deploy job is queued");
		let mut log = self.state.logs.open(job.id).await.unwrap();
		let result =
			deployments::run::run(&self.state, &job, &CancellationToken::new(), &mut log).await;
		log.finish().await;
		if let Err(failure) = &result {
			jobs::fail_target(&self.state, job.kind, job.target_id, failure).await;
		}
		let after = deployments::find_by_id(&self.db, queued.id)
			.await
			.unwrap()
			.unwrap();
		(after, result)
	}

	async fn diff(&self, app: i64) -> (StatusCode, Value) {
		call(
			&self.app,
			"GET",
			&format!("{}/applications/{app}/deploy-diff", self.base()),
			Some(&self.token),
			None,
		)
		.await
	}
}

fn message(body: &Value) -> &str {
	body["error"].as_str().unwrap_or_default()
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn a_canary_is_refused_on_traefik_and_accepted_on_podgate(db: PgPool) {
	let traefik = World::new(db.clone(), "traefik").await;
	let app = traefik.create_app("shop").await;
	let (status, body) = traefik.canary(app, json!({ "canary": {} })).await;
	assert!(!status.is_success(), "{body}");
	assert_eq!(
		message(&body),
		"Canary rollouts need podgate on this server."
	);
	let shown = traefik.get(app).await;
	assert_eq!(shown["canary"], Value::Null);
	assert_eq!(
		shown["refusals"],
		json!(["Canary rollouts need podgate on this server."])
	);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn the_settings_keep_what_a_request_leaves_out(db: PgPool) {
	let w = World::new(db, "podgate").await;
	let app = w.create_app("shop").await;
	let first = w.get(app).await;
	assert_eq!(first["canary"], Value::Null);
	assert_eq!(first["refusals"], json!([]));
	assert_eq!(
		first["defaults"],
		json!({ "step_percent": 20, "interval_secs": 30, "max_error_permille": 20 })
	);

	let (status, body) = w
		.canary(
			app,
			json!({ "canary": { "step_percent": 10, "max_error_permille": 50 } }),
		)
		.await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(
		body["canary"],
		json!({ "step_percent": 10, "interval_secs": 30, "max_error_permille": 50 })
	);
	assert_eq!(body["timeout_secs"], 10 * 30 + 300);

	let (_, body) = w
		.canary(app, json!({ "canary": { "interval_secs": 5 } }))
		.await;
	assert_eq!(
		body["canary"],
		json!({ "step_percent": 10, "interval_secs": 5, "max_error_permille": 50 }),
		"the fields left out stay"
	);
	let (_, body) = w.canary(app, json!({})).await;
	assert_eq!(
		body["canary"]["interval_secs"], 5,
		"an empty request keeps it"
	);

	for bad in [
		json!({ "canary": { "step_percent": 0 } }),
		json!({ "canary": { "step_percent": 101 } }),
		json!({ "canary": { "interval_secs": 0 } }),
		json!({ "canary": { "max_error_permille": 0 } }),
		json!({ "canary": { "max_error_permille": 1001 } }),
		json!({ "canary": { "speed": 3 } }),
	] {
		let (status, body) = w.canary(app, bad.clone()).await;
		assert!(!status.is_success(), "{bad}: {body}");
	}
	assert_eq!(
		w.get(app).await["canary"]["step_percent"],
		10,
		"a refused change stores nothing"
	);

	let (_, body) = w.canary(app, json!({ "canary": null })).await;
	assert_eq!(body["canary"], Value::Null);
	let audited: i64 =
		sqlx::query_scalar("SELECT COUNT(*) FROM audit_events WHERE action = 'app.canary'")
			.fetch_one(&w.db)
			.await
			.unwrap();
	assert_eq!(audited, 3, "turned on, one field changed, turned off");
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn a_canary_and_what_it_cannot_run_with_exclude_each_other(db: PgPool) {
	let w = World::new(db, "podgate").await;
	let app = w.create_app("shop").await;
	let user = w.user().await;
	let (team, project, id) = (TeamId(w.team), ProjectId(w.project), ApplicationId(app));

	sqlx::query("UPDATE applications SET sleep_after_s = 300 WHERE id = $1")
		.bind(app)
		.execute(&w.db)
		.await
		.unwrap();
	let (status, body) = w.canary(app, json!({ "canary": {} })).await;
	assert!(!status.is_success());
	assert_eq!(
		message(&body),
		"Canary rollouts and sleeping when idle cannot be combined."
	);
	sqlx::query("UPDATE applications SET sleep_after_s = NULL WHERE id = $1")
		.bind(app)
		.execute(&w.db)
		.await
		.unwrap();

	crate::volumes::seed(&w.db, id, "/data").await.unwrap();
	let (status, body) = w.canary(app, json!({ "canary": {} })).await;
	assert!(!status.is_success());
	assert!(message(&body).contains("side by side"), "{body}");
	sqlx::query("INSERT INTO application_replicas (application_id, replicas) VALUES ($1, 2)")
		.bind(app)
		.execute(&w.db)
		.await
		.unwrap();
	assert_eq!(
		w.canary(app, json!({ "canary": {} })).await.0,
		StatusCode::OK,
		"copies that share the volume roll side by side"
	);
	sqlx::query("DELETE FROM application_replicas WHERE application_id = $1")
		.bind(app)
		.execute(&w.db)
		.await
		.unwrap();
	w.canary(app, json!({ "canary": null })).await;
	sqlx::query("DELETE FROM volume_mounts WHERE application_id = $1")
		.bind(app)
		.execute(&w.db)
		.await
		.unwrap();

	assert_eq!(
		w.canary(app, json!({ "canary": {} })).await.0,
		StatusCode::OK
	);
	let err = crate::sleep::set(
		&w.state,
		user,
		team,
		project,
		id,
		crate::sleep::Update {
			sleep_after_s: Change::Set(300),
			..Default::default()
		},
	)
	.await
	.unwrap_err();
	assert_eq!(
		err.to_string(),
		"Sleeping when idle and canary rollouts cannot be combined."
	);
	let err = crate::failover::set(
		&w.state,
		user,
		team,
		project,
		id,
		crate::failover::Mode::Auto,
	)
	.await
	.unwrap_err();
	assert!(
		err.to_string()
			.contains("Canary rollouts and automatic failover cannot be combined."),
		"{err}"
	);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn a_server_cannot_go_back_to_traefik_while_an_application_has_a_canary_on_it(db: PgPool) {
	let w = World::new(db, "podgate").await;
	let app = w.create_app("shop").await;
	assert_eq!(
		w.canary(app, json!({ "canary": {} })).await.0,
		StatusCode::OK
	);
	let user = w.user().await;
	let switch = || {
		crate::servers::service::set_ingress_proxy(
			&w.state,
			user,
			TeamId(w.team),
			ServerId(w.server),
			Some(proto::Proxy::Traefik),
		)
	};
	assert_eq!(
		switch().await.unwrap_err().to_string(),
		"Turn off canary rollouts on this server's applications before switching it to Traefik."
	);
	let proxy: Option<String> =
		sqlx::query_scalar("SELECT ingress_proxy FROM servers WHERE id = $1")
			.bind(w.server)
			.fetch_one(&w.db)
			.await
			.unwrap();
	assert_eq!(proxy.as_deref(), Some("podgate"));
	w.canary(app, json!({ "canary": null })).await;
	switch().await.unwrap();
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn the_agent_is_told_the_policy_only_for_a_routed_application_with_one(db: PgPool) {
	let w = World::new(db, "podgate").await;
	let app = w.create_app("shop").await;
	let spec = |app: i64| {
		let (w, app) = (&w, app);
		async move {
			let deployment = deployments::queue(&w.state, &w.stored(app).await, None, None)
				.await
				.unwrap();
			let server = crate::servers::find(&w.db, ServerId(w.server))
				.await
				.unwrap()
				.unwrap();
			deployments::run::build_spec(&w.state, &w.stored(app).await, &deployment, &server)
				.await
				.unwrap_or_else(|_| panic!("spec"))
				.0
		}
	};
	assert_eq!(spec(app).await.canary, None);
	w.canary(
		app,
		json!({ "canary": { "step_percent": 25, "interval_secs": 10 } }),
	)
	.await;
	assert_eq!(
		spec(app).await.canary,
		Some(proto::Canary {
			step_percent: 25,
			interval_secs: 10,
			max_error_permille: 20
		})
	);
	w.canary(app, json!({ "canary": null })).await;
	assert_eq!(spec(app).await.canary, None);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn a_deploy_claimed_without_a_policy_stays_plain_when_one_is_set_before_it_builds(
	db: PgPool,
) {
	let w = World::new(db, "podgate").await;
	let (rollout, plain) = (w.create_app("rollout").await, w.create_app("plain").await);
	let slow = json!({ "canary": { "step_percent": 5, "interval_secs": 300 } });
	assert_eq!(w.canary(rollout, slow.clone()).await.0, StatusCode::OK);
	let queue = |app: i64| {
		let w = &w;
		async move {
			deployments::queue(&w.state, &w.stored(app).await, None, None)
				.await
				.unwrap()
		}
	};
	let (d_rollout, d_plain) = (queue(rollout).await, queue(plain).await);
	let first = jobs::worker::claim(&w.db, 2, 1).await.unwrap().unwrap();
	let second = jobs::worker::claim(&w.db, 2, 1).await.unwrap().unwrap();
	assert_eq!(
		(first.target_id, second.target_id),
		(d_rollout.id.0, d_plain.id.0)
	);

	// A policy set while the plain deploy is still building would make two rollouts of one server.
	assert_eq!(w.canary(plain, slow).await.0, StatusCode::OK);
	let server = crate::servers::find(&w.db, ServerId(w.server))
		.await
		.unwrap()
		.unwrap();
	let spec = |app: i64, deployment: Deployment| {
		let (w, server) = (&w, &server);
		async move {
			deployments::run::build_spec(&w.state, &w.stored(app).await, &deployment, server)
				.await
				.unwrap_or_else(|_| panic!("spec"))
				.0
		}
	};
	assert_eq!(
		spec(plain, d_plain).await.canary,
		None,
		"the deploy was claimed without a policy and finishes as a plain deploy"
	);
	assert!(
		!jobs::worker::deploy_limit(&w.state, &second).await.canary,
		"a plain deploy keeps the plain deadline"
	);
	assert!(
		spec(rollout, d_rollout).await.canary.is_some(),
		"the deploy claimed with a policy rolls out"
	);
	assert!(jobs::worker::deploy_limit(&w.state, &first).await.canary);

	// The policy is there for the next deploy of the application.
	sqlx::query("UPDATE jobs SET status = 'succeeded' WHERE id = $1")
		.bind(second.id)
		.execute(&w.db)
		.await
		.unwrap();
	let next = queue(plain).await;
	assert!(spec(plain, next).await.canary.is_some());
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn a_rollout_keeps_its_place_when_its_policy_is_cleared_while_it_runs(db: PgPool) {
	let w = World::new(db, "podgate").await;
	let slow = json!({ "canary": { "step_percent": 5, "interval_secs": 300 } });
	let (one, two) = (w.create_app("one").await, w.create_app("two").await);
	for app in [one, two] {
		assert_eq!(w.canary(app, slow.clone()).await.0, StatusCode::OK);
	}
	let queue = |app: i64| {
		let w = &w;
		async move {
			deployments::queue(&w.state, &w.stored(app).await, None, None)
				.await
				.unwrap()
				.id
				.0
		}
	};
	let (d_one, d_two) = (queue(one).await, queue(two).await);
	let first = jobs::worker::claim(&w.db, 2, 1).await.unwrap().unwrap();
	assert_eq!(first.target_id, d_one);

	// The rollout of `one` runs at the agent whatever the application's policy says now.
	assert_eq!(
		w.canary(one, json!({ "canary": null })).await.0,
		StatusCode::OK
	);
	assert!(
		jobs::worker::claim(&w.db, 2, 1).await.unwrap().is_none(),
		"a second rollout started on a server that still runs one"
	);
	sqlx::query("UPDATE jobs SET status = 'succeeded' WHERE id = $1")
		.bind(first.id)
		.execute(&w.db)
		.await
		.unwrap();
	let second = jobs::worker::claim(&w.db, 2, 1).await.unwrap().unwrap();
	assert_eq!(second.target_id, d_two);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn a_canary_deploy_job_gets_the_deploy_deadline_plus_the_policys_own_timeout(db: PgPool) {
	let w = World::new(db, "podgate").await;
	let app = w.create_app("shop").await;
	let limit_of = |app: i64| {
		let w = &w;
		async move {
			let queued = deployments::queue(&w.state, &w.stored(app).await, None, None)
				.await
				.unwrap();
			let job = jobs::latest_for(&w.db, JobKind::Deploy, queued.id.0)
				.await
				.unwrap()
				.unwrap();
			jobs::worker::deploy_limit(&w.state, &job).await
		}
	};
	let plain = limit_of(app).await;
	assert_eq!(plain.after, std::time::Duration::from_secs(3600));
	assert!(!plain.canary);

	// 5 % every 300 s needs 6300 s of rollout: more than the 3600 s of a plain deploy.
	let (status, _) = w
		.canary(
			app,
			json!({ "canary": { "step_percent": 5, "interval_secs": 300 } }),
		)
		.await;
	assert_eq!(status, StatusCode::OK);
	let canary = limit_of(app).await;
	assert_eq!(canary.after, std::time::Duration::from_mins(165));
	assert!(canary.canary);
}

#[test]
fn a_ramp_longer_than_a_day_is_refused_with_the_way_out() {
	let ok = |p: Policy| p.validate().is_ok();
	assert!(ok(policy(1, 864, 20)), "exactly 24 hours");
	assert!(ok(policy(100, 86_400, 20)), "one step of a day");
	assert!(ok(policy(5, 300, 20)), "the usual rollout");
	assert!(!ok(policy(1, 865, 20)));
	assert!(!ok(policy(1, 86_400, 20)), "a hundred days");
	let message = policy(1, 86_400, 20).check_ramp().unwrap_err();
	assert_eq!(
		message,
		"This canary would take 8640000 seconds to reach 100 percent (100 steps of 86400 seconds); at most 86400 seconds (24 hours) are allowed. Raise the step or shorten the interval."
	);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn two_canary_apps_leave_a_place_for_a_plain_deploy_and_a_stored_long_ramp_fails_its_deploy(
	db: PgPool,
) {
	let w = World::new(db, "podgate").await;
	let queue = |app: i64| {
		let w = &w;
		async move {
			deployments::queue(&w.state, &w.stored(app).await, None, None)
				.await
				.unwrap()
				.id
				.0
		}
	};
	let (one, two, plain) = (
		w.create_app("one").await,
		w.create_app("two").await,
		w.create_app("plain").await,
	);
	for app in [one, two] {
		let (status, _) = w
			.canary(
				app,
				json!({ "canary": { "step_percent": 5, "interval_secs": 300 } }),
			)
			.await;
		assert_eq!(status, StatusCode::OK);
	}
	let (d_one, d_two, d_plain) = (queue(one).await, queue(two).await, queue(plain).await);

	let first = jobs::worker::claim(&w.db, 2, 1).await.unwrap().unwrap();
	assert_eq!(first.target_id, d_one);
	// The second canary waits; the plain deploy takes the second place.
	let second = jobs::worker::claim(&w.db, 2, 1).await.unwrap().unwrap();
	assert_eq!(second.target_id, d_plain);
	assert!(jobs::worker::claim(&w.db, 2, 1).await.unwrap().is_none());
	// When the first rollout ends the second canary may run.
	sqlx::query("UPDATE jobs SET status = 'succeeded' WHERE id = $1")
		.bind(first.id)
		.execute(&w.db)
		.await
		.unwrap();
	let third = jobs::worker::claim(&w.db, 2, 1).await.unwrap().unwrap();
	assert_eq!(third.target_id, d_two);

	// A policy stored before the cap fails its deploy with the way out, not silently shortened.
	sqlx::query("UPDATE applications SET canary = $2 WHERE id = $1")
		.bind(one)
		.bind(sqlx::types::Json(policy(1, 86_400, 20)))
		.execute(&w.db)
		.await
		.unwrap();
	let (deployment, result) = w.deploy(one, deployed("c-1")).await;
	assert!(matches!(
		&result,
		Err(JobFailure::Failed(m)) if m.starts_with("This canary would take 8640000 seconds")
	));
	assert_eq!(deployment.status, DeploymentStatus::Failed);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn two_claimers_at_the_same_instant_start_only_one_canary_deploy_of_a_server(db: PgPool) {
	let w = World::new(db, "podgate").await;
	for slug in ["one", "two"] {
		let app = w.create_app(slug).await;
		let (status, _) = w
			.canary(
				app,
				json!({ "canary": { "step_percent": 5, "interval_secs": 300 } }),
			)
			.await;
		assert_eq!(status, StatusCode::OK);
		deployments::queue(&w.state, &w.stored(app).await, None, None)
			.await
			.unwrap();
	}
	let barrier = Arc::new(tokio::sync::Barrier::new(2));
	let claimers: Vec<_> = (1..=2_i64)
		.map(|instance| {
			let (db, barrier) = (w.db.clone(), barrier.clone());
			tokio::spawn(async move {
				barrier.wait().await;
				jobs::worker::claim(&db, 2, instance).await.unwrap()
			})
		})
		.collect();
	let mut started = 0;
	for claimer in claimers {
		started += usize::from(claimer.await.unwrap().is_some());
	}
	assert_eq!(started, 1, "two canary deploys of one server were started");
	let running: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM jobs WHERE status = 'running'")
		.fetch_one(&w.db)
		.await
		.unwrap();
	assert_eq!(running, 1);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn a_rolled_back_canary_fails_its_deployment_and_leaves_the_running_one(db: PgPool) {
	let w = World::new(db, "podgate").await;
	let app = w.create_app("shop").await;
	let (first, result) = w.deploy(app, deployed("c-1")).await;
	result.unwrap();
	assert_eq!(first.status, DeploymentStatus::Running);

	w.canary(
		app,
		json!({ "canary": { "step_percent": 20, "interval_secs": 30 } }),
	)
	.await;
	let (second, result) = w
		.deploy(
			app,
			failed("Canary rolled back: 45\u{2030} errors, limit 20\u{2030}"),
		)
		.await;
	assert!(matches!(&result, Err(JobFailure::Failed(m)) if m.starts_with("Canary rolled back")));
	assert_eq!(second.status, DeploymentStatus::Failed);
	assert_eq!(
		second.error_message.as_deref(),
		Some("Canary rolled back: 45\u{2030} errors, limit 20\u{2030}")
	);
	let still = deployments::find_by_id(&w.db, first.id)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(
		still.status,
		DeploymentStatus::Running,
		"the old release keeps serving"
	);
	assert_eq!(
		w.seen.lock().unwrap()[1]["canary"],
		json!({ "step_percent": 20, "interval_secs": 30, "max_error_permille": 20 }),
		"the agent was told the policy"
	);

	let (third, result) = w.deploy(app, deployed("c-3")).await;
	result.unwrap();
	assert_eq!(third.status, DeploymentStatus::Running);
	let first = deployments::find_by_id(&w.db, first.id)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(
		first.status,
		DeploymentStatus::Stopped,
		"a promoted canary replaces it"
	);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn podgates_canary_events_are_harmless_for_any_deployment(db: PgPool) {
	let w = World::new(db, "podgate").await;
	let server = crate::servers::find(&w.db, ServerId(w.server))
		.await
		.unwrap()
		.unwrap();
	let regressed = |app: &str, revision: &str| PodgateEvent::CanaryRegressed {
		app: app.to_owned(),
		revision: revision.to_owned(),
		error_permille: 80,
	};
	let events = [
		regressed("podkit-app-999", "d-1c"),
		regressed("podkit-app-999", "d-1c"),
		regressed("podkit-stack-3-web", "d-2c"),
		PodgateEvent::RevisionDrained {
			app: "podkit-app-999".to_owned(),
			revision: "d-1".to_owned(),
		},
	];
	for event in &events {
		crate::sleep::events::dispatch(&w.state, &server, event)
			.await
			.unwrap_or_else(|e| panic!("{event:?}: {e}"));
	}
}

// --- the deploy diff -------------------------------------------------------------------------

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn the_diff_names_what_changed_and_never_a_value(db: PgPool) {
	let w = World::new(db, "podgate").await;
	let app = w.create_app("shop").await;
	w.env(app, "DATABASE_URL", "postgres://user:hunter2-old@db/app")
		.await;
	w.env(app, "API_KEY", "sk-live-unchanged").await;
	w.env(app, "OLD_FLAG", "yes").await;

	let (status, before) = w.diff(app).await;
	assert_eq!(status, StatusCode::OK, "{before}");
	assert_eq!(before["previous"], Value::Null);
	assert_eq!(
		before["env"],
		json!({ "added": ["API_KEY", "DATABASE_URL", "OLD_FLAG"], "removed": [], "changed": [] }),
		"before the first deploy everything is new"
	);

	let (first, result) = w.deploy(app, deployed("c-1")).await;
	result.unwrap();
	let (_, quiet) = w.diff(app).await;
	assert_eq!(quiet["previous"]["deployment"], first.id.0);
	assert_eq!(
		quiet["env"],
		json!({ "added": [], "removed": [], "changed": [] })
	);
	assert_eq!(quiet["settings"], json!([]));
	assert_eq!(quiet["source_was"], Value::Null);

	w.env(app, "DATABASE_URL", "postgres://user:hunter2-new@db/app")
		.await;
	w.env(app, "NEW_TOKEN", "tok-brand-new").await;
	let (_, env) = call(
		&w.app,
		"GET",
		&format!("{}/applications/{app}/env-vars", w.base()),
		Some(&w.token),
		None,
	)
	.await;
	let old_flag = env
		.as_array()
		.unwrap()
		.iter()
		.find(|e| e["key"] == "OLD_FLAG")
		.unwrap()["id"]
		.as_i64()
		.unwrap();
	let (s, _) = call(
		&w.app,
		"DELETE",
		&format!("{}/applications/{app}/env-vars/{old_flag}", w.base()),
		Some(&w.token),
		None,
	)
	.await;
	assert!(s.is_success());
	sqlx::query("INSERT INTO application_replicas (application_id, replicas) VALUES ($1, 3)")
		.bind(app)
		.execute(&w.db)
		.await
		.unwrap();
	sqlx::query("UPDATE applications SET memory_limit_mb = 256 WHERE id = $1")
		.bind(app)
		.execute(&w.db)
		.await
		.unwrap();
	w.canary(
		app,
		json!({ "canary": { "step_percent": 50, "interval_secs": 10 } }),
	)
	.await;

	let (status, after) = w.diff(app).await;
	assert_eq!(status, StatusCode::OK, "{after}");
	assert_eq!(
		after["env"],
		json!({ "added": ["NEW_TOKEN"], "removed": ["OLD_FLAG"], "changed": ["DATABASE_URL"] })
	);
	let setting = |name: &str| -> Value {
		after["settings"]
			.as_array()
			.unwrap()
			.iter()
			.find(|c| c["name"] == name)
			.cloned()
			.unwrap_or(Value::Null)
	};
	assert_eq!(
		setting("replicas"),
		json!({ "name": "replicas", "from": "1", "to": "3 (surge 1, unavailable 0)" })
	);
	assert_eq!(
		setting("memory limit"),
		json!({ "name": "memory limit", "from": "none", "to": "256 MB" })
	);
	assert_eq!(
		setting("canary"),
		json!({ "name": "canary", "from": "off", "to": "50% every 10s, limit 20\u{2030}" })
	);
	assert_eq!(
		setting("domains"),
		Value::Null,
		"an unchanged setting is not listed"
	);
	assert_eq!(
		after["canary"],
		json!({ "step_percent": 50, "interval_secs": 10, "max_error_permille": 20 })
	);

	let everything = format!("{before}{quiet}{after}");
	for secret in [
		"hunter2-old",
		"hunter2-new",
		"sk-live-unchanged",
		"tok-brand-new",
		"postgres://",
	] {
		assert!(!everything.contains(secret), "{secret} leaked");
	}
	let stored: String =
		sqlx::query_scalar("SELECT deployed_config::text FROM deployments WHERE id = $1")
			.bind(first.id)
			.fetch_one(&w.db)
			.await
			.unwrap();
	for secret in ["hunter2-old", "sk-live-unchanged", "postgres://"] {
		assert!(!stored.contains(secret), "{secret} was stored");
	}
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn the_diff_is_the_teams_alone(db: PgPool) {
	let w = World::new(db, "podgate").await;
	let app = w.create_app("shop").await;
	let (other, _) = user_with_team(&w.app, "mallory").await;
	let (status, body) = call(
		&w.app,
		"GET",
		&format!("{}/applications/{app}/deploy-diff", w.base()),
		Some(&other),
		None,
	)
	.await;
	assert!(!status.is_success(), "{body}");
	let (status, _) = call(
		&w.app,
		"GET",
		&format!("{}/applications/{app}/deploy-diff", w.base()),
		None,
		None,
	)
	.await;
	assert!(!status.is_success(), "{status}");
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn a_canary_needs_an_agent_that_runs_it(db: PgPool) {
	let w = World::new(db, "podgate").await;
	let app = w.create_app("shop").await;
	w.features.lock().unwrap().clear();
	let (status, body) = w.canary(app, json!({ "canary": {} })).await;
	assert!(!status.is_success(), "{body}");
	assert_eq!(message(&body), super::NEEDS_NEWER_AGENT);
	assert_eq!(w.get(app).await["canary"], Value::Null);

	// An application whose agent was replaced by an older one is not deployed with it: the old
	// agent would ignore the policy and promote at once.
	w.features
		.lock()
		.unwrap()
		.push(proto::FEATURE_CANARY.to_owned());
	assert_eq!(
		w.canary(app, json!({ "canary": {} })).await.0,
		StatusCode::OK
	);
	w.features.lock().unwrap().clear();
	let (deployment, result) = w.deploy(app, deployed("c-1")).await;
	assert!(
		matches!(&result, Err(JobFailure::Failed(m)) if m == super::NEEDS_NEWER_AGENT),
		"{result:?}"
	);
	assert_eq!(deployment.status, DeploymentStatus::Failed);
	assert!(
		w.seen.lock().unwrap().is_empty(),
		"no deploy was sent to the old agent"
	);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn a_canary_application_cannot_gain_a_volume_it_cannot_share(db: PgPool) {
	let w = World::new(db, "podgate").await;
	let app = w.create_app("shop").await;
	assert_eq!(
		w.canary(app, json!({ "canary": {} })).await.0,
		StatusCode::OK
	);
	let add = |path: &'static str| {
		call(
			&w.app,
			"POST",
			format!("{}/applications/{app}/volumes", w.base()).leak(),
			Some(&w.token),
			Some(json!({ "mount_path": path })),
		)
	};
	let (status, body) = add("/data").await;
	assert!(!status.is_success(), "{body}");
	assert_eq!(message(&body), super::SIDE_BY_SIDE);
	let volumes: i64 =
		sqlx::query_scalar("SELECT COUNT(*) FROM volume_mounts WHERE application_id = $1")
			.bind(app)
			.fetch_one(&w.db)
			.await
			.unwrap();
	assert_eq!(volumes, 0);

	// Copies that share their volumes roll side by side: the volume is fine, and dropping to one
	// copy is then refused, because the volume would be the only container's.
	sqlx::query("INSERT INTO application_replicas (application_id, replicas, shared_volumes) VALUES ($1, 2, TRUE)")
		.bind(app)
		.execute(&w.db)
		.await
		.unwrap();
	let (status, body) = add("/data").await;
	assert!(status.is_success(), "{body}");
	let user = w.user().await;
	let one = crate::replicas::ReplicaConfig {
		replicas: 1,
		shared_volumes: true,
		..crate::replicas::ReplicaConfig::default()
	};
	let err = crate::replicas::service::save(
		&w.state,
		user,
		TeamId(w.team),
		ProjectId(w.project),
		ApplicationId(app),
		&one,
	)
	.await
	.unwrap_err();
	assert_eq!(err.to_string(), super::SIDE_BY_SIDE);
	w.canary(app, json!({ "canary": null })).await;
	crate::replicas::service::save(
		&w.state,
		user,
		TeamId(w.team),
		ProjectId(w.project),
		ApplicationId(app),
		&one,
	)
	.await
	.unwrap();
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn a_canary_is_refused_with_automatic_failover_or_an_edge(db: PgPool) {
	let w = World::new(db, "podgate").await;
	let app = w.create_app("shop").await;
	sqlx::query("UPDATE applications SET failover = 'auto' WHERE id = $1")
		.bind(app)
		.execute(&w.db)
		.await
		.unwrap();
	let (status, body) = w.canary(app, json!({ "canary": {} })).await;
	assert!(!status.is_success());
	assert_eq!(
		message(&body),
		"Canary rollouts and automatic failover cannot be combined."
	);
	sqlx::query("UPDATE applications SET failover = 'off' WHERE id = $1")
		.bind(app)
		.execute(&w.db)
		.await
		.unwrap();

	let edge = crypto::generate_id();
	let key = seed_key(&w.db, w.team, "edge-key").await;
	sqlx::query(
		"INSERT INTO servers (id, team_id, name, hostname, ssh_user, ssh_key_id, podman_socket_path,
			is_local, status, agent_version)
		VALUES ($1, $2, 'edge', '203.0.113.9', 'root', $3, '/run/podman.sock', FALSE, 'active', '0.0.9')",
	)
	.bind(edge)
	.bind(w.team)
	.bind(key)
	.execute(&w.db)
	.await
	.unwrap();
	sqlx::query("UPDATE applications SET edge_server_id = $2 WHERE id = $1")
		.bind(app)
		.bind(edge)
		.execute(&w.db)
		.await
		.unwrap();
	let (status, body) = w.canary(app, json!({ "canary": {} })).await;
	assert!(!status.is_success());
	assert_eq!(
		message(&body),
		"Canary rollouts need the application to be served by its own server's proxy."
	);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn the_diff_reads_the_source_from_the_application_not_from_what_the_agent_reported(
	db: PgPool,
) {
	let w = World::new(db, "podgate").await;
	let app = w.create_app("shop").await;
	// A pull makes the agent report the digest reference, not the tag the owner configured.
	let digest = "docker.io/traefik/whoami@sha256:0000000000000000000000000000000000000000000000000000000000000001";
	let events = vec![
		json!({ "type": "phase", "phase": "starting" }),
		json!({ "type": "deployed", "container_id": "c-1", "image": digest, "commit_sha": null }),
	];
	let (first, result) = w.deploy(app, events).await;
	result.unwrap();
	assert_eq!(first.image_tag.as_deref(), Some(digest));
	let (_, quiet) = w.diff(app).await;
	assert_eq!(quiet["source"], "docker.io/traefik/whoami:v1.10");
	assert_eq!(quiet["source_was"], Value::Null, "{quiet}");

	// Changing the configured image is a change.
	sqlx::query("UPDATE applications SET image = 'docker.io/traefik/whoami:v1.11' WHERE id = $1")
		.bind(app)
		.execute(&w.db)
		.await
		.unwrap();
	let (_, moved) = w.diff(app).await;
	assert_eq!(moved["source"], "docker.io/traefik/whoami:v1.11");
	assert_eq!(moved["source_was"], "docker.io/traefik/whoami:v1.10");
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn the_diff_of_a_git_application_is_quiet_after_its_build_and_names_a_new_branch(db: PgPool) {
	let w = World::new(db, "podgate").await;
	let (s, body) = call(
		&w.app,
		"POST",
		&format!("{}/applications", w.base()),
		Some(&w.token),
		Some(json!({
			"name": "api", "slug": "api", "server_id": w.server, "container_port": 8080,
			"repo_url": "https://example.com/acme/api.git", "git_ref": "main",
		})),
	)
	.await;
	assert_eq!(s, StatusCode::OK, "{body}");
	let app = body["id"].as_i64().unwrap();
	// The agent reports the tag it built and the commit.
	let events = vec![
		json!({ "type": "phase", "phase": "starting" }),
		json!({ "type": "deployed", "container_id": "c-1", "image": "podkit-app-1:abc1234",
			"commit_sha": "abc1234abc1234abc1234abc1234abc1234abc12" }),
	];
	let (_, result) = w.deploy(app, events).await;
	result.unwrap();
	let (status, quiet) = w.diff(app).await;
	assert_eq!(status, StatusCode::OK, "{quiet}");
	assert_eq!(quiet["source"], "https://example.com/acme/api.git at main");
	assert_eq!(quiet["source_was"], Value::Null, "{quiet}");

	sqlx::query("UPDATE applications SET git_ref = 'release' WHERE id = $1")
		.bind(app)
		.execute(&w.db)
		.await
		.unwrap();
	let (_, moved) = w.diff(app).await;
	assert_eq!(
		moved["source"],
		"https://example.com/acme/api.git at release"
	);
	assert_eq!(
		moved["source_was"],
		"https://example.com/acme/api.git at main"
	);
}
