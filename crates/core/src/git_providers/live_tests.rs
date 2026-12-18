//! The live Gitea test: a real Gitea in a throwaway Podman, a real clone, a real build, a real
//! push webhook. Ignored by default; it pulls images and binds local ports.
//!
//! `PODMAN=/path/to/podman cargo test -p podkit-core --all-features -- --ignored gitea_live`
//!
//! It runs its own private `podman system service` (its own image store under `/tmp/pk-k3`),
//! so it never touches the containers or images of a running podkit, and removes the service
//! and the whole store when it ends, however it ends.

use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use base64::Engine;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

use crate::deployments::{self, Deployment, DeploymentStatus};
use crate::ids::ApplicationId;
use crate::jobs::{self, JobKind};
use crate::state::AppState;
use crate::tests::{call, state, user_with_team};

pub(crate) const GITEA_PORT: u16 = 23000;
pub(crate) const INGRESS_PORT: u16 = 28080;
pub(crate) const HTTPS_PORT: u16 = 28081;
pub(crate) const GITEA_IMAGE: &str = "docker.io/gitea/gitea:1.24-rootless";

/// The machine's own address on its default route, where Gitea listens. The agent's `git clone`
/// refuses loopback whatever the policy (docs/outbound.md), so Gitea has to sit on an address
/// the policy can allow: a private one, with the state's `allow_private` on.
pub(crate) fn gitea_host() -> std::net::IpAddr {
	let socket = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
	socket
		.connect("192.0.2.1:9")
		.expect("this test needs a non-loopback address and a default route");
	socket.local_addr().unwrap().ip()
}

/// Gitea speaks HTTPS: the agent clones only `https://` and `ssh://` addresses.
pub(crate) fn gitea_origin() -> String {
	format!("https://{}:{GITEA_PORT}", gitea_host())
}

/// Starts Gitea on [`gitea_host`] with a self-signed certificate, waits for it, and returns a
/// client that takes that certificate. The git of the agent, which runs in this process, is told
/// to take it too; the state of the test takes it with `Outbound::accepting_any_certificate`.
pub(crate) async fn start_gitea(private: &Private) -> reqwest::Client {
	let host = gitea_host();
	let certs = private.root().join("certs");
	std::fs::create_dir_all(&certs).unwrap();
	let made = Command::new("openssl")
		.args([
			"req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
		])
		.args(["-subj", "/CN=gitea", "-addext"])
		.arg(format!("subjectAltName=IP:{host}"))
		.arg("-keyout")
		.arg(certs.join("key.pem"))
		.arg("-out")
		.arg(certs.join("cert.pem"))
		.output()
		.expect("openssl");
	assert!(made.status.success(), "{}", text(&made));
	// Read by the unprivileged user inside the container, which is not the owner here.
	for dir_or_file in ["key.pem", "cert.pem", ""] {
		let path = certs.join(dir_or_file);
		let perms = if dir_or_file.is_empty() { 0o755 } else { 0o644 };
		std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(perms))
			.unwrap();
	}
	// SAFETY: the one place that writes the environment, before git is first run in this test.
	unsafe { std::env::set_var("GIT_SSL_NO_VERIFY", "1") };

	let started = private.podman(&[
		"run",
		"-d",
		"--name",
		"gitea",
		"-p",
		&format!("{host}:{GITEA_PORT}:3000"),
		"-v",
		&format!("{}:/certs:ro", certs.display()),
		"-e",
		"GITEA__security__INSTALL_LOCK=true",
		"-e",
		"GITEA__database__DB_TYPE=sqlite3",
		"-e",
		"GITEA__server__PROTOCOL=https",
		"-e",
		"GITEA__server__CERT_FILE=/certs/cert.pem",
		"-e",
		"GITEA__server__KEY_FILE=/certs/key.pem",
		"-e",
		&format!("GITEA__server__ROOT_URL={}/", gitea_origin()),
		"-e",
		"GITEA__server__DISABLE_SSH=true",
		"-e",
		"GITEA__service__DISABLE_REGISTRATION=true",
		"-e",
		"GITEA__webhook__ALLOWED_HOST_LIST=*",
		GITEA_IMAGE,
	]);
	assert!(started.status.success(), "{}", text(&started));
	let http = reqwest::Client::builder()
		.danger_accept_invalid_certs(true)
		.build()
		.unwrap();
	wait_for("gitea", 180, || async {
		http.get(format!("{}/api/healthz", gitea_origin()))
			.send()
			.await
			.is_ok_and(|r| r.status().is_success())
	})
	.await;
	http
}

