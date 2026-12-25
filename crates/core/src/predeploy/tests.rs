//! The pre-deploy setting, and which deploys hand the command to the agent. The agent is a fake
//! that plays a script.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::post;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

use super::State;
use crate::applications::Application;
use crate::deployments::{self, Deployment, DeploymentStatus};
use crate::ids::{ApplicationId, UserId};
use crate::jobs::{self, JobFailure, JobKind};
use crate::secret_providers::redact::Redactor;
use crate::state::AppState;
use crate::tests::{call, state, user_id, user_with_team};

struct World {
	state: AppState,
	app: Router,
	db: PgPool,
	token: String,
	base: String,
	server: i64,
	script: Arc<Mutex<VecDeque<Vec<Value>>>>,
	seen: Arc<Mutex<Vec<Value>>>,
	/// The features the fake agent reports.
	features: Arc<Mutex<Vec<String>>>,
}

fn phase(name: &str) -> Value {
	json!({ "type": "phase", "phase": name })
}

fn deployed() -> Value {
	json!({ "type": "deployed", "container_id": "c",
		"image": "docker.io/traefik/whoami@sha256:one", "commit_sha": null })
}

fn passes() -> Vec<Value> {
	vec![phase("predeploy"), phase("starting"), deployed()]
}

fn plain() -> Vec<Value> {
	vec![phase("starting"), deployed()]
}

