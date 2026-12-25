//! Failover, end to end (#248): two real agents, each on a Podman store of its own, the real
//! sweep and the real job dispatcher. The path from the control plane to server A is a proxy that
//! the test cuts, which is what a blocked tunnel is: A's agent keeps running, and cannot hear the
//! control plane. Ignored by default: it pulls busybox and traefik into private stores, binds
//! 29090 to 29093 and takes about four minutes, because the lease lasts two minutes and nothing
//! moves before it and its margin have passed.
//!
//! `PODMAN=/path/to/podman cargo test -p podkit-core --all-features -- --ignored failover_live`

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::json;
use sqlx::PgPool;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::deployments::{self, DeploymentStatus};
use crate::git_providers::live_tests::{Private, run_job, text, wait_for};
use crate::ids::{ApplicationId, ServerId, TeamId};
use crate::servers::health::State;
use crate::state::AppState;
use crate::tests::{call, seed_key, state, user_with_team};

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

fn commit(repo: &Path, page: &str) -> String {
	std::fs::write(repo.join("Dockerfile"), DOCKERFILE).unwrap();
	std::fs::write(repo.join("index.html"), page).unwrap();
	git(repo, &["add", "-A"]);
	git(repo, &["commit", "-q", "-m", page]);
	git(repo, &["rev-parse", "HEAD"])
}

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
	let listener = UnixListener::bind(socket).unwrap();
	tokio::spawn(async move {
		axum::serve(listener, agent::routes::router(ctx))
			.await
			.unwrap();
	});
	data_dir
}

/// Forwards `listen` to `target` until `cut` turns true; then every open connection is dropped
/// and new ones are refused, as a blocked tunnel does.
fn proxy(listen: &Path, target: PathBuf, cut: watch::Receiver<bool>) {
	let listener = UnixListener::bind(listen).unwrap();
	tokio::spawn(async move {
		loop {
			let Ok((mut inbound, _)) = listener.accept().await else {
				return;
			};
			if *cut.borrow() {
				continue;
			}
			let (target, mut cut) = (target.clone(), cut.clone());
			tokio::spawn(async move {
				let Ok(mut outbound) = UnixStream::connect(target).await else {
					return;
				};
				tokio::select! {
					_ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound) => {}
					_ = cut.wait_for(|c| *c) => {}
				}
			});
		}
	});
}

fn containers(private: &Private, app: ApplicationId, all: bool) -> Vec<String> {
	let mut args = vec!["ps", "--format", "{{.Names}}"];
	if all {
		args.insert(1, "-a");
	}
	text(&private.podman(&args))
		.lines()
		.filter(|n| n.contains(&format!("app-{}", app.0)))
		.map(str::to_owned)
		.collect()
}

fn served(private: &Private, app: ApplicationId) -> String {
	let names = containers(private, app, false);
	let name = names
		.first()
		.unwrap_or_else(|| panic!("no running container of the application"));
	text(&private.podman(&["exec", name, "wget", "-qO-", "http://127.0.0.1:80/"]))
}

/// What the control plane recorded, for a test that timed out.
async fn what_happened(db: &PgPool) -> String {
	let mut out = String::new();
	for (title, sql) in [
		("attempts", "SELECT outcome || ': ' || detail FROM failover_attempts"),
		("moves", "SELECT status || ' / ' || step || ' / ' || COALESCE(error, '') FROM application_moves"),
		("jobs", "SELECT kind || ' ' || status || ' ' || COALESCE(error, '') FROM jobs ORDER BY id"),
		("deployments", "SELECT status || ' ' || COALESCE(error_message, '') FROM deployments ORDER BY id"),
		(
			"servers",
			"SELECT name || ' ' || COALESCE(health, '-') || ' ' || status || ' since ' || COALESCE(health_since::TEXT, '-')
				|| ' seen ' || COALESCE(last_seen_at::TEXT, '-') || ' grace ' || failover_grace_s
				|| ' lease ' || COALESCE(lease_renewed_at::TEXT, '-') || ' now ' || NOW()::TEXT FROM servers",
		),
	] {
		let rows: Vec<String> = sqlx::query_scalar(sql).fetch_all(db).await.unwrap_or_default();
		let _ = writeln!(out, "{title}: {rows:#?}");
	}
	out
}