const DOCKERFILE: &str =
	"FROM docker.io/library/alpine:3.21\nCMD [\"sh\", \"-c\", \"while true; do sleep 60; done\"]\n";

fn podman_bin() -> String {
	std::env::var("PODMAN").unwrap_or_else(|_| "podman".to_owned())
}

/// A private Podman service and its store, removed when this is dropped.
pub(crate) struct Private {
	root: PathBuf,
	service: Child,
}

impl Private {
	pub(crate) fn start() -> Self {
		Self::start_as("live")
	}

	/// A service of its own under `name`, for a test that needs two image stores.
	pub(crate) fn start_as(name: &str) -> Self {
		let root = PathBuf::from("/tmp/pk-k3").join(format!("{name}-{}", std::process::id()));
		std::fs::create_dir_all(&root).unwrap();
		let service = Command::new(podman_bin())
			.arg("--root")
			.arg(root.join("store"))
			.arg("--runroot")
			.arg(root.join("run"))
			.args(["system", "service", "--time=0"])
			.arg(format!("unix://{}", root.join("podman.sock").display()))
			.stdout(Stdio::null())
			.stderr(Stdio::null())
			.spawn()
			.expect("podman system service");
		Self { root, service }
	}

	/// Stops the service, as when a server goes away. The store stays until this is dropped.
	pub(crate) fn stop(&self) {
		let _ = Command::new("pkill")
			.arg("-f")
			.arg(format!(
				"system service --time=0 unix://{}",
				self.socket().display()
			))
			.status();
	}

	/// The directory of the service and its store.
	pub(crate) fn root(&self) -> &std::path::Path {
		&self.root
	}

	pub(crate) fn socket(&self) -> PathBuf {
		self.root.join("podman.sock")
	}

	pub(crate) fn podman(&self, args: &[&str]) -> Output {
		Command::new(podman_bin())
			.arg("--url")
			.arg(format!("unix://{}", self.socket().display()))
			.args(args)
			.output()
			.expect("podman")
	}
}

impl Drop for Private {
	fn drop(&mut self) {
		let _ = self.podman(&["rm", "-f", "-a"]);
		let _ = self.service.kill();
		let _ = self.service.wait();
		// The store holds files owned by subuids: only `podman unshare` may remove them.
		let _ = Command::new(podman_bin())
			.args(["unshare", "rm", "-rf"])
			.arg(&self.root)
			.status();
		let _ = std::fs::remove_dir_all(&self.root);
	}
}

pub(crate) fn text(out: &Output) -> String {
	format!(
		"{}{}",
		String::from_utf8_lossy(&out.stdout),
		String::from_utf8_lossy(&out.stderr)
	)
}

/// Waits for `check` to hold, up to `secs` seconds.
pub(crate) async fn wait_for<F, Fut>(what: &str, secs: u64, mut check: F)
where
	F: FnMut() -> Fut,
	Fut: std::future::Future<Output = bool>,
{
	for _ in 0..secs {
		if check().await {
			return;
		}
		tokio::time::sleep(Duration::from_secs(1)).await;
	}
	panic!("timed out waiting for {what}");
}

pub(crate) struct Gitea {
	pub(crate) http: reqwest::Client,
	pub(crate) token: String,
}

impl Gitea {
	pub(crate) fn url(path: &str) -> String {
		format!("{}/api/v1{path}", gitea_origin())
	}

	pub(crate) async fn send(
		&self,
		method: reqwest::Method,
		path: &str,
		body: Option<Value>,
	) -> (StatusCode, Value) {
		let mut req = self
			.http
			.request(method, Self::url(path))
			.header("authorization", format!("token {}", self.token));
		if let Some(body) = body {
			req = req
				.header("content-type", "application/json")
				.body(body.to_string());
		}
		let res = req.send().await.expect("gitea answers");
		let status = StatusCode::from_u16(res.status().as_u16()).unwrap();
		let bytes = res.bytes().await.unwrap_or_default();
		(
			status,
			serde_json::from_slice(&bytes).unwrap_or(Value::Null),
		)
	}

