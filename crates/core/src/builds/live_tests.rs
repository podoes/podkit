//! Remote build, end to end (#220): two real agents, each on a Podman store of its own, and
//! the real deploy job. An application that runs on server B is built on server A, its image
//! is carried to B, and it is rolled back with the build server gone. Ignored by default; it
//! pulls busybox and traefik into private stores and binds 29080 and 29081.
//!
//! `PODMAN=/path/to/podman cargo test -p podkit-core --all-features -- --ignored remote_build_live`
//!
//! Each store has its own `podman system service` under `/tmp/pk-k3`, so nothing of a
//! running podkit is touched, and both are removed when the test ends.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::json;
use sqlx::PgPool;

use crate::deployments::{self, Deployment, DeploymentStatus};
use crate::git_providers::live_tests::{Private, run_job, text, wait_for};
use crate::ids::{ApplicationId, ProjectId, ServerId, TeamId, UserId};
use crate::jobs::{self, JobKind};
use crate::state::AppState;
use crate::tests::{call, seed_key, state, user_id, user_with_team};

const INGRESS_PORT: u16 = 29080;
const HTTPS_PORT: u16 = 29081;
const DOCKERFILE: &str = "FROM docker.io/library/busybox:1.37\nCOPY index.html /www/index.html\nCMD [\"httpd\", \"-f\", \"-p\", \"80\", \"-h\", \"/www\"]\n";

