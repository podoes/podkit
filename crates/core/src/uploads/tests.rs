//! `podkit up` over the API, against a database and a stand-in agent.
//!
//! `cargo test -p podkit-core --lib -- uploads`

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::Query;
use axum::http::{Request, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{get, post, put};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

use super::{service, store};
use crate::deployments::{self, DeploymentStatus};
use crate::ids::{ApplicationId, DeploymentId};
use crate::jobs::{self, JobKind};
use crate::quotas::QuotaKind;
use crate::state::AppState;
use crate::tests::{call, state, user_with_team};

/// The first two bytes are all the control plane reads of an archive.
fn archive(tag: u8, len: usize) -> Vec<u8> {
	let mut out = vec![0x1f, 0x8b, tag];
	out.resize(len, tag);
	out
}

struct Setup {
	app: Router,
	state: AppState,
	db: PgPool,
	token: String,
	team: i64,
	project: i64,
	server: i64,
}

impl Setup {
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
		Self {
			app,
			state,
			db,
			token,
			team,
			project: project["id"].as_i64().unwrap(),
			server: servers[0]["id"].as_i64().unwrap(),
		}
	}

	fn apps(&self) -> String {
		format!(
			"/api/v1/teams/{}/projects/{}/applications",
			self.team, self.project
		)
	}

	async fn create(&self, slug: &str, extra: Value) -> (StatusCode, Value) {
		let mut body = json!({
			"name": slug, "slug": slug, "server_id": self.server, "container_port": 80,
		});
		for (k, v) in extra.as_object().unwrap() {
			body[k] = v.clone();
		}
		call(
			&self.app,
			"POST",
			&self.apps(),
			Some(&self.token),
			Some(body),
		)
		.await
	}

	async fn upload_app(&self, slug: &str) -> i64 {
		let (s, app) = self.create(slug, json!({ "upload": true })).await;
		assert_eq!(s, StatusCode::OK, "{app}");
		assert_eq!(app["source_kind"], "upload");
		assert!(app.get("webhook_secret").is_none(), "{app}");
		app["id"].as_i64().unwrap()
	}

	async fn upload(&self, id: i64, body: Vec<u8>) -> (StatusCode, Value) {
		let req = Request::post(format!("{}/{id}/uploads", self.apps()))
			.header(header::AUTHORIZATION, format!("Bearer {}", self.token))
			.header(header::CONTENT_TYPE, "application/gzip")
			.body(Body::from(body))
			.unwrap();
		let res = self.app.clone().oneshot(req).await.unwrap();
		let status = res.status();
		let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
			.await
			.unwrap();
		(
			status,
			serde_json::from_slice(&bytes).unwrap_or(Value::Null),
		)
	}

	fn files(&self) -> Vec<String> {
		let Ok(entries) = std::fs::read_dir(store::dir(&self.state)) else {
			return Vec::new();
		};
		entries
			.map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
			.collect()
	}

	/// Runs the queued deploy the way the worker does.
	async fn run(&self, id: i64) -> deployments::Deployment {
		let id = DeploymentId(id);
		let job = jobs::latest_for(&self.db, JobKind::Deploy, id.0)
			.await
			.unwrap()
			.expect("a deploy job is queued");
		let mut log = self.state.logs.open(job.id).await.unwrap();
		deployments::run::run(&self.state, &job, &CancellationToken::new(), &mut log)
			.await
			.unwrap_or_else(|e| panic!("deploy failed: {e:?}"));
		log.finish().await;
		deployments::find_by_id(&self.db, id)
			.await
			.unwrap()
			.unwrap()
	}
}

#[derive(Default)]
struct Agent {
	staged: Vec<Vec<u8>>,
	deploys: Vec<Value>,
	deleted: usize,
}