	async fn add_file(&self, name: &str, content: &str, message: &str) {
		let (s, body) = self
			.send(
				reqwest::Method::POST,
				&format!("/repos/ops/demo/contents/{name}"),
				Some(json!({
					"content": base64::engine::general_purpose::STANDARD.encode(content),
					"message": message, "branch": "main",
				})),
			)
			.await;
		assert_eq!(s, StatusCode::CREATED, "add {name}: {body}");
	}

	pub(crate) async fn head(&self) -> String {
		let (_, branch) = self
			.send(reqwest::Method::GET, "/repos/ops/demo/branches/main", None)
			.await;
		branch["commit"]["id"].as_str().unwrap().to_owned()
	}
}

/// Queues a deploy job the way a webhook does and runs it the way the worker does.
pub(crate) async fn run_job(st: &AppState, deployment: &Deployment) -> Deployment {
	let job = jobs::latest_for(&st.db, JobKind::Deploy, deployment.id.0)
		.await
		.unwrap()
		.expect("a deploy job is queued");
	let mut log = st.logs.open(job.id).await.unwrap();
	let result = deployments::run::run(st, &job, &CancellationToken::new(), &mut log).await;
	log.finish().await;
	let after = deployments::find_by_id(&st.db, deployment.id)
		.await
		.unwrap()
		.unwrap();
	if let Err(e) = result {
		let text = std::fs::read_to_string(st.logs.path(job.id)).unwrap_or_default();
		panic!("deploy failed: {e:?}\n{after:?}\n{text}");
	}
	after
}

