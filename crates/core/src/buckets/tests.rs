//! `cargo test -p podkit-core --lib -- buckets`. The agent is a stub.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

use super::BucketStatus;
use crate::ids::{BucketId, EnvironmentId, ProjectId, TeamId};
use crate::jobs::{self, JobFailure, JobKind};
use crate::quotas::QuotaKind;
use crate::state::AppState;
use crate::tests::{
	call, db_test, member_role, revoke_permission, server_id, state, user_with_team,
};

/// What the stub agent was asked, in order.
#[derive(Default)]
struct Agent {
	asked: Mutex<Vec<(&'static str, Value)>>,
	/// Whether deploys fail, as when the image cannot be pulled.
	deploy_fails: AtomicBool,
	/// The containers the server says it has.
	listed: Mutex<Vec<Value>>,
}

impl Agent {
	fn take(&self) -> Vec<(&'static str, Value)> {
		std::mem::take(&mut self.asked.lock().unwrap())
	}

	fn record(&self, what: &'static str, value: Value) {
		self.asked.lock().unwrap().push((what, value));
	}

	fn last(asked: &[(&'static str, Value)], what: &str) -> Value {
		asked
			.iter()
			.rev()
			.find(|(w, _)| *w == what)
			.unwrap_or_else(|| panic!("no {what} in {asked:?}"))
			.1
			.clone()
	}
}

fn serve_agent(state: &AppState) -> Arc<Agent> {
	let agent = Arc::new(Agent::default());
	let app = Router::new()
		.route(
			"/v1/health",
			get(|| async {
				Json(json!({ "version": "0.3.0", "podman_version": "5",
					"features": [proto::bucket::FEATURE_BUCKETS] }))
			}),
		)
		.route(
			"/v1/deploy",
			post(|State(a): State<Arc<Agent>>, body: Bytes| async move {
				let spec: Value = serde_json::from_slice(&body).unwrap();
				let service = spec["service"].as_str().unwrap().to_owned();
				a.record("deploy", spec);
				let event = if a.deploy_fails.load(Ordering::Relaxed) {
					proto::Event::Failed {
						message: "image pull failed".to_owned(),
					}
				} else {
					proto::Event::Deployed {
						container_id: format!("ctr-{service}"),
						image: "image".to_owned(),
						commit_sha: None,
					}
				};
				let event = serde_json::to_string(&event).unwrap();
				(
					[(header::CONTENT_TYPE, "application/x-ndjson")],
					format!("{event}\n"),
				)
					.into_response()
			}),
		)
		.route(
			"/v1/containers/{id}/bucket",
			put(
				|State(a): State<Arc<Agent>>, Json(body): Json<Value>| async move {
					a.record("setup", body);
					Json(json!({ "bytes": 1_288_490_189_u64, "objects": 3 }))
				},
			),
		)
		.route(
			"/v1/services/{name}",
			delete(
				|State(a): State<Arc<Agent>>,
				 axum::extract::Path(name): axum::extract::Path<String>| async move {
					a.record("service", json!(name));
					StatusCode::NO_CONTENT
				},
			),
		)
		.route(
			"/v1/containers/{id}/stop",
			post(
				|State(a): State<Arc<Agent>>,
				 axum::extract::Path(id): axum::extract::Path<String>| async move {
					a.record("stop", json!(id));
					StatusCode::NO_CONTENT
				},
			),
		)
		.route(
			"/v1/containers",
			get(|State(a): State<Arc<Agent>>| async move {
				Json(Value::from(a.listed.lock().unwrap().clone()))
			}),
		)
		.route(
			"/v1/volumes/{name}",
			delete(
				|State(a): State<Arc<Agent>>,
				 axum::extract::Path(name): axum::extract::Path<String>| async move {
					a.record("volume", json!(name));
					StatusCode::NO_CONTENT
				},
			),
		)
		.with_state(agent.clone());
	let listener = tokio::net::UnixListener::bind(&state.config.local_agent_socket).unwrap();
	tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	agent
}

struct Fx {
	db: PgPool,
	state: AppState,
	app: Router,
	agent: Arc<Agent>,
	token: String,
	team: i64,
	project: i64,
	server: i64,
}

impl Fx {
	async fn new(db: PgPool) -> Self {
		let state = state(db.clone());
		let app = crate::routes::routes(state.clone()).await.unwrap();
		let agent = serve_agent(&state);
		let (token, team) = user_with_team(&app, "alice").await;
		let (s, project) = call(
			&app,
			"POST",
			&format!("/api/v1/teams/{team}/projects"),
			Some(&token),
			Some(json!({ "name": "shop", "slug": "shop" })),
		)
		.await;
		assert!(s.is_success(), "{project}");
		Self {
			server: server_id(&db, team).await,
			project: project["id"].as_i64().unwrap(),
			db,
			state,
			app,
			agent,
			token,
			team,
		}
	}

	fn uri(&self, rest: &str) -> String {
		format!(
			"/api/v1/teams/{}/projects/{}{rest}",
			self.team, self.project
		)
	}

	async fn send(&self, method: &str, rest: &str, body: Option<Value>) -> (StatusCode, Value) {
		call(&self.app, method, &self.uri(rest), Some(&self.token), body).await
	}

	async fn create(&self, name: &str, limit_mb: i32) -> (StatusCode, Value) {
		self.send(
			"POST",
			"/buckets",
			Some(json!({ "name": name, "size_limit_mb": limit_mb, "server_id": self.server })),
		)
		.await
	}

	/// A running bucket.
	async fn bucket(&self, name: &str) -> i64 {
		let (s, made) = self.create(name, 10 * 1024).await;
		assert!(s.is_success(), "{made}");
		let id = made["id"].as_i64().unwrap();
		self.run(JobKind::BucketDeploy, id).await;
		id
	}

	async fn run(&self, kind: JobKind, id: i64) {
		self.try_run(kind, id)
			.await
			.unwrap_or_else(|e| panic!("{kind:?} of {id}: {e:?}"));
	}

	/// Runs the newest job of `kind` and records its end as the worker would.
	async fn try_run(&self, kind: JobKind, id: i64) -> Result<(), JobFailure> {
		let job = jobs::latest_for(&self.db, kind, id)
			.await
			.unwrap()
			.expect("a queued job");
		let mut log = self.state.logs.open(job.id).await.unwrap();
		let done = super::run::run(&self.state, &job, &CancellationToken::new(), &mut log).await;
		log.finish().await;
		let status = match &done {
			Ok(()) => "succeeded",
			Err(failure) => {
				super::run::fail(&self.state, kind, BucketId(id), failure)
					.await
					.unwrap();
				"failed"
			}
		};
		sqlx::query("UPDATE jobs SET status = $2 WHERE id = $1")
			.bind(job.id)
			.bind(status)
			.execute(&self.db)
			.await
			.unwrap();
		done
	}

	async fn row(&self, id: i64) -> super::Bucket {
		super::find(&self.db, BucketId(id)).await.unwrap().unwrap()
	}

	/// The same bucket harness with an ACME email, which public access needs.
	async fn with_acme(db: PgPool) -> Self {
		let mut f = Self::new(db).await;
		let mut config = (*f.state.config).clone();
		config.acme_email = Some("ops@example.com".to_owned());
		f.state = AppState {
			config: Arc::new(config),
			..f.state.clone()
		};
		f.app = crate::routes::routes(f.state.clone()).await.unwrap();
		f
	}

	async fn expose(&self, id: i64, body: Value) {
		let (s, body) = self
			.send("PUT", &format!("/buckets/{id}/public"), Some(body))
			.await;
		assert!(s.is_success(), "{body}");
	}

	async fn web_app(&self) -> i64 {
		let (s, app) = self
			.send(
				"POST",
				"/applications",
				Some(
					json!({ "name": "web", "slug": "web", "server_id": self.server,
					"image": "nginx:1.27", "container_port": 80 }),
				),
			)
			.await;
		assert!(s.is_success(), "{app}");
		app["id"].as_i64().unwrap()
	}

	async fn environment(&self) -> EnvironmentId {
		crate::environments::service::resolve(
			&self.db,
			TeamId(self.team),
			ProjectId(self.project),
			None,
		)
		.await
		.unwrap()
	}

	/// What a variable holding `text` resolves to in `environment`.
	async fn resolve(&self, environment: EnvironmentId, text: &str) -> Result<String, String> {
		crate::shared_env::resolve::app_env(
			&self.state,
			ProjectId(self.project),
			environment,
			vec![("V".to_owned(), text.to_owned())],
		)
		.await
		.map(|env| env.into_iter().find(|(k, _)| k == "V").unwrap().1)
		.map_err(|e| e.to_string())
	}
}

const ACCESS: &str = "${{bucket.media.S3_ACCESS_KEY_ID}}";
const SECRET: &str = "${{bucket.media.S3_SECRET_ACCESS_KEY}}";

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn keys_differ_per_bucket_and_rotation_changes_what_a_reference_reads(db: PgPool) {
	let f = Fx::new(db).await;
	let media = f.bucket("media").await;
	f.bucket("exports").await;
	let env = f.environment().await;

	let access = f.resolve(env, ACCESS).await.unwrap();
	let secret = f.resolve(env, SECRET).await.unwrap();
	assert!(access.starts_with("GK") && access.len() == 26, "{access}");
	assert_eq!(secret.len(), 64);
	assert_ne!(
		access,
		f.resolve(env, "${{bucket.exports.S3_ACCESS_KEY_ID}}")
			.await
			.unwrap()
	);
	assert_ne!(
		secret,
		f.resolve(env, "${{bucket.exports.S3_SECRET_ACCESS_KEY}}")
			.await
			.unwrap()
	);
	assert_eq!(
		f.resolve(env, "${{bucket.media.S3_ENDPOINT}}/${{bucket.media.S3_BUCKET}} ${{bucket.media.S3_REGION}} ${{bucket.media.S3_FORCE_PATH_STYLE}}")
			.await
			.unwrap(),
		format!("http://podkit-bucket-{media}:3900/media garage true")
	);

	f.agent.take();
	let (s, body) = f
		.send("POST", &format!("/buckets/{media}/rotate"), None)
		.await;
	assert!(s.is_success(), "{body}");
	f.run(JobKind::BucketConfigure, media).await;
	let rotated = f.resolve(env, ACCESS).await.unwrap();
	assert_ne!(rotated, access);
	assert_ne!(f.resolve(env, SECRET).await.unwrap(), secret);
	// The engine is told the new pair only: the old one stops working.
	let setup = Agent::last(&f.agent.take(), "setup");
	let keys: Vec<&str> = setup["keys"]
		.as_array()
		.unwrap()
		.iter()
		.map(|k| k["access_key_id"].as_str().unwrap())
		.collect();
	assert_eq!(keys, [rotated.as_str()]);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_reference_reads_only_a_bucket_of_its_own_environment(db: PgPool) {
	let f = Fx::new(db).await;
	f.bucket("media").await;
	let (s, other) = f
		.send(
			"POST",
			"/environments",
			Some(json!({ "name": "Staging", "slug": "staging" })),
		)
		.await;
	assert!(s.is_success(), "{other}");
	let other = EnvironmentId(other["id"].as_i64().unwrap());
	assert_eq!(
		f.resolve(other, ACCESS).await.unwrap_err(),
		"env var V refers to ${{bucket.media.S3_ACCESS_KEY_ID}}, but this environment has no storage bucket of that name"
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn the_size_limit_counts_against_the_disk_quota(db: PgPool) {
	let f = Fx::new(db).await;
	let used = || async {
		crate::quotas::service::used(
			&f.db,
			TeamId(f.team),
			QuotaKind::DiskMb,
			time::OffsetDateTime::now_utc(),
		)
		.await
		.unwrap()
	};
	assert_eq!(used().await, 0);
	f.bucket("media").await;
	assert_eq!(used().await, 10_240);
	sqlx::query(
		"INSERT INTO team_quotas (team_id, kind, hard_limit) VALUES ($1, 'disk_mb', 12000)",
	)
	.bind(f.team)
	.execute(&f.db)
	.await
	.unwrap();
	let (s, body) = f.create("exports", 2048).await;
	assert!(!s.is_success(), "{body}");
	assert!(
		body["error"]
			.as_str()
			.unwrap()
			.starts_with("Disk limit reached"),
		"{body}"
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn the_engine_is_private_and_its_keys_are_not_in_the_environment(db: PgPool) {
	let f = Fx::new(db).await;
	let id = f.bucket("media").await;
	let asked = f.agent.take();
	let spec = Agent::last(&asked, "deploy");
	let setup = Agent::last(&asked, "setup");
	assert_eq!(spec["env"], json!([]));
	assert_eq!(spec["published_ports"], json!([]));
	assert_eq!(spec["routing"], Value::Null);
	let env = f.environment().await;
	assert_eq!(spec["attach"][0]["name"], format!("podkit-env-{env}"));
	let config = spec["options"]["files"][0]["content"].as_str().unwrap();
	assert!(
		config.contains("rpc_bind_addr = \"127.0.0.1:3901\""),
		"{config}"
	);
	assert!(!config.contains("admin"), "{config}");
	let secret = setup["keys"][0]["secret_access_key"].as_str().unwrap();
	assert!(!spec.to_string().contains(secret));
	assert_eq!(setup["quota_bytes"], 10_737_418_240_u64);
	assert_eq!(setup["website"], false);

	// No read of the bucket shows a key, and the use is what the engine said.
	for rest in [format!("/buckets/{id}"), "/buckets".to_owned()] {
		let (s, body) = f.send("GET", &rest, None).await;
		assert!(s.is_success(), "{body}");
		let body = body.to_string();
		assert!(!body.contains(secret), "{body}");
		assert!(!body.contains(setup["keys"][0]["access_key_id"].as_str().unwrap()));
		assert!(body.contains("\"used_bytes\":1288490189"), "{body}");
	}
	let bucket = super::find(&f.db, BucketId(id)).await.unwrap().unwrap();
	assert_eq!(bucket.space(), "1.2 of 10 GB");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_public_buckets_host_is_not_given_to_an_application(db: PgPool) {
	let f = Fx::with_acme(db).await;
	let id = f.bucket("media").await;
	f.expose(
		id,
		json!({ "public": "api", "domain": "files.example.com" }),
	)
	.await;
	f.run(JobKind::BucketDeploy, id).await;
	let app = f.web_app().await;
	let claim = || async {
		f.send(
			"POST",
			&format!("/applications/{app}/domains"),
			Some(json!({ "hostname": "files.example.com", "path_prefix": "/media" })),
		)
		.await
	};
	let (s, body) = claim().await;
	assert_eq!(s, StatusCode::CONFLICT, "{body}");
	// Closed on the row, but the engine still has the route until the deploy.
	f.expose(id, json!({ "public": "off" })).await;
	let (s, body) = claim().await;
	assert_eq!(s, StatusCode::CONFLICT, "{body}");
	f.run(JobKind::BucketDeploy, id).await;
	let (s, body) = claim().await;
	assert!(s.is_success(), "{body}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn an_engine_left_by_a_failed_restart_is_still_rotated_and_stopped(db: PgPool) {
	let f = Fx::new(db).await;
	let id = f.bucket("media").await;
	f.agent.deploy_fails.store(true, Ordering::Relaxed);
	let (s, body) = f
		.send("POST", &format!("/buckets/{id}/restart"), None)
		.await;
	assert!(s.is_success(), "{body}");
	f.try_run(JobKind::BucketDeploy, id).await.unwrap_err();
	assert_eq!(f.row(id).await.status, BucketStatus::Failed);

	f.agent.take();
	let (s, body) = f.send("POST", &format!("/buckets/{id}/rotate"), None).await;
	assert!(s.is_success(), "{body}");
	f.run(JobKind::BucketConfigure, id).await;
	let setup = Agent::last(&f.agent.take(), "setup");
	assert_eq!(
		setup["keys"][0]["access_key_id"],
		f.row(id).await.access_key_id
	);

	// A backup or a restore of the data stops it too, when the server says it is up.
	let row = f.row(id).await;
	let client = super::run::client(&f.state, &row).await.unwrap();
	assert_eq!(super::run::writer(&client, &row).await.unwrap(), None);
	*f.agent.listed.lock().unwrap() = vec![json!({ "id": format!("ctr-bucket-{id}"),
		"name": "engine", "state": "running", "exit_code": null, "gave_up": false })];
	assert_eq!(
		super::run::writer(&client, &row).await.unwrap(),
		Some(format!("ctr-bucket-{id}"))
	);

	let stopped = crate::admin::stop::everything(&f.state, TeamId(f.team))
		.await
		.unwrap();
	assert_eq!(stopped.buckets, 1, "{:?}", stopped.failed);
	f.run(JobKind::BucketStop, id).await;
	assert_eq!(
		Agent::last(&f.agent.take(), "stop"),
		format!("ctr-bucket-{id}")
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn public_access_that_cannot_be_closed_by_a_deploy_removes_the_engine(db: PgPool) {
	let f = Fx::with_acme(db).await;
	let id = f.bucket("media").await;
	f.expose(
		id,
		json!({ "public": "api", "domain": "files.example.com" }),
	)
	.await;
	f.run(JobKind::BucketDeploy, id).await;
	assert_eq!(f.row(id).await.former_domain, None);

	f.expose(id, json!({ "public": "off" })).await;
	assert_eq!(
		f.row(id).await.former_domain.as_deref(),
		Some("files.example.com")
	);
	f.agent.deploy_fails.store(true, Ordering::Relaxed);
	f.agent.take();
	let failure = f.try_run(JobKind::BucketDeploy, id).await.unwrap_err();
	assert!(
		matches!(&failure, JobFailure::Failed(m) if m.contains("was removed")),
		"{failure:?}"
	);
	assert_eq!(
		Agent::last(&f.agent.take(), "service"),
		format!("bucket-{id}")
	);
	let row = f.row(id).await;
	assert_eq!(row.former_domain, None);
	assert_eq!(row.container_id, None);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn what_a_bucket_holds_beyond_its_limit_counts_against_the_disk_quota(db: PgPool) {
	let f = Fx::new(db).await;
	let id = f.bucket("media").await;
	sqlx::query("UPDATE buckets SET used_bytes = $2 WHERE id = $1")
		.bind(id)
		.bind(20_480_i64 * 1024 * 1024)
		.execute(&f.db)
		.await
		.unwrap();
	let used = crate::quotas::service::used(
		&f.db,
		TeamId(f.team),
		QuotaKind::DiskMb,
		time::OffsetDateTime::now_utc(),
	)
	.await
	.unwrap();
	assert_eq!(used, 20_480);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_kept_volume_does_not_hold_a_name_and_adopting_it_takes_read_volume(db: PgPool) {
	let f = Fx::new(db).await;
	let id = f.bucket("media").await;
	let kept = f.row(id).await.volume_id;
	let (s, body) = f.send("DELETE", &format!("/buckets/{id}"), None).await;
	assert!(s.is_success(), "{body}");
	f.run(JobKind::BucketRemove, id).await;
	// The same name again, and the longest one.
	f.bucket("media").await;
	f.bucket(&"a".repeat(63)).await;

	let role = member_role(&f.db, f.team, "alice").await;
	revoke_permission(&f.db, role, "read", "volume").await;
	let (s, body) = f
		.send(
			"POST",
			"/buckets",
			Some(json!({ "name": "old", "size_limit_mb": 10, "volume_id": kept })),
		)
		.await;
	assert_eq!(s, StatusCode::FORBIDDEN, "{body}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_backup_target_reaches_the_engine_only_through_the_job(db: PgPool) {
	let f = Fx::with_acme(db).await;
	let id = f.bucket("media").await;
	f.expose(id, json!({ "public": "api", "domain": "files.invalid" }))
		.await;
	f.run(JobKind::BucketDeploy, id).await;
	f.agent.take();
	let uri = format!("/buckets/{id}/backup-target");
	let request = f.send("POST", &uri, Some(json!({ "name": "nightly" })));
	let worker = async {
		while jobs::latest_for(&f.db, JobKind::BucketConfigure, id)
			.await
			.unwrap()
			.is_none()
		{
			tokio::time::sleep(std::time::Duration::from_millis(20)).await;
		}
		assert!(f.agent.take().is_empty(), "set up outside the job");
		f.run(JobKind::BucketConfigure, id).await;
		Agent::last(&f.agent.take(), "setup")
	};
	// The address resolves nowhere, so the test of the target fails after the set up.
	let ((s, body), setup) = tokio::join!(request, worker);
	assert!(!s.is_success(), "{body}");
	assert_eq!(setup["keys"].as_array().unwrap().len(), 2);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn anonymous_read_is_routed_for_the_prefix_only(db: PgPool) {
	let f = Fx::with_acme(db).await;
	let id = f.bucket("media").await;
	let expose = |body: Value| {
		let f = &f;
		async move {
			f.send("PUT", &format!("/buckets/{id}/public"), Some(body))
				.await
		}
	};
	let (s, body) = expose(json!({ "public": "read", "domain": "files.example.com" })).await;
	assert!(
		!s.is_success(),
		"the whole bucket is never anonymous: {body}"
	);
	let (s, body) =
		expose(json!({ "public": "read", "domain": "files.example.com", "prefix": "public/" }))
			.await;
	assert!(s.is_success(), "{body}");
	f.agent.take();
	f.run(JobKind::BucketDeploy, id).await;
	let asked = f.agent.take();
	let spec = Agent::last(&asked, "deploy");
	let setup = Agent::last(&asked, "setup");
	assert_eq!(spec["container_port"], 3902);
	assert_eq!(spec["routing"]["https_hosts"], json!([]));
	let path = &spec["routing"]["paths"][0];
	assert_eq!(path["host"], "files.example.com");
	assert_eq!(path["prefix"], "/public");
	// Only the proxy knows the name anonymous reads resolve.
	assert_eq!(path["upstream_host"], setup["web_alias"]);
	assert_ne!(setup["web_alias"], "media");
	assert_eq!(setup["website"], true);
	assert_eq!(
		spec["routing"]["access"]["response_headers"]["Content-Security-Policy"],
		"sandbox; default-src 'none'"
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_referred_bucket_is_kept_and_deleting_keeps_the_data_unless_named(db: PgPool) {
	let f = Fx::new(db).await;
	let media = f.bucket("media").await;
	let (s, app) = f
		.send(
			"POST",
			"/applications",
			Some(json!({ "name": "web", "slug": "web", "server_id": f.server,
				"image": "nginx:1.27", "container_port": 80 })),
		)
		.await;
	assert!(s.is_success(), "{app}");
	let app = app["id"].as_i64().unwrap();
	let (s, var) = f
		.send(
			"POST",
			&format!("/applications/{app}/env-vars"),
			Some(json!({ "key": "S3_KEY", "value": ACCESS })),
		)
		.await;
	assert!(s.is_success(), "{var}");

	let (s, body) = f.send("DELETE", &format!("/buckets/{media}"), None).await;
	assert_eq!(s, StatusCode::CONFLICT, "{body}");
	assert!(body["error"].as_str().unwrap().contains("web"), "{body}");

	// The data volume is the bucket's: neither mounted nor deleted beside it.
	let volume: i64 = sqlx::query_scalar("SELECT volume_id FROM buckets WHERE id = $1")
		.bind(media)
		.fetch_one(&f.db)
		.await
		.unwrap();
	let (s, body) = f.send("DELETE", &format!("/volumes/{volume}"), None).await;
	assert_eq!(s, StatusCode::CONFLICT, "{body}");
	let (s, body) = f
		.send(
			"PUT",
			&format!("/applications/{app}/volumes/{volume}"),
			Some(json!({ "mount_path": "/data" })),
		)
		.await;
	assert_eq!(s, StatusCode::CONFLICT, "{body}");
	assert!(
		body["error"]
			.as_str()
			.unwrap()
			.contains("storage bucket media"),
		"{body}"
	);

	sqlx::query("DELETE FROM env_vars WHERE application_id = $1")
		.bind(app)
		.execute(&f.db)
		.await
		.unwrap();
	let (s, body) = f
		.send(
			"DELETE",
			&format!("/buckets/{media}"),
			Some(json!({ "delete_data": "wrong" })),
		)
		.await;
	assert!(!s.is_success(), "{body}");
	let (s, body) = f.send("DELETE", &format!("/buckets/{media}"), None).await;
	assert!(s.is_success(), "{body}");
	f.agent.take();
	f.run(JobKind::BucketRemove, media).await;
	assert!(f.agent.take().iter().all(|(w, _)| *w != "volume"));
	let kept: String = sqlx::query_scalar("SELECT label::TEXT FROM volumes WHERE id = $1")
		.bind(volume)
		.fetch_one(&f.db)
		.await
		.unwrap();
	assert_eq!(kept, "media-data");

	let exports = f.bucket("exports").await;
	let (s, body) = f
		.send(
			"DELETE",
			&format!("/buckets/{exports}"),
			Some(json!({ "delete_data": "exports" })),
		)
		.await;
	assert!(s.is_success(), "{body}");
	f.agent.take();
	f.run(JobKind::BucketPurge, exports).await;
	assert!(f.agent.take().iter().any(|(w, _)| *w == "volume"));
	let volumes: i64 =
		sqlx::query_scalar("SELECT COUNT(*) FROM volumes WHERE label = 'exports-data'")
			.fetch_one(&f.db)
			.await
			.unwrap();
	assert_eq!(volumes, 0);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_token_needs_read_sensitive_for_keys_and_objects(db: PgPool) {
	let f = Fx::new(db).await;
	let id = f.bucket("media").await;
	let (s, made) = call(
		&f.app,
		"POST",
		&format!("/api/v1/teams/{}/api-tokens", f.team),
		Some(&f.token),
		Some(json!({ "name": "ro", "scopes": ["read"] })),
	)
	.await;
	assert!(s.is_success(), "{made}");
	let token = made["secret"].as_str().unwrap();
	for rest in ["credentials", "objects", "objects/content?key=a"] {
		let (s, body) = call(
			&f.app,
			"GET",
			&f.uri(&format!("/buckets/{id}/{rest}")),
			Some(token),
			None,
		)
		.await;
		assert_eq!(s, StatusCode::FORBIDDEN, "{rest}: {body}");
		assert!(
			body.to_string().contains("read:sensitive"),
			"{rest}: {body}"
		);
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn writing_a_reference_to_a_key_takes_what_revealing_it_takes(db: PgPool) {
	let f = Fx::new(db).await;
	f.bucket("media").await;
	let (s, app) = f
		.send(
			"POST",
			"/applications",
			Some(json!({ "name": "web", "slug": "web", "server_id": f.server,
				"image": "nginx:1.27", "container_port": 80 })),
		)
		.await;
	assert!(s.is_success(), "{app}");
	let vars = format!("/applications/{}/env-vars", app["id"].as_i64().unwrap());
	let role = member_role(&f.db, f.team, "alice").await;
	revoke_permission(&f.db, role, "update", "bucket").await;
	let (s, body) = f
		.send(
			"POST",
			&vars,
			Some(json!({ "key": "S3_KEY", "value": ACCESS })),
		)
		.await;
	assert_eq!(s, StatusCode::FORBIDDEN, "{body}");
	let (s, body) = f
		.send(
			"POST",
			&vars,
			Some(json!({ "key": "S3_URL", "value": "${{bucket.media.S3_ENDPOINT}}" })),
		)
		.await;
	assert!(s.is_success(), "{body}");
}