impl World {
	async fn new(db: PgPool) -> Self {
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
		let script: Arc<Mutex<VecDeque<Vec<Value>>>> = Arc::default();
		let seen = Arc::new(Mutex::new(Vec::new()));
		let (plays, recorder) = (script.clone(), seen.clone());
		let features = Arc::new(Mutex::new(vec![proto::FEATURE_PREDEPLOY.to_owned()]));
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
			base: format!(
				"/api/v1/teams/{team}/projects/{}",
				project["id"].as_i64().unwrap()
			),
			state,
			app,
			db,
			token,
			server,
			script,
			seen,
			features,
		}
	}

	async fn send(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
		call(
			&self.app,
			method,
			&format!("{}{path}", self.base),
			Some(&self.token),
			body,
		)
		.await
	}

	async fn create_app(&self, command: &str) -> i64 {
		let (s, body) = self
			.send(
				"POST",
				"/applications",
				Some(json!({
					"name": "shop", "slug": "shop", "server_id": self.server,
					"container_port": 8080, "image": "docker.io/traefik/whoami:v1.10",
				})),
			)
			.await;
		assert_eq!(s, StatusCode::OK, "{body}");
		let app = body["id"].as_i64().unwrap();
		if !command.is_empty() {
			let (s, body) = self.set(app, json!({ "command": command })).await;
			assert_eq!(s, StatusCode::OK, "{body}");
		}
		app
	}

	async fn set(&self, app: i64, body: Value) -> (StatusCode, Value) {
		self.send("PUT", &format!("/applications/{app}/predeploy"), Some(body))
			.await
	}

	async fn stored(&self, app: i64) -> Application {
		crate::applications::find_by_id(&self.db, ApplicationId(app))
			.await
			.unwrap()
			.unwrap()
	}

	/// Runs the job of `queued` the way the worker does, with the agent playing `events`.
	async fn run(
		&self,
		queued: Deployment,
		events: Vec<Value>,
	) -> (Deployment, Result<(), JobFailure>, String) {
		self.script.lock().unwrap().push_back(events);
		let job = jobs::latest_for(&self.db, JobKind::Deploy, queued.id.0)
			.await
			.unwrap()
			.expect("a deploy job is queued");
		let mut log = self.state.logs.open(job.id).await.unwrap();
		let redactor = Redactor::default();
		redactor.add("s3cr3t-password");
		log.redact_with(redactor);
		let result =
			deployments::run::run(&self.state, &job, &CancellationToken::new(), &mut log).await;
		log.finish().await;
		if let Err(failure) = &result {
			jobs::fail_target(&self.state, job.kind, job.target_id, failure).await;
		}
		sqlx::query("UPDATE jobs SET status = 'succeeded' WHERE id = $1")
			.bind(job.id)
			.execute(&self.db)
			.await
			.unwrap();
		let after = deployments::find_by_id(&self.db, queued.id)
			.await
			.unwrap()
			.unwrap();
		let written = std::fs::read_to_string(self.state.logs.path(job.id)).unwrap();
		(after, result, written)
	}

	async fn deploy(&self, app: i64, events: Vec<Value>) -> (Deployment, Result<(), JobFailure>) {
		let queued = deployments::queue(&self.state, &self.stored(app).await, None, None)
			.await
			.unwrap();
		let (after, result, _) = self.run(queued, events).await;
		(after, result)
	}

	/// The command of each deploy the agent was sent, `null` for none.
	fn sent(&self) -> Vec<Value> {
		self.seen
			.lock()
			.unwrap()
			.iter()
			.map(|spec| spec["predeploy"].clone())
			.collect()
	}

	async fn state_of(&self, d: &Deployment) -> Option<State> {
		sqlx::query_scalar("SELECT predeploy FROM deployments WHERE id = $1")
			.bind(d.id)
			.fetch_one(&self.db)
			.await
			.unwrap()
	}
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn the_setting_round_trips_and_refuses_what_the_agent_could_not_run(db: PgPool) {
	let w = World::new(db).await;
	let app = w.create_app("").await;
	let path = format!("/applications/{app}/predeploy");
	let (_, fresh) = w.send("GET", &path, None).await;
	assert_eq!(fresh, json!({ "command": "", "timeout_secs": 600 }));

	let (s, set) = w
		.set(
			app,
			json!({ "command": "PGPASSWORD=hunter2 sqlx migrate run" }),
		)
		.await;
	assert_eq!(s, StatusCode::OK, "{set}");
	let (_, set) = w.set(app, json!({ "timeout_secs": 3600 })).await;
	assert_eq!(
		set,
		json!({ "command": "PGPASSWORD=hunter2 sqlx migrate run", "timeout_secs": 3600 })
	);

	for body in [
		json!({ "timeout_secs": 0 }),
		json!({ "timeout_secs": 3601 }),
		json!({ "command": "a\u{0}b" }),
		json!({ "command": "x".repeat(4097) }),
		json!({ "comand": "typo" }),
	] {
		let (s, answer) = w.set(app, body.clone()).await;
		assert!(s.is_client_error(), "{body} was accepted: {answer}");
	}
	let (_, kept) = w.send("GET", &path, None).await;
	assert_eq!(kept, set);

	let (_, cleared) = w.set(app, json!({ "command": "  " })).await;
	assert_eq!(cleared, json!({ "command": "", "timeout_secs": 3600 }));

	let audit: String = sqlx::query_scalar(
		"SELECT string_agg(diff::text, ' ') FROM audit_events WHERE action = 'app.predeploy'",
	)
	.fetch_one(&w.db)
	.await
	.unwrap();
	assert!(!audit.contains("hunter2"), "{audit}");

	let (other, _) = user_with_team(&w.app, "bob").await;
	for method in ["GET", "PUT"] {
		let (s, _) = call(
			&w.app,
			method,
			&format!("{}{path}", w.base),
			Some(&other),
			Some(json!({ "command": "id" })),
		)
		.await;
		assert!(
			s.is_client_error(),
			"{method} answered another team with {s}"
		);
	}
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn a_new_release_runs_the_command_and_one_that_already_ran_does_not(db: PgPool) {
	let w = World::new(db).await;
	let app = w.create_app("./migrate").await;
	let alice = UserId(user_id(&w.db, "alice").await);

	let (first, result) = w.deploy(app, passes()).await;
	assert_eq!(result.map_err(|f| format!("{f:?}")), Ok(()));
	assert_eq!(w.state_of(&first).await, Some(State::Done));

	// A rollback or restart reuses the image; a move and a failover put it somewhere else.
	let stored = w.stored(app).await;
	let rollback = deployments::queue(&w.state, &stored, Some(alice), Some(&first))
		.await
		.unwrap();
	let (rollback, ..) = w.run(rollback, plain()).await;
	let moved = deployments::queue_for_move(&w.state, &stored, None, Some(&first))
		.await
		.unwrap();
	let _ = w.run(moved, plain()).await;
	let failover = deployments::queue_for_failover(&w.state, &stored)
		.await
		.unwrap();
	let _ = w.run(failover, plain()).await;
	// A redeploy from the start pulls or builds again, so it is a new release.
	let _ = w.deploy(app, passes()).await;

	let command = json!({ "command": "./migrate", "timeout_secs": 600 });
	assert_eq!(
		w.sent(),
		[
			command.clone(),
			Value::Null,
			Value::Null,
			Value::Null,
			command
		]
	);
	assert_eq!(rollback.status, DeploymentStatus::Running);
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn a_failed_command_keeps_the_old_release_and_a_restart_of_the_new_one_runs_it_again(
	db: PgPool,
) {
	let w = World::new(db).await;
	let app = w.create_app("").await;
	let (live, _) = w.deploy(app, plain()).await;
	let (s, _) = w.set(app, json!({ "command": "exit 3" })).await;
	assert_eq!(s, StatusCode::OK);

	// A build or a promotion that got as far as naming an image and then failed the command.
	let queued = deployments::queue(&w.state, &w.stored(app).await, None, None)
		.await
		.unwrap();
	sqlx::query("UPDATE deployments SET image_tag = 'podkit-app:next' WHERE id = $1")
		.bind(queued.id)
		.execute(&w.db)
		.await
		.unwrap();
	let why = "the pre-deploy command failed with exit code 3\nbad password s3cr3t-password";
	let events = vec![
		phase("predeploy"),
		json!({ "type": "log", "stream": "stderr", "line": "bad password s3cr3t-password" }),
		json!({ "type": "failed", "message": why }),
	];
	let queued = deployments::find_by_id(&w.db, queued.id)
		.await
		.unwrap()
		.unwrap();
	let (failed, _, log) = w.run(queued, events).await;

	assert_eq!(failed.status, DeploymentStatus::Failed);
	let message = failed.error_message.clone().unwrap();
	assert!(
		message.starts_with("the pre-deploy command failed with exit code 3\n"),
		"{message}"
	);
	assert!(!message.contains("s3cr3t-password"), "{message}");
	assert!(!log.contains("s3cr3t-password"), "{log}");
	assert_eq!(w.state_of(&failed).await, Some(State::Running));
	assert_eq!(
		deployments::latest_running(&w.db, ApplicationId(app))
			.await
			.unwrap()
			.map(|d| d.id),
		Some(live.id)
	);

	let retry = deployments::queue(&w.state, &w.stored(app).await, None, Some(&failed))
		.await
		.unwrap();
	let _ = w.run(retry, passes()).await;
	assert_eq!(w.sent()[2]["command"], "exit 3");
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn an_agent_that_would_skip_the_command_is_sent_nothing(db: PgPool) {
	let w = World::new(db).await;
	let app = w.create_app("./migrate").await;
	w.features.lock().unwrap().clear();

	let (refused, result) = w.deploy(app, plain()).await;

	assert_eq!(refused.status, DeploymentStatus::Failed);
	let why = format!("{:?}", result.unwrap_err());
	assert!(
		why.contains("(version 0.1.0) is too old to run the pre-deploy command"),
		"{why}"
	);
	assert_eq!(w.sent(), Vec::<Value>::new());
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn two_deploys_of_one_application_never_run_at_once(db: PgPool) {
	let w = World::new(db).await;
	let app = w.create_app("./migrate").await;
	let stored = w.stored(app).await;
	for _ in 0..2 {
		deployments::queue(&w.state, &stored, None, None)
			.await
			.unwrap();
	}

	let first = jobs::worker::claim(&w.db, 4, 1).await.unwrap();
	let second = jobs::worker::claim(&w.db, 4, 1).await.unwrap();

	assert!(first.is_some());
	assert!(second.is_none());
}

#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
async fn the_deploy_diff_tracks_the_command_and_the_deadline_makes_room_for_it(db: PgPool) {
	let w = World::new(db).await;
	let app = w.create_app("./migrate").await;
	let _ = w.deploy(app, passes()).await;
	let diff = format!("/applications/{app}/deploy-diff");
	let (_, same) = w.send("GET", &diff, None).await;
	assert_eq!(same["settings"], json!([]), "{same}");

	w.set(app, json!({ "command": "" })).await;
	let (_, removed) = w.send("GET", &diff, None).await;
	assert_eq!(
		removed["settings"],
		json!([{ "name": "pre-deploy command", "from": "./migrate (at most 600s)", "to": "none" }])
	);

	w.set(app, json!({ "command": "./migrate", "timeout_secs": 3600 }))
		.await;
	let queued = deployments::queue(&w.state, &w.stored(app).await, None, None)
		.await
		.unwrap();
	let job = jobs::latest_for(&w.db, JobKind::Deploy, queued.id.0)
		.await
		.unwrap()
		.unwrap();
	let limit = jobs::worker::deploy_limit(&w.state, &job).await;
	assert_eq!(
		limit.after,
		w.state.config.deploy_deadline + std::time::Duration::from_secs(3600)
	);
}