/// Connects a real Gitea, deploys an application from it, pushes a commit, and sees the push
/// webhook redeploy.
///
/// `podman` has to be on the PATH, or `PODMAN` has to name it.
///
/// `PODMAN=/run/current-system/sw/bin/podman cargo test -p podkit-core --all-features -- --ignored gitea_live`
#[sqlx::test(migrator = "crate::db::MIGRATOR")]
#[ignore = "pulls gitea/gitea, traefik and alpine into a private Podman store; binds 23000, 28080 and 28081"]
async fn gitea_live_deploys_from_a_provider_and_a_push_redeploys(db: PgPool) {
	let private = Private::start();
	wait_for("the private podman service", 30, || async {
		private.socket().exists() && private.podman(&["info"]).status.success()
	})
	.await;

	// podkit, listening where the containers can reach it.
	let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
	let podkit_port = listener.local_addr().unwrap().port();
	let mut st = state(db.clone());
	st.outbound.set_allow_private(true);
	st.outbound = st.outbound.accepting_any_certificate();
	{
		let config = Arc::make_mut(&mut st.config);
		config.ingress_port = INGRESS_PORT;
		config.https_port = HTTPS_PORT;
		config.public_url = Some(format!("http://host.containers.internal:{podkit_port}"));
	}
	let app = crate::routes::routes(st.clone()).await.unwrap();
	tokio::spawn({
		let app = app.clone();
		async move { axum::serve(listener, app).await.unwrap() }
	});

	// The agent, in this process, on the private Podman.
	let podman = agent::podman::Podman::connect(private.socket().to_str().unwrap())
		.expect("connect to the private podman");
	let data_dir = tempfile::tempdir().unwrap().keep();
	for sub in ["work", "backups", "traefik-acme", "gateway"] {
		std::fs::create_dir_all(data_dir.join(sub)).unwrap();
	}
	let agent_dir = data_dir.clone();
	let ctx = Arc::new(agent::Ctx {
		docker: podman.docker().clone(),
		supervisor: agent::supervisor::Supervisor::start(podman.clone(), &data_dir).await,
		data_dir,
		podman_socket: private.socket().display().to_string(),
		http: reqwest::Client::new(),
	});
	let agent_listener = tokio::net::UnixListener::bind(&st.config.local_agent_socket).unwrap();
	tokio::spawn(async move {
		axum::serve(agent_listener, agent::routes::router(ctx))
			.await
			.unwrap();
	});

	// Gitea, with an admin and a token.
	let http = start_gitea(&private).await;
	let created = private.podman(&[
		"exec",
		"gitea",
		"gitea",
		"admin",
		"user",
		"create",
		"--username",
		"ops",
		"--password",
		"correct-horse-battery",
		"--email",
		"ops@example.com",
		"--admin",
		"--must-change-password=false",
	]);
	assert!(created.status.success(), "{}", text(&created));
	let minted = private.podman(&[
		"exec",
		"gitea",
		"gitea",
		"admin",
		"user",
		"generate-access-token",
		"--username",
		"ops",
		"--token-name",
		"podkit",
		"--scopes",
		"all",
		"--raw",
	]);
	assert!(minted.status.success(), "{}", text(&minted));
	let token = String::from_utf8_lossy(&minted.stdout).trim().to_owned();
	let token = token.split_whitespace().last().unwrap().to_owned();
	let gitea = Gitea {
		http: http.clone(),
		token: token.clone(),
	};

	// A private repository with a Dockerfile.
	let (s, repo) = gitea
		.send(
			reqwest::Method::POST,
			"/user/repos",
			Some(
				json!({ "name": "demo", "private": true, "auto_init": true, "default_branch": "main" }),
			),
		)
		.await;
	assert_eq!(s, StatusCode::CREATED, "{repo}");
	gitea
		.add_file("Dockerfile", DOCKERFILE, "add a Dockerfile")
		.await;
	let first_head = gitea.head().await;

	// podkit: the provider, then an application from it.
	let (api_token, team) = user_with_team(&app, "alice").await;
	let t = Some(api_token.as_str());
	let (s, provider) = call(
		&app,
		"POST",
		&format!("/api/v1/teams/{team}/git-providers"),
		t,
		Some(json!({
			"kind": "gitea", "name": "live", "base_url": gitea_origin(), "token": token,
		})),
	)
	.await;
	assert_eq!(s, StatusCode::CREATED, "{provider}");
	let (_, repos) = call(
		&app,
		"GET",
		&format!(
			"/api/v1/teams/{team}/git-providers/{}/repos?q=demo",
			provider["id"]
		),
		t,
		None,
	)
	.await;
	assert_eq!(repos["repos"][0]["full_name"], "ops/demo", "{repos}");
	let (_, project) = call(
		&app,
		"POST",
		&format!("/api/v1/teams/{team}/projects"),
		t,
		Some(json!({ "name": "web", "slug": "web" })),
	)
	.await;
	let (_, servers) = call(
		&app,
		"GET",
		&format!("/api/v1/teams/{team}/servers"),
		t,
		None,
	)
	.await;
	let (s, application) = call(
		&app,
		"POST",
		&format!(
			"/api/v1/teams/{team}/projects/{}/applications",
			project["id"]
		),
		t,
		Some(json!({
			"name": "demo", "slug": "demo", "server_id": servers[0]["id"],
			"git_provider_id": provider["id"], "git_repo": "ops/demo", "git_ref": "main",
			"container_port": 80,
		})),
	)
	.await;
	assert_eq!(s, StatusCode::OK, "{application}");
	assert_eq!(
		application["notice"],
		Value::Null,
		"the push webhook was made: {application}"
	);
	let id = ApplicationId(application["id"].as_i64().unwrap());

	// The webhook is at Gitea and points back at podkit.
	let (_, hooks) = gitea
		.send(reqwest::Method::GET, "/repos/ops/demo/hooks", None)
		.await;
	assert_eq!(hooks.as_array().unwrap().len(), 1, "{hooks}");
	assert_eq!(
		hooks[0]["config"]["url"],
		format!("http://host.containers.internal:{podkit_port}/webhooks/deploy/{id}")
	);

	let outcome = std::panic::AssertUnwindSafe(async {
		// First deploy: cloned with the provider's token, built, run.
		let stored = crate::applications::find_by_id(&db, id)
			.await
			.unwrap()
			.unwrap();
		let first = deployments::queue(&st, &stored, None, None).await.unwrap();
		let first = run_job(&st, &first).await;
		assert_eq!(first.status, DeploymentStatus::Running, "{first:?}");
		assert_eq!(first.commit_sha.as_deref(), Some(first_head.as_str()));

		// A push: Gitea calls the webhook, podkit queues a second deployment by itself.
		gitea
			.add_file("CHANGELOG.md", "# changes\n", "a second commit")
			.await;
		let second_head = gitea.head().await;
		assert_ne!(second_head, first_head);
		wait_for("the webhook to queue a deployment", 60, || async {
			deployments::list(&db, id, None, 10).await.unwrap().len() == 2
		})
		.await;
		let queued = deployments::list(&db, id, None, 10)
			.await
			.unwrap()
			.into_iter()
			.find(|d| d.id != first.id)
			.unwrap();
		let second = run_job(&st, &queued).await;
		assert_eq!(second.status, DeploymentStatus::Running, "{second:?}");
		assert_eq!(second.commit_sha.as_deref(), Some(second_head.as_str()));
	});
	let result = futures_util::FutureExt::catch_unwind(outcome).await;
	drop(private);
	let _ = std::fs::remove_dir_all(&agent_dir);
	if let Err(panic) = result {
		std::panic::resume_unwind(panic);
	}
}