fn fake_agent(state: &AppState) -> Arc<Mutex<Agent>> {
	let seen = Arc::new(Mutex::new(Agent::default()));
	let (staging, deploying, deleting) = (seen.clone(), seen.clone(), seen.clone());
	let app = Router::new()
		.route(
			"/v1/health",
			get(|| async {
				axum::Json(json!({
					"version": "9.9.9", "podman_version": "5",
					"features": [proto::upload::FEATURE_UPLOAD, proto::bundle::FEATURE_BUNDLE],
				}))
			}),
		)
		.route(
			"/v1/bundle/file",
			put(
				move |Query(q): Query<std::collections::HashMap<String, String>>, body: Bytes| async move {
					staging.lock().unwrap().staged.push(body.to_vec());
					axum::Json(json!({
						"path": format!("/staged/{}", q["name"]),
						"size": body.len(),
						"sha256": service::hex(&Sha256::digest(&body)),
						"raw_bytes": 0,
					}))
				},
			)
			.delete(move || async move {
				deleting.lock().unwrap().deleted += 1;
				axum::Json(json!({}))
			}),
		)
		.route(
			"/v1/deploy",
			post(move |body: Bytes| async move {
				deploying
					.lock()
					.unwrap()
					.deploys
					.push(serde_json::from_slice(&body).unwrap());
				let event = json!({ "type": "deployed", "container_id": "c1",
					"image": "podkit-app-1:abc", "commit_sha": null });
				(
					[(header::CONTENT_TYPE, "application/x-ndjson")],
					format!("{event}\n"),
				)
					.into_response()
			}),
		);
	let listener = tokio::net::UnixListener::bind(&state.config.local_agent_socket).unwrap();
	tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	seen
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn uploads_reach_the_agent_and_are_built_from_the_staged_file(db: PgPool) {
	let s = Setup::new(db).await;
	let agent = fake_agent(&s.state);
	let app = s.upload_app("site").await;

	let sent = archive(1, 4096);
	let (status, d) = s.upload(app, sent.clone()).await;
	assert_eq!(status, StatusCode::ACCEPTED, "{d}");
	let done = s.run(d["id"].as_i64().unwrap()).await;
	assert_eq!(done.status, DeploymentStatus::Running);
	assert_eq!(done.commit_sha, None);

	{
		let agent = agent.lock().unwrap();
		assert_eq!(agent.staged, std::slice::from_ref(&sent));
		let source = &agent.deploys[0]["source"];
		assert_eq!(source["type"], "upload");
		assert!(source["path"].as_str().unwrap().starts_with("/staged/up-"));
		assert_eq!(source["build"]["type"], "dockerfile");
	}

	let audit: Value =
		sqlx::query_scalar("SELECT diff FROM audit_events WHERE action = 'deploy.upload'")
			.fetch_one(&s.db)
			.await
			.unwrap();
	assert!(audit.to_string().contains("4096"), "{audit}");
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn uploads_keep_the_archives_of_the_last_five_deployments(db: PgPool) {
	let s = Setup::new(db).await;
	let app = s.upload_app("site").await;
	let mut ids = Vec::new();
	for tag in 1..=6 {
		let (status, d) = s.upload(app, archive(tag, 100)).await;
		assert_eq!(status, StatusCode::ACCEPTED, "{d}");
		ids.push(d["id"].as_i64().unwrap());
	}
	assert_eq!(s.files().len(), 5);
	assert!(
		store::of_deployment(&s.db, DeploymentId(ids[0]))
			.await
			.unwrap()
			.is_none()
	);
	for id in &ids[1..] {
		assert!(
			store::of_deployment(&s.db, DeploymentId(*id))
				.await
				.unwrap()
				.is_some()
		);
	}

	// A redeploy builds the newest archive again.
	let (status, again) = call(
		&s.app,
		"POST",
		&format!("{}/{app}/deployments", s.apps()),
		Some(&s.token),
		None,
	)
	.await;
	assert_eq!(status, StatusCode::ACCEPTED, "{again}");
	let used = store::of_deployment(&s.db, DeploymentId(again["id"].as_i64().unwrap()))
		.await
		.unwrap()
		.unwrap();
	assert_eq!(
		used.id,
		store::latest(&s.db, ApplicationId(app))
			.await
			.unwrap()
			.unwrap()
			.id
	);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn uploads_count_against_the_disk_quota_once_per_archive(db: PgPool) {
	let s = Setup::new(db).await;
	let app = s.upload_app("site").await;
	let team = crate::ids::TeamId(s.team);
	for _ in 0..2 {
		let (status, _) = s.upload(app, archive(1, 3 << 20)).await;
		assert_eq!(status, StatusCode::ACCEPTED);
	}
	let used = crate::quotas::service::used(
		&s.db,
		team,
		QuotaKind::DiskMb,
		time::OffsetDateTime::now_utc(),
	)
	.await
	.unwrap();
	assert_eq!(used, 3);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn uploads_that_cannot_be_taken_leave_nothing_behind(db: PgPool) {
	let s = Setup::new(db).await;
	let app = s.upload_app("site").await;

	let (status, body) = s.upload(app, b"plain text".to_vec()).await;
	assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
	assert!(body.to_string().contains("gzipped tar"), "{body}");

	let admin = crate::ids::UserId(crate::tests::user_id(&s.db, "alice").await);
	service::set_max_mb(&s.state, admin, 1).await.unwrap();
	let (status, body) = s.upload(app, archive(1, (1 << 20) + 1)).await;
	assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
	assert_eq!(s.files(), Vec::<String>::new());
	assert_eq!(crate::tests::count(&s.db, "app_uploads").await, 0);
	assert_eq!(crate::tests::count(&s.db, "deployments").await, 0);

	// Nothing to deploy before the first upload.
	let (status, body) = call(
		&s.app,
		"POST",
		&format!("{}/{app}/deployments", s.apps()),
		Some(&s.token),
		None,
	)
	.await;
	assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
	assert!(body.to_string().contains("podkit up"), "{body}");

	// An application that pulls an image takes no upload, and an upload one no repository.
	let (s2, image) = s.create("img", json!({ "image": "alpine:3" })).await;
	assert_eq!(s2, StatusCode::OK);
	let (status, body) = s
		.upload(image["id"].as_i64().unwrap(), archive(1, 10))
		.await;
	assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
	let (status, body) = s
		.create(
			"both",
			json!({ "upload": true, "repo_url": "https://example.com/r.git" }),
		)
		.await;
	assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn uploads_are_limited_per_team_and_hour(db: PgPool) {
	let s = Setup::new(db).await;
	let app = s.upload_app("site").await;
	sqlx::query(
		"INSERT INTO upload_attempts (team_id, expires_at)
		SELECT $1, NOW() FROM generate_series(1, 30)",
	)
	.bind(s.team)
	.execute(&s.db)
	.await
	.unwrap();
	let (status, body) = s.upload(app, archive(1, 10)).await;
	assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn uploads_of_a_deleted_application_are_swept(db: PgPool) {
	let s = Setup::new(db).await;
	let app = s.upload_app("site").await;
	let (status, _) = s.upload(app, archive(1, 10)).await;
	assert_eq!(status, StatusCode::ACCEPTED);
	sqlx::query("DELETE FROM applications WHERE id = $1")
		.bind(app)
		.execute(&s.db)
		.await
		.unwrap();
	store::sweep(&s.state).await;
	assert_eq!(
		s.files().len(),
		1,
		"a fresh file may be an upload in progress"
	);
	let file = store::dir(&s.state).join(&s.files()[0]);
	std::fs::File::options()
		.write(true)
		.open(&file)
		.unwrap()
		.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(7200))
		.unwrap();
	store::sweep(&s.state).await;
	assert!(s.files().is_empty());
}