fn git(dir: &Path, args: &[&str]) -> String {
	let out = Command::new("git")
		.arg("-C")
		.arg(dir)
		.args(args)
		.output()
		.expect("run git");
	assert!(out.status.success(), "git {args:?}: {}", text(&out));
	String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Commits `page` as the site's only page and returns the commit.
fn commit(repo: &Path, page: &str) -> String {
	std::fs::write(repo.join("Dockerfile"), DOCKERFILE).unwrap();
	std::fs::write(repo.join("index.html"), page).unwrap();
	git(repo, &["add", "-A"]);
	git(repo, &["commit", "-q", "-m", page]);
	git(repo, &["rev-parse", "HEAD"])
}

/// An agent in this process, on `private`'s Podman, listening on `socket`.
async fn serve_agent(private: &Private, socket: &Path) -> PathBuf {
	let podman = agent::podman::Podman::connect(private.socket().to_str().unwrap())
		.expect("connect to the private podman");
	let data_dir = tempfile::tempdir().unwrap().keep();
	for sub in ["work", "backups", "traefik-acme", "gateway"] {
		std::fs::create_dir_all(data_dir.join(sub)).unwrap();
	}
	let ctx = Arc::new(agent::Ctx {
		docker: podman.docker().clone(),
		supervisor: agent::supervisor::Supervisor::start(podman.clone(), &data_dir).await,
		data_dir: data_dir.clone(),
		podman_socket: private.socket().display().to_string(),
		http: reqwest::Client::new(),
	});
	let listener = tokio::net::UnixListener::bind(socket).unwrap();
	tokio::spawn(async move {
		axum::serve(listener, agent::routes::router(ctx))
			.await
			.unwrap();
	});
	data_dir
}

/// What the job that ran `deployment` wrote.
async fn log_of(st: &AppState, deployment: &Deployment) -> String {
	let job = jobs::latest_for(&st.db, JobKind::Deploy, deployment.id.0)
		.await
		.unwrap()
		.expect("a deploy job");
	std::fs::read_to_string(st.logs.path(job.id)).unwrap()
}

/// What the application answers on `private`'s Podman, asked from inside its container.
fn served(private: &Private, app: ApplicationId) -> String {
	let names = text(&private.podman(&["ps", "--format", "{{.Names}}"]));
	let name = names
		.lines()
		.find(|n| n.contains(&format!("app-{}", app.0)))
		.unwrap_or_else(|| panic!("no container of the application in: {names}"))
		.to_owned();
	text(&private.podman(&["exec", &name, "wget", "-qO-", "http://127.0.0.1:80/"]))
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
#[ignore = "pulls busybox and traefik into two private Podman stores; binds 29080 and 29081"]
async fn remote_build_live_builds_on_one_server_runs_on_another_and_rolls_back(db: PgPool) {
	let builder = Private::start_as("build");
	let target = Private::start_as("target");
	for private in [&builder, &target] {
		wait_for("a private podman service", 30, || async {
			private.socket().exists() && private.podman(&["info"]).status.success()
		})
		.await;
	}

	let mut st = state(db.clone());
	{
		let config = Arc::make_mut(&mut st.config);
		config.ingress_port = INGRESS_PORT;
		config.https_port = HTTPS_PORT;
	}
	let app = crate::routes::routes(st.clone()).await.unwrap();
	let builder_data = serve_agent(&builder, &st.config.local_agent_socket).await;
	let target_socket = tempfile::tempdir().unwrap().keep().join("agent.sock");
	let target_data = serve_agent(&target, &target_socket).await;

	let (token, team) = user_with_team(&app, "alice").await;
	let t = Some(token.as_str());
	let (_, servers) = call(
		&app,
		"GET",
		&format!("/api/v1/teams/{team}/servers"),
		t,
		None,
	)
	.await;
	let builder_server = ServerId(servers[0]["id"].as_i64().unwrap());
	let builder_name = servers[0]["name"].as_str().unwrap().to_owned();

	// A second server, reached by its own agent socket the way a tunnel would reach it.
	let target_server = ServerId(crypto::generate_id());
	let key = seed_key(&db, team, "target key").await;
	sqlx::query(
		"INSERT INTO servers (id, team_id, name, hostname, ssh_user, ssh_key_id, podman_socket_path,
			is_local, status, host_key, agent_socket_path)
		VALUES ($1, $2, 'target', '203.0.113.9', 'root', $3, '/run/podman.sock', FALSE, 'active',
			'pinned', '/run/podkit/agent.sock')",
	)
	.bind(target_server.0)
	.bind(team)
	.bind(key)
	.execute(&db)
	.await
	.unwrap();
	st.agents.route_to(target_server, target_socket);

	let user = UserId(user_id(&db, "alice").await);
	let team = TeamId(team);
	crate::builds::service::save_team(
		&st,
		user,
		team,
		&crate::builds::service::TeamInput {
			build_server: builder_server.0.to_string(),
			cpu: String::new(),
			memory_mb: String::new(),
		},
	)
	.await
	.unwrap();

	let (_, project) = call(
		&app,
		"POST",
		&format!("/api/v1/teams/{}/projects", team.0),
		t,
		Some(json!({ "name": "web", "slug": "web" })),
	)
	.await;
	let project = ProjectId(project["id"].as_i64().unwrap());
	let (s, created) = call(
		&app,
		"POST",
		&format!(
			"/api/v1/teams/{}/projects/{}/applications",
			team.0, project.0
		),
		t,
		Some(json!({
			"name": "site", "slug": "site", "server_id": target_server.0,
			"repo_url": "https://example.com/site.git", "git_ref": "main", "container_port": 80,
		})),
	)
	.await;
	assert_eq!(s, StatusCode::OK, "{created}");
	let id = ApplicationId(created["id"].as_i64().unwrap());

	// The repository is a directory; the control plane only accepts https and ssh urls.
	let repo = tempfile::tempdir().unwrap();
	git(repo.path(), &["init", "-q", "-b", "main"]);
	git(repo.path(), &["config", "user.email", "test@podkit.dev"]);
	git(repo.path(), &["config", "user.name", "podkit test"]);
	sqlx::query("UPDATE applications SET repo_url = $1 WHERE id = $2")
		.bind(format!("file://{}", repo.path().display()))
		.bind(id.0)
		.execute(&db)
		.await
		.unwrap();

	let outcome = std::panic::AssertUnwindSafe(async {
		let stored = || async {
			crate::applications::find_by_id(&db, id)
				.await
				.unwrap()
				.unwrap()
		};

		// v1: built on the builder, carried to the target.
		let v1_commit = commit(repo.path(), "v1");
		let first = deployments::queue(&st, &stored().await, None, None)
			.await
			.unwrap();
		let first = run_job(&st, &first).await;
		assert_eq!(first.status, DeploymentStatus::Running, "{first:?}");
		assert_eq!(first.commit_sha.as_deref(), Some(v1_commit.as_str()));
		let v1_image = first
			.image_tag
			.clone()
			.expect("the deployment names its image");
		let log = log_of(&st, &first).await;
		for wanted in [
			format!("building on {builder_name}"),
			"sending the image to the server that runs it".to_owned(),
			"image delivered".to_owned(),
			"STEP".to_owned(),
		] {
			assert!(log.contains(&wanted), "{wanted:?} missing from:\n{log}");
		}
		assert!(
			builder
				.podman(&["image", "exists", &v1_image])
				.status
				.success(),
			"the layer cache stays on the builder"
		);
		assert!(
			target
				.podman(&["image", "exists", &v1_image])
				.status
				.success(),
			"the image reached the target"
		);
		assert!(
			!target
				.podman(&["image", "exists", "docker.io/library/busybox:1.37"])
				.status
				.success(),
			"the target never pulled the base image: it only received the built image"
		);
		assert_eq!(served(&target, id), "v1");
		assert!(
			!text(&builder.podman(&["ps", "-a", "--format", "{{.Names}}"]))
				.contains(&format!("app-{}", id.0)),
			"the builder runs nothing of the application"
		);

		// v2.
		let v2_commit = commit(repo.path(), "v2");
		let second = deployments::queue(&st, &stored().await, None, None)
			.await
			.unwrap();
		let second = run_job(&st, &second).await;
		assert_eq!(second.status, DeploymentStatus::Running, "{second:?}");
		assert_eq!(second.commit_sha.as_deref(), Some(v2_commit.as_str()));
		assert_ne!(second.image_tag, first.image_tag);
		assert_eq!(served(&target, id), "v2");

		// The builder goes away. A rollback needs nothing from it.
		builder.stop();
		let rolled = crate::deployments::service::rollback(&st, user, team, project, id, first.id)
			.await
			.unwrap();
		let rolled = run_job(&st, &rolled).await;
		assert_eq!(rolled.status, DeploymentStatus::Running, "{rolled:?}");
		assert_eq!(rolled.image_tag, first.image_tag);
		assert_eq!(rolled.commit_sha.as_deref(), Some(v1_commit.as_str()));
		let log = log_of(&st, &rolled).await;
		assert!(
			!log.contains("building on") && !log.contains("sending the image"),
			"a rollback builds and sends nothing:\n{log}"
		);
		assert_eq!(served(&target, id), "v1");
	});
	let result = futures_util::FutureExt::catch_unwind(outcome).await;
	drop(builder);
	drop(target);
	for dir in [builder_data, target_data] {
		let _ = std::fs::remove_dir_all(dir);
	}
	if let Err(panic) = result {
		std::panic::resume_unwind(panic);
	}
}