impl Gitea {
	/// Sets a commit status the way a CI runner would, without any runner.
	async fn set_status(&self, sha: &str, state: &str) {
		let (s, body) = self
			.send(
				reqwest::Method::POST,
				&format!("/repos/ops/demo/statuses/{sha}"),
				Some(
					json!({ "state": state, "context": "ci/live", "description": "set by the test" }),
				),
			)
			.await;
		assert_eq!(s, StatusCode::CREATED, "status {state}: {body}");
	}

	/// The contexts and states on a commit, as Gitea reports them.
	async fn statuses(&self, sha: &str) -> Vec<(String, String)> {
		let (_, body) = self
			.send(
				reqwest::Method::GET,
				&format!("/repos/ops/demo/commits/{sha}/statuses"),
				None,
			)
			.await;
		body.as_array()
			.cloned()
			.unwrap_or_default()
			.iter()
			.map(|s| {
				(
					s["context"].as_str().unwrap_or_default().to_owned(),
					s["status"].as_str().unwrap_or_default().to_owned(),
				)
			})
			.collect()
	}
}

/// A real Gitea, a push webhook and a commit status set by hand (no CI runner): a failing status
/// keeps the push from deploying, a passing one releases it, and podkit posts its own status back.
///
/// `PODMAN=/run/current-system/sw/bin/podman cargo test -p podkit-core --all-features -- --ignored autodeploy_live`
#[sqlx::test(migrator = "crate::db::MIGRATOR")]
#[ignore = "pulls gitea/gitea into a private Podman store; binds 23000"]
async fn autodeploy_live_a_failing_status_holds_the_push_and_a_passing_one_deploys(db: PgPool) {
	let private = Private::start();
	wait_for("the private podman service", 30, || async {
		private.socket().exists() && private.podman(&["info"]).status.success()
	})
	.await;

	// podkit, listening where the Gitea container can reach it. No agent: nothing is built, the
	// test looks at the deployments that get queued.
	let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
	let podkit_port = listener.local_addr().unwrap().port();
	let mut st = state(db.clone());
	st.outbound.set_allow_private(true);
	st.outbound = st.outbound.accepting_any_certificate();
	Arc::make_mut(&mut st.config).public_url =
		Some(format!("http://host.containers.internal:{podkit_port}"));
	let app = crate::routes::routes(st.clone()).await.unwrap();
	tokio::spawn({
		let app = app.clone();
		async move { axum::serve(listener, app).await.unwrap() }
	});

	let http = start_gitea(&private).await;
	let created = private.podman(&[
		"exec",
		"gitea",
		"gitea",
		"admin",
		"user",
		"create",
		"--username",
		"ops",
		"--password",
		"correct-horse-battery",
		"--email",
		"ops@example.com",
		"--admin",
		"--must-change-password=false",
	]);
	assert!(created.status.success(), "{}", text(&created));
	let minted = private.podman(&[
		"exec",
		"gitea",
		"gitea",
		"admin",
		"user",
		"generate-access-token",
		"--username",
		"ops",
		"--token-name",
		"podkit",
		"--scopes",
		"all",
		"--raw",
	]);
	assert!(minted.status.success(), "{}", text(&minted));
	let token = String::from_utf8_lossy(&minted.stdout)
		.split_whitespace()
		.last()
		.unwrap()
		.to_owned();
	let gitea = Gitea {
		http: http.clone(),
		token: token.clone(),
	};
	let (s, repo) = gitea
		.send(
			reqwest::Method::POST,
			"/user/repos",
			Some(
				json!({ "name": "demo", "private": true, "auto_init": true, "default_branch": "main" }),
			),
		)
		.await;
	assert_eq!(s, StatusCode::CREATED, "{repo}");

	let (api_token, team) = user_with_team(&app, "alice").await;
	let t = Some(api_token.as_str());
	let (s, provider) = call(
		&app,
		"POST",
		&format!("/api/v1/teams/{team}/git-providers"),
		t,
		Some(json!({
			"kind": "gitea", "name": "live", "base_url": gitea_origin(), "token": token,
		})),
	)
	.await;
	assert_eq!(s, StatusCode::CREATED, "{provider}");
	let (_, project) = call(
		&app,
		"POST",
		&format!("/api/v1/teams/{team}/projects"),
		t,
		Some(json!({ "name": "web", "slug": "web" })),
	)
	.await;
	let (_, servers) = call(
		&app,
		"GET",
		&format!("/api/v1/teams/{team}/servers"),
		t,
		None,
	)
	.await;
	let (s, application) = call(
		&app,
		"POST",
		&format!(
			"/api/v1/teams/{team}/projects/{}/applications",
			project["id"]
		),
		t,
		Some(json!({
			"name": "demo", "slug": "demo", "server_id": servers[0]["id"],
			"git_provider_id": provider["id"], "git_repo": "ops/demo", "git_ref": "main",
			"container_port": 80,
		})),
	)
	.await;
	assert_eq!(s, StatusCode::OK, "{application}");
	let id = ApplicationId(application["id"].as_i64().unwrap());
	crate::autodeploy::save_settings(
		&db,
		id,
		&crate::autodeploy::Settings {
			wait_for_ci: true,
			post_status: true,
			..Default::default()
		},
	)
	.await
	.unwrap();

	let outcome = std::panic::AssertUnwindSafe(async {
		let states = || async {
			sqlx::query_scalar::<_, String>("SELECT state FROM autodeploy_pushes ORDER BY id")
				.fetch_all(&db)
				.await
				.unwrap()
		};
		let deployments_made =
			|| async { deployments::list(&db, id, None, 10).await.unwrap().len() };

		// 1. A push whose commit has a failing status: nothing deploys.
		gitea.add_file("one.txt", "one\n", "first change").await;
		let bad = gitea.head().await;
		wait_for("the push to reach autodeploy", 60, || async {
			!states().await.is_empty()
		})
		.await;
		gitea.set_status(&bad, "failure").await;
		crate::autodeploy::engine::process(&st, time::OffsetDateTime::now_utc()).await;
		assert_eq!(states().await, ["ci_failed"], "the failing status stops it");
		assert_eq!(deployments_made().await, 0, "nothing deployed");

		// 2. The next push passes: it deploys, and podkit posts its status on the commit.
		gitea.add_file("two.txt", "two\n", "second change").await;
		let good = gitea.head().await;
		wait_for("the second push to reach autodeploy", 60, || async {
			states().await.len() == 2
		})
		.await;
		gitea.set_status(&good, "success").await;
		crate::autodeploy::engine::process(&st, time::OffsetDateTime::now_utc()).await;
		assert_eq!(states().await, ["ci_failed", "deployed"]);
		assert_eq!(
			deployments_made().await,
			1,
			"one deployment, for the passing commit"
		);
		wait_for("podkit's status on the commit", 30, || async {
			gitea
				.statuses(&good)
				.await
				.iter()
				.any(|(context, state)| context.contains("podkit") && state == "pending")
		})
		.await;
	});
	let result = futures_util::FutureExt::catch_unwind(outcome).await;
	drop(private);
	if let Err(panic) = result {
		std::panic::resume_unwind(panic);
	}
}