async fn server_row(
	db: &PgPool,
	team: i64,
	name: &str,
	private: &Private,
	socket: &Path,
	st: &AppState,
) -> ServerId {
	let id = ServerId(crypto::generate_id());
	let key = seed_key(db, team, &format!("{name} key")).await;
	sqlx::query(
		"INSERT INTO servers (id, team_id, name, hostname, ssh_user, ssh_key_id, podman_socket_path,
			is_local, status, host_key, agent_socket_path, agent_version)
		VALUES ($1, $2, $3, $3 || '.example.com', 'root', $4, $5, FALSE, 'active', 'pinned',
			'/run/podkit/agent.sock', '0.0.9')",
	)
	.bind(id.0)
	.bind(team)
	.bind(name)
	.bind(key)
	.bind(private.socket().display().to_string())
	.execute(db)
	.await
	.unwrap();
	st.agents.route_to(id, socket.to_path_buf());
	id
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
#[ignore = "pulls busybox and traefik into two private Podman stores; binds 29090 to 29093; takes four minutes"]
async fn failover_live_a_blocked_server_stops_its_copy_and_the_application_starts_on_the_other(
	db: PgPool,
) {
	let a = Private::start_as("fo-a");
	let b = Private::start_as("fo-b");
	for private in [&a, &b] {
		wait_for("a private podman service", 30, || async {
			private.socket().exists() && private.podman(&["info"]).status.success()
		})
		.await;
	}
	let mut st = state(db.clone());
	{
		let config = Arc::make_mut(&mut st.config);
		config.ingress_port = 29090;
		config.https_port = 29091;
	}
	// The team's own server answers too, so a single cut path is not "most of the team".
	let local = UnixListener::bind(&st.config.local_agent_socket).unwrap();
	tokio::spawn(async move {
		let router = axum::Router::new().route(
			"/v1/health",
			axum::routing::get(|| async {
				axum::Json(json!({ "version": "0.0.9", "podman_version": "5" }))
			}),
		);
		axum::serve(local, router).await.unwrap();
	});
	let app = crate::routes::routes(st.clone()).await.unwrap();
	let (token, team) = user_with_team(&app, "alice").await;
	let t = Some(token.as_str());

	let dir = tempfile::tempdir().unwrap().keep();
	let (cut_tx, cut_rx) = watch::channel(false);
	let a_agent = dir.join("a-agent.sock");
	let a_data = serve_agent(&a, &a_agent).await;
	let a_path = dir.join("a-path.sock");
	proxy(&a_path, a_agent, cut_rx);
	let b_socket = dir.join("b-agent.sock");
	let b_data = serve_agent(&b, &b_socket).await;
	let server_a = server_row(&db, team, "alpha", &a, &a_path, &st).await;
	let server_b = server_row(&db, team, "beta", &b, &b_socket, &st).await;
	// The shortest grace window; the lease, not the window, decides when it moves.
	crate::servers::health::save_settings(&db, server_a, None, 60)
		.await
		.unwrap();

	let (_, project) = call(
		&app,
		"POST",
		&format!("/api/v1/teams/{team}/projects"),
		t,
		Some(json!({ "name": "web", "slug": "web" })),
	)
	.await;
	let project = project["id"].as_i64().unwrap();
	let (_, envs) = call(
		&app,
		"GET",
		&format!("/api/v1/teams/{team}/projects/{project}/environments"),
		t,
		None,
	)
	.await;
	let environment = envs[0]["id"].as_i64().unwrap();
	for server in [server_a, server_b] {
		sqlx::query("INSERT INTO environment_servers (environment_id, server_id) VALUES ($1, $2)")
			.bind(environment)
			.bind(server.0)
			.execute(&db)
			.await
			.unwrap();
	}
	let (s, created) = call(
		&app,
		"POST",
		&format!("/api/v1/teams/{team}/projects/{project}/applications"),
		t,
		Some(json!({
			"name": "site", "slug": "site", "server_id": server_a.0, "environment_id": environment,
			"repo_url": "https://example.com/site.git", "git_ref": "main", "container_port": 80,
		})),
	)
	.await;
	assert_eq!(s, StatusCode::OK, "{created}");
	let id = ApplicationId(created["id"].as_i64().unwrap());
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

	let shutdown = CancellationToken::new();
	let outcome = std::panic::AssertUnwindSafe(async {
		let stored = || async {
			crate::applications::find_by_id(&db, id)
				.await
				.unwrap()
				.unwrap()
		};
		let on = || async { stored().await.server_id };

		// v1 runs on alpha, with a database next to it that failover must never touch.
		let v1 = commit(repo.path(), "v1");
		let first = deployments::queue(&st, &stored().await, None, None)
			.await
			.unwrap();
		let first = run_job(&st, &first).await;
		assert_eq!(first.status, DeploymentStatus::Running, "{first:?}");
		assert_eq!(served(&a, id), "v1");
		let started = a.podman(&[
			"run",
			"-d",
			"--name",
			"podkit-database-77",
			"docker.io/library/busybox:1.37",
			"sleep",
			"3600",
		]);
		assert!(started.status.success(), "{}", text(&started));
		sqlx::query(
			"INSERT INTO databases (id, project_id, environment_id, server_id, name, engine, version, credentials, status)
			VALUES (77, $1, $2, $3, 'orders', 'postgres', '17', 'x', 'running')",
		)
		.bind(project)
		.bind(environment)
		.bind(server_a.0)
		.execute(&db)
		.await
		.unwrap();
		// v2 exists in the repository but never ran: a rebuild of the branch tip would serve it.
		commit(repo.path(), "v2");

		// Sweeps give both agents a lease, then the application opts in and the next one names it.
		crate::servers::sync::sweep(&st).await;
		let (s, set) = call(
			&app,
			"PUT",
			&format!(
				"/api/v1/teams/{team}/projects/{project}/applications/{}/failover",
				id.0
			),
			t,
			Some(json!({ "mode": "auto" })),
		)
		.await;
		assert_eq!(s, StatusCode::OK, "{set}");
		crate::servers::sync::sweep(&st).await;
		let listed: bool = sqlx::query_scalar(
			"SELECT s.lease_listed_at >= a.failover_since FROM servers s, applications a
			WHERE s.id = $1 AND a.id = $2",
		)
		.bind(server_a.0)
		.bind(id.0)
		.fetch_one(&db)
		.await
		.unwrap();
		assert!(
			listed,
			"a lease that names the application is in place on alpha"
		);

		// From here the control plane runs as it does in production, on other ports so that
		// beta's proxy does not meet alpha's.
		let mut st2 = st.clone();
		{
			let config = Arc::make_mut(&mut st2.config);
			config.ingress_port = 29092;
			config.https_port = 29093;
		}
		// The jobs the test ran itself are still queued: the dispatcher must not run them again.
		sqlx::query(
			"UPDATE jobs SET status = 'succeeded', finished_at = NOW() WHERE status = 'queued'",
		)
		.execute(&db)
		.await
		.unwrap();
		tokio::spawn(crate::jobs::worker::run_dispatcher(
			st2.clone(),
			shutdown.clone(),
		));
		let sweeps = tokio::spawn({
			let (st, shutdown) = (st2.clone(), shutdown.clone());
			async move {
				while !shutdown.is_cancelled() {
					let began = std::time::Instant::now();
					crate::servers::sync::sweep(&st).await;
					eprintln!("sweep took {:?}", began.elapsed());
					tokio::time::sleep(Duration::from_secs(5)).await;
				}
			}
		});

		// Block the path to alpha.
		cut_tx.send(true).unwrap();
		wait_for("alpha's copy to stop itself", 150, || async {
			containers(&a, id, false).is_empty()
		})
		.await;
		assert!(
			text(&a.podman(&["ps", "--format", "{{.Names}}"])).contains("podkit-database-77"),
			"the database on alpha is not fenced"
		);
		assert!(
			containers(&b, id, true).is_empty(),
			"beta has not started it yet"
		);
		assert_eq!(
			on().await,
			server_a,
			"the lease lapsed before anything moved"
		);

		let mut waited = 0;
		while on().await != server_b || containers(&b, id, false).is_empty() {
			assert!(
				waited < 240,
				"the application did not start on beta:\n{}",
				what_happened(&db).await
			);
			waited += 1;
			tokio::time::sleep(Duration::from_secs(1)).await;
		}
		assert_eq!(
			served(&b, id),
			"v1",
			"beta built the commit that was live, not the branch tip"
		);
		let moved = crate::moves::list_moves(&db, id, 5).await.unwrap();
		assert_eq!(moved.len(), 1);
		assert!(
			moved[0].failover_reason.as_deref().is_some_and(
				|r| r.starts_with("rescheduled from alpha to beta because alpha was down")
			),
			"{:?}",
			moved[0]
		);
		let latest = deployments::latest_running(&db, id).await.unwrap().unwrap();
		assert_eq!(latest.commit_sha.as_deref(), Some(v1.as_str()));
		let databases_on_alpha: i64 =
			sqlx::query_scalar("SELECT COUNT(*) FROM databases WHERE id = 77 AND server_id = $1")
				.bind(server_a.0)
				.fetch_one(&db)
				.await
				.unwrap();
		assert_eq!(databases_on_alpha, 1);

		// Unblock: alpha answers again, goes through probation, and its stale copy is removed.
		cut_tx.send(false).unwrap();
		wait_for("alpha to be healthy again", 120, || async {
			crate::servers::health::get(&db, server_a)
				.await
				.unwrap()
				.unwrap()
				.state
				== Some(State::Healthy)
		})
		.await;
		wait_for("alpha's stopped copy to be removed", 60, || async {
			containers(&a, id, true).is_empty()
		})
		.await;
		assert!(
			text(&a.podman(&["ps", "--format", "{{.Names}}"])).contains("podkit-database-77"),
			"the database on alpha is untouched throughout"
		);
		assert_eq!(on().await, server_b);
		assert_eq!(served(&b, id), "v1", "beta kept serving");
		assert_eq!(
			crate::moves::list_moves(&db, id, 5).await.unwrap().len(),
			1,
			"nothing moved again"
		);
		sweeps.abort();
	});
	let result = futures_util::FutureExt::catch_unwind(outcome).await;
	shutdown.cancel();
	drop(a);
	drop(b);
	for dir in [a_data, b_data, dir] {
		let _ = std::fs::remove_dir_all(dir);
	}
	let _ = TeamId(team);
	if let Err(panic) = result {
		std::panic::resume_unwind(panic);
	}
}
