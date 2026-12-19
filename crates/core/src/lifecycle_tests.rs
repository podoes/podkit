//! A delete leaves nothing running behind and takes none of the team's work with it, and the
//! tables a schedule fills do not grow without bound.

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::ids::JobId;
use crate::state::AppState;
use crate::teams::delete_tests::until_waiting;
use crate::tests::{call, db_test, server_id, state, user_with_team};

struct World {
	app: Router,
	s: AppState,
	db: PgPool,
	token: String,
	team: i64,
	local: i64,
	project: i64,
}

impl World {
	async fn new(db: PgPool) -> Self {
		let s = state(db.clone());
		let app = crate::routes::routes(s.clone()).await.unwrap();
		let (token, team) = user_with_team(&app, "alice").await;
		let local = server_id(&db, team).await;
		let mut w = Self {
			app,
			s,
			db,
			token,
			team,
			local,
			project: 0,
		};
		let (status, p) = w
			.send(
				"POST",
				"/projects",
				Some(json!({ "name": "p", "slug": "p" })),
			)
			.await;
		assert!(status.is_success(), "create project: {status} {p}");
		w.project = p["id"].as_i64().unwrap();
		w
	}

	async fn send(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
		let uri = format!("/api/v1/teams/{}{path}", self.team);
		call(&self.app, method, &uri, Some(&self.token), body).await
	}

	async fn create_app(&self, slug: &str) -> i64 {
		let (status, app) = self
			.send(
				"POST",
				&format!("/projects/{}/applications", self.project),
				Some(json!({
					"name": slug, "slug": slug, "server_id": self.local,
					"image": "traefik/whoami:v1.10", "container_port": 80,
				})),
			)
			.await;
		assert!(status.is_success(), "create application: {status} {app}");
		app["id"].as_i64().unwrap()
	}

	async fn delete_app(&self, app: i64) -> (StatusCode, Value) {
		self.send(
			"DELETE",
			&format!("/projects/{}/applications/{app}", self.project),
			None,
		)
		.await
	}

	async fn environment(&self) -> i64 {
		sqlx::query_scalar("SELECT id FROM environments WHERE project_id = $1 ORDER BY position")
			.bind(self.project)
			.fetch_one(&self.db)
			.await
			.unwrap()
	}

	async fn count(&self, sql: &'static str, id: i64) -> i64 {
		sqlx::query_scalar(sql)
			.bind(id)
			.fetch_one(&self.db)
			.await
			.unwrap()
	}
}

/// What a host's agent was asked to remove, and what the job of the application looked like at
/// each request.
#[derive(Clone, Default)]
struct Host {
	removed: Arc<Mutex<Vec<String>>>,
	fail_services: Arc<std::sync::atomic::AtomicBool>,
	/// While set, removing a service waits for `release`, after saying so on `entered`.
	hold: Arc<std::sync::atomic::AtomicBool>,
	entered: Arc<tokio::sync::Notify>,
	release: Arc<tokio::sync::Notify>,
}

impl Host {
	fn serve(&self, db: &PgPool, socket: &std::path::Path) {
		let (host, pool) = (self.clone(), db.clone());
		let app = axum::Router::new()
			.route(
				"/v1/health",
				axum::routing::get(|| async {
					axum::Json(json!({ "version": "0.1.9", "podman_version": "5", "features": [] }))
				}),
			)
			.route(
				"/v1/services/{service}",
				axum::routing::delete(
					move |axum::extract::Path(service): axum::extract::Path<String>| {
						let (host, pool) = (host.clone(), pool.clone());
						async move {
							if host.hold.load(std::sync::atomic::Ordering::SeqCst) {
								host.entered.notify_one();
								host.release.notified().await;
							}
							let job: Option<String> = sqlx::query_scalar(
								"SELECT status FROM jobs WHERE kind = 'deploy' ORDER BY id DESC LIMIT 1",
							)
							.fetch_optional(&pool)
							.await
							.unwrap();
							host.removed.lock().unwrap().push(format!(
								"{service} (deploy job {})",
								job.unwrap_or_default()
							));
							if host.fail_services.load(std::sync::atomic::Ordering::SeqCst) {
								StatusCode::INTERNAL_SERVER_ERROR
							} else {
								StatusCode::NO_CONTENT
							}
						}
					},
				),
			)
			.route(
				"/v1/volumes/{name}",
				axum::routing::delete({
					let host = self.clone();
					move |axum::extract::Path(name): axum::extract::Path<String>| {
						let host = host.clone();
						async move {
							host.removed.lock().unwrap().push(format!("volume {name}"));
							StatusCode::NO_CONTENT
						}
					}
				}),
			);
		let listener = tokio::net::UnixListener::bind(socket).unwrap();
		tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	}

	fn removed(&self) -> Vec<String> {
		self.removed.lock().unwrap().clone()
	}
}

/// A deployment of `app` that has started, with a job of its own.
async fn running_deploy(w: &World, app: i64, job_status: &str) -> (i64, JobId) {
	let deployment = crypto::generate_id();
	sqlx::query(
		"INSERT INTO deployments (id, application_id, status) VALUES ($1, $2, 'deploying')",
	)
	.bind(deployment)
	.bind(app)
	.execute(&w.db)
	.await
	.unwrap();
	let job = JobId::generate();
	sqlx::query(
		"INSERT INTO jobs (id, kind, server_id, target_id, lock_key, status, started_at)
		VALUES ($1, 'deploy', $2, $3, $4, $5, NOW())",
	)
	.bind(job)
	.bind(w.local)
	.bind(deployment)
	.bind(format!("app:{app}"))
	.bind(job_status)
	.execute(&w.db)
	.await
	.unwrap();
	(deployment, job)
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn deleting_an_application_stops_its_running_deploy_before_it_removes_the_containers(
	db: PgPool,
) {
	let w = World::new(db.clone()).await;
	let host = Host::default();
	host.serve(&db, &w.s.config.local_agent_socket);
	let app = w.create_app("web").await;
	let (_, job) = running_deploy(&w, app, "running").await;
	let token = w.s.jobs.track(job);
	// The deploy ends when it is told to, as the worker's task does.
	let ended = tokio::spawn({
		let db = db.clone();
		async move {
			token.cancelled().await;
			sqlx::query("UPDATE jobs SET status = 'cancelled' WHERE id = $1")
				.bind(job)
				.execute(&db)
				.await
				.unwrap();
		}
	});

	let (status, body) = w.delete_app(app).await;
	ended.abort();

	assert!(status.is_success(), "{status} {body}");
	assert_eq!(
		host.removed(),
		[format!("app-{app} (deploy job cancelled)")],
		"the containers are removed after the deploy let go"
	);
	assert_eq!(
		w.count("SELECT COUNT(*) FROM applications WHERE id = $1", app)
			.await,
		0
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn deleting_an_application_that_ran_is_refused_while_its_server_does_not_remove_it(
	db: PgPool,
) {
	let w = World::new(db.clone()).await;
	let app = w.create_app("web").await;
	running_deploy(&w, app, "succeeded").await;
	let (status, volume) = w
		.send(
			"POST",
			&format!("/projects/{}/applications/{app}/volumes", w.project),
			Some(json!({ "mount_path": "/data" })),
		)
		.await;
	assert!(status.is_success(), "{status} {volume}");

	// No agent answers.
	let (status, body) = w.delete_app(app).await;
	assert_eq!(status, StatusCode::CONFLICT, "{body}");
	let error = body["error"].as_str().unwrap();
	assert!(
		error.starts_with("Could not remove the application's containers from local"),
		"{error}"
	);
	assert!(error.contains("Nothing was deleted"), "{error}");

	// The agent answers, but Podman refuses.
	let host = Host::default();
	host.serve(&db, &w.s.config.local_agent_socket);
	host.fail_services
		.store(true, std::sync::atomic::Ordering::SeqCst);
	let (status, body) = w.delete_app(app).await;
	assert_eq!(status, StatusCode::CONFLICT, "{body}");
	assert_eq!(
		w.count("SELECT COUNT(*) FROM applications WHERE id = $1", app)
			.await,
		1,
		"the row stays, so the delete can be tried again"
	);

	// It works again: the containers and the volume go, then the row.
	host.fail_services
		.store(false, std::sync::atomic::Ordering::SeqCst);
	let (status, body) = w.delete_app(app).await;
	assert!(status.is_success(), "{status} {body}");
	let volume = volume["name"].as_str().unwrap().to_owned();
	assert_eq!(
		host.removed(),
		[
			format!("app-{app} (deploy job succeeded)"),
			format!("app-{app} (deploy job succeeded)"),
			format!("volume {volume}"),
		]
	);
	assert_eq!(
		w.count("SELECT COUNT(*) FROM applications WHERE id = $1", app)
			.await,
		0
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn deleting_an_application_that_never_ran_needs_no_agent(db: PgPool) {
	let w = World::new(db.clone()).await;
	let app = w.create_app("web").await;
	let (status, body) = w.delete_app(app).await;
	assert!(status.is_success(), "{status} {body}");
}

/// Deploys the application, as the route does.
async fn deploy_app(w: &World, app: i64) -> (StatusCode, Value) {
	w.send(
		"POST",
		&format!("/projects/{}/applications/{app}/deployments", w.project),
		None,
	)
	.await
}

async fn open_jobs(w: &World, app: i64) -> i64 {
	w.count(
		"SELECT COUNT(*) FROM jobs WHERE kind = 'deploy' AND lock_key = 'app:' || $1::text
			AND status IN ('queued', 'running')",
		app,
	)
	.await
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_deploy_being_queued_makes_the_delete_wait_and_the_delete_then_cancels_its_job(
	db: PgPool,
) {
	let w = Arc::new(World::new(db.clone()).await);
	let app = w.create_app("web").await;
	// The deployment is in, the job is not: the job insert waits for this lock.
	let mut hold = db.begin().await.unwrap();
	sqlx::query("LOCK TABLE jobs IN SHARE ROW EXCLUSIVE MODE")
		.execute(&mut *hold)
		.await
		.unwrap();
	let deploy = tokio::spawn({
		let w = w.clone();
		async move { deploy_app(&w, app).await }
	});
	until_waiting(&db, 1).await;
	let delete = tokio::spawn({
		let w = w.clone();
		async move { w.delete_app(app).await }
	});
	// Before the fix the delete ran to the end here and took the deployment with it.
	tokio::select! {
		() = until_waiting(&db, 2) => {}
		() = async { while !delete.is_finished() { tokio::task::yield_now().await } } => {}
	}
	hold.commit().await.unwrap();

	let (status, body) = deploy.await.unwrap();
	assert!(status.is_success(), "{status} {body}");
	let (status, body) = delete.await.unwrap();
	assert!(status.is_success(), "{status} {body}");
	assert_eq!(
		w.count("SELECT COUNT(*) FROM applications WHERE id = $1", app)
			.await,
		0
	);
	assert_eq!(
		open_jobs(&w, app).await,
		0,
		"no job is left for the deployment the delete took"
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_deploy_of_a_deleted_application_is_not_found_and_leaves_no_job(db: PgPool) {
	let w = World::new(db.clone()).await;
	let app = w.create_app("web").await;
	let stale = crate::scope::application(
		&db,
		crate::ids::TeamId(w.team),
		crate::ids::ProjectId(w.project),
		crate::ids::ApplicationId(app),
	)
	.await
	.unwrap();
	let (status, body) = w.delete_app(app).await;
	assert!(status.is_success(), "{status} {body}");

	let err = crate::deployments::queue(&w.s, &stale, None, None)
		.await
		.unwrap_err();
	assert!(
		matches!(err, crate::error::ServerError::ApplicationNotFound),
		"{err:?}"
	);
	assert_eq!(
		w.count(
			"SELECT COUNT(*) FROM jobs WHERE kind = 'deploy' AND lock_key = 'app:' || $1::text",
			app
		)
		.await,
		0
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn two_default_changes_of_one_application_do_not_break_the_unique_index(db: PgPool) {
	let w = World::new(db.clone()).await;
	let app = crate::ids::ApplicationId(w.create_app("web").await);
	let mut models = Vec::new();
	for name in ["m1", "m2", "m3"] {
		let (_, m) = crate::tests::seed_model(&db, w.team, w.project, name, "ready", None).await;
		crate::links::add(&db, app, crate::ids::ModelId(m), false)
			.await
			.unwrap();
		models.push(m);
	}
	// One change is half done: the default is off and the other is not on yet.
	let mut first = db.begin().await.unwrap();
	sqlx::query("SELECT id FROM applications WHERE id = $1 FOR UPDATE")
		.bind(app)
		.execute(&mut *first)
		.await
		.unwrap();
	sqlx::query(
		"UPDATE application_models SET is_default = FALSE WHERE application_id = $1 AND is_default",
	)
	.bind(app)
	.execute(&mut *first)
	.await
	.unwrap();
	sqlx::query(
		"UPDATE application_models SET is_default = TRUE WHERE application_id = $1 AND model_id = $2",
	)
	.bind(app)
	.bind(models[1])
	.execute(&mut *first)
	.await
	.unwrap();
	let second = tokio::spawn({
		let db = db.clone();
		let m3 = crate::ids::ModelId(models[2]);
		async move { crate::links::set_default(&db, app, m3).await }
	});
	until_waiting(&db, 1).await;
	first.commit().await.unwrap();
	assert!(second.await.unwrap().unwrap());
	let default: i64 = sqlx::query_scalar(
		"SELECT model_id FROM application_models WHERE application_id = $1 AND is_default",
	)
	.bind(app)
	.fetch_one(&db)
	.await
	.unwrap();
	assert_eq!(default, models[2]);
}

async fn database_with_backups(w: &World, schedule: bool) -> i64 {
	let database: i64 = crypto::generate_id();
	let target = crate::tests::dbs::add_backup_target(
		&w.db,
		crypto::generate_id(),
		w.team,
		&format!("t{database}"),
	)
	.await;
	sqlx::query(
		"INSERT INTO databases (id, project_id, server_id, name, engine, version, credentials, status,
			backup_schedule, backup_target_id, backup_next_run_at)
		VALUES ($1, $2, $3, 'db' || $1::text, 'postgres', '17', 'x', 'running', $4, $5, NOW())",
	)
	.bind(database)
	.bind(w.project)
	.bind(w.local)
	.bind(schedule.then_some("* * * * *"))
	.bind(target)
	.execute(&w.db)
	.await
	.unwrap();
	database
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_scheduled_backup_waits_for_the_one_still_queued_or_running(db: PgPool) {
	let w = World::new(db.clone()).await;
	let database = database_with_backups(&w, true).await;
	let due = || async {
		sqlx::query(
			"UPDATE databases SET backup_next_run_at = NOW() - INTERVAL '1 second' WHERE id = $1",
		)
		.bind(database)
		.execute(&db)
		.await
		.unwrap();
		crate::backups::schedule::sweep(&w.s).await;
	};
	let rows = || async {
		sqlx::query_as::<_, (String, i64)>(
			"SELECT status, COUNT(*) FROM backups WHERE database_id = $1 GROUP BY status",
		)
		.bind(database)
		.fetch_all(&db)
		.await
		.unwrap()
	};
	for _ in 0..4 {
		due().await;
	}
	assert_eq!(rows().await, [("queued".to_owned(), 1)]);
	let jobs: i64 = crate::tests::count(&db, "jobs").await;
	assert_eq!(jobs, 1);

	sqlx::query("UPDATE backups SET status = 'running' WHERE database_id = $1")
		.bind(database)
		.execute(&db)
		.await
		.unwrap();
	due().await;
	assert_eq!(rows().await, [("running".to_owned(), 1)]);

	// Once it ends, the next slot queues the next backup.
	sqlx::query("UPDATE backups SET status = 'succeeded' WHERE database_id = $1")
		.bind(database)
		.execute(&db)
		.await
		.unwrap();
	due().await;
	assert_eq!(
		rows().await,
		[("queued".to_owned(), 1), ("succeeded".to_owned(), 1)]
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn failed_backup_rows_are_pruned_to_the_newest_ten_of_each_database(db: PgPool) {
	let w = World::new(db.clone()).await;
	let one = database_with_backups(&w, false).await;
	let two = database_with_backups(&w, false).await;
	for database in [one, two] {
		for n in 0..14_i64 {
			sqlx::query("INSERT INTO backups (id, database_id, status) VALUES ($1, $2, $3)")
				.bind(database + n + 1)
				.bind(database)
				.bind(if n == 0 { "succeeded" } else { "failed" })
				.execute(&db)
				.await
				.unwrap();
		}
	}
	sqlx::query("INSERT INTO pitr_base_backups (database_id, status) SELECT $1, 'failed' FROM generate_series(1, 12)")
		.bind(one)
		.execute(&db)
		.await
		.unwrap();

	let removed = crate::backups::prune_failed(&db).await.unwrap();

	assert_eq!(removed, 3 + 3 + 2);
	let left = |status: &'static str, database: i64| {
		let db = db.clone();
		async move {
			sqlx::query_scalar::<_, i64>(
				"SELECT COUNT(*) FROM backups WHERE database_id = $1 AND status = $2",
			)
			.bind(database)
			.bind(status)
			.fetch_one(&db)
			.await
			.unwrap()
		}
	};
	assert_eq!(
		(
			left("failed", one).await,
			left("failed", two).await,
			left("succeeded", one).await
		),
		(10, 10, 1)
	);
	assert_eq!(crate::tests::count(&db, "pitr_base_backups").await, 10);
}

/// An image scan of `server` that finished `age_days` ago, linked to `resource` and the age of
/// the link.
async fn scan(w: &World, status: &str, age_days: i32) -> i64 {
	let id = crypto::generate_id();
	sqlx::query(
		"INSERT INTO image_scans (id, team_id, server_id, image_ref, status, finished_at, created_at, sbom)
		VALUES ($1, $2, $3, 'img', $4, NOW() - make_interval(days => $5), NOW() - make_interval(days => $5), '\\x00')",
	)
	.bind(id)
	.bind(w.team)
	.bind(w.local)
	.bind(status)
	.bind(age_days)
	.execute(&w.db)
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO scan_findings (scan_id, vuln_id, package, version, severity)
		VALUES ($1, 'CVE-1', 'p', '1', 'low')",
	)
	.bind(id)
	.execute(&w.db)
	.await
	.unwrap();
	id
}

async fn link(w: &World, kind: &str, resource: i64, scan: i64, age_days: i32) {
	sqlx::query(
		"INSERT INTO scan_links (resource_kind, resource_id, scan_id, created_at)
		VALUES ($1, $2, $3, NOW() - make_interval(days => $4))",
	)
	.bind(kind)
	.bind(resource)
	.bind(scan)
	.bind(age_days)
	.execute(&w.db)
	.await
	.unwrap();
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn old_scans_nothing_shows_are_pruned_with_their_findings(db: PgPool) {
	let w = World::new(db.clone()).await;
	let app = w.create_app("web").await;
	let gone = 987_654_321;
	let current = scan(&w, "succeeded", 90).await;
	link(&w, "application", app, current, 90).await;
	let replaced = scan(&w, "succeeded", 120).await;
	link(&w, "application", app, replaced, 120).await;
	let deleted_owner = scan(&w, "succeeded", 100).await;
	link(&w, "application", gone, deleted_owner, 100).await;
	let unlinked_old = scan(&w, "failed", 40).await;
	let unlinked_recent = scan(&w, "succeeded", 5).await;
	let in_flight = scan(&w, "queued", 400).await;

	let removed = crate::scanning::prune(&db).await.unwrap();

	let left: Vec<i64> = sqlx::query_scalar("SELECT id FROM image_scans ORDER BY id")
		.fetch_all(&db)
		.await
		.unwrap();
	let mut expected = vec![current, unlinked_recent, in_flight];
	expected.sort_unstable();
	assert_eq!(
		(removed, left),
		(3, expected),
		"replaced, deleted_owner and unlinked_old go: {replaced} {deleted_owner} {unlinked_old}"
	);
	assert_eq!(crate::tests::count(&db, "scan_findings").await, 3);
	assert_eq!(crate::tests::count(&db, "scan_links").await, 1);

	// The retention is the server's.
	sqlx::query("UPDATE servers SET scan_retention_days = 365 WHERE id = $1")
		.bind(w.local)
		.execute(&db)
		.await
		.unwrap();
	let old = scan(&w, "succeeded", 300).await;
	assert_eq!(crate::scanning::prune(&db).await.unwrap(), 0, "{old}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn an_environment_with_a_stack_or_a_scheduled_task_is_refused_and_names_it(db: PgPool) {
	let w = World::new(db.clone()).await;
	let (status, second) = w
		.send(
			"POST",
			&format!("/projects/{}/environments", w.project),
			Some(json!({ "name": "staging", "slug": "staging" })),
		)
		.await;
	assert!(status.is_success(), "{status} {second}");
	let staging = second["id"].as_i64().unwrap();
	let path = format!("/projects/{}/environments/{staging}", w.project);

	sqlx::query(
		"INSERT INTO stacks (id, project_id, environment_id, server_id, name, slug, compose_yaml, env)
		VALUES ($1, $2, $3, $4, 'blog', 'blog', '', '\\x')",
	)
	.bind(crypto::generate_id())
	.bind(w.project)
	.bind(staging)
	.bind(w.local)
	.execute(&db)
	.await
	.unwrap();
	let (status, body) = w.send("DELETE", &path, None).await;
	assert_eq!(status, StatusCode::CONFLICT, "{body}");
	assert_eq!(
		body["error"],
		"The staging environment still has resources; move or delete them first: stack blog."
	);

	sqlx::query("DELETE FROM stacks")
		.execute(&db)
		.await
		.unwrap();
	sqlx::query(
		"INSERT INTO cron_tasks (id, project_id, environment_id, server_id, name, kind, image, command, schedule)
		VALUES ($1, $2, $3, $4, 'nightly', 'container', 'busybox', 'true', '0 3 * * *')",
	)
	.bind(crypto::generate_id())
	.bind(w.project)
	.bind(staging)
	.bind(w.local)
	.execute(&db)
	.await
	.unwrap();
	let (status, body) = w.send("DELETE", &path, None).await;
	assert_eq!(status, StatusCode::CONFLICT, "{body}");
	assert_eq!(
		body["error"],
		"The staging environment still has resources; move or delete them first: scheduled task nightly."
	);
	assert_eq!(
		crate::tests::count(&db, "cron_tasks").await,
		1,
		"the task was not deleted with it"
	);

	sqlx::query("DELETE FROM cron_tasks")
		.execute(&db)
		.await
		.unwrap();
	sqlx::query(
		"INSERT INTO shared_env_vars (id, team_id, project_id, environment_id, key, value)
		SELECT $1, team_id, id, $2, 'API_TOKEN', '\\x00' FROM projects WHERE id = $3",
	)
	.bind(crypto::generate_id())
	.bind(staging)
	.bind(w.project)
	.execute(&db)
	.await
	.unwrap();
	let (status, body) = w.send("DELETE", &path, None).await;
	assert_eq!(status, StatusCode::CONFLICT, "{body}");
	assert_eq!(
		body["error"],
		"The staging environment still has resources; move or delete them first: shared variable API_TOKEN."
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_clone_of_an_environment_on_a_draining_server_is_refused(db: PgPool) {
	let w = World::new(db.clone()).await;
	w.create_app("web").await;
	let environment = w.environment().await;
	let path = format!("/projects/{}/environments/{environment}/clone", w.project);
	let clone = || {
		w.send(
			"POST",
			&path,
			Some(json!({ "name": "copy", "slug": "copy" })),
		)
	};
	sqlx::query("UPDATE servers SET draining_since = NOW() WHERE id = $1")
		.bind(w.local)
		.execute(&db)
		.await
		.unwrap();
	let (status, body) = clone().await;
	assert_eq!(status, StatusCode::CONFLICT, "{body}");
	assert_eq!(
		body["error"],
		"local is being drained and takes no new resources. Pick another server."
	);
	assert_eq!(
		w.count(
			"SELECT COUNT(*) FROM applications WHERE project_id = $1",
			w.project
		)
		.await,
		1
	);

	sqlx::query("UPDATE servers SET draining_since = NULL WHERE id = $1")
		.bind(w.local)
		.execute(&db)
		.await
		.unwrap();
	let (status, body) = clone().await;
	assert!(status.is_success(), "{status} {body}");
}

/// A remote server of the team whose agent was never installed.
async fn dead_server(w: &World) -> i64 {
	let key = crate::ids::SshKeyId::generate().0;
	sqlx::query("INSERT INTO ssh_keys (id, team_id, name, algorithm, private_key) VALUES ($1, $2, 'k', 'ed25519', ''::bytea)")
		.bind(key).bind(w.team).execute(&w.db).await.unwrap();
	let remote = crate::ids::ServerId::generate().0;
	sqlx::query(
		"INSERT INTO servers (id, team_id, name, hostname, ssh_user, ssh_key_id, podman_socket_path, is_local, status)
		VALUES ($1, $2, 'edge', '198.51.100.7', 'root', $3, '/run/podman.sock', FALSE, 'unreachable')",
	)
	.bind(remote).bind(w.team).bind(key).execute(&w.db).await.unwrap();
	remote
}

/// A remote server whose agent was never installed, with an application of the team on it that
/// ran once.
async fn app_on_dead_server(w: &World) -> (i64, i64) {
	let remote = dead_server(w).await;
	let app = crate::ids::ApplicationId::generate().0;
	sqlx::query(
		"INSERT INTO applications (id, project_id, server_id, name, slug, image, source_kind, container_port)
		VALUES ($1, $2, $3, 'Pinned', 'pinned', 'traefik/whoami:v1', 'image', 80)",
	)
	.bind(app).bind(w.project).bind(remote).execute(&w.db).await.unwrap();
	sqlx::query("INSERT INTO deployments (id, application_id, status) VALUES ($1, $2, 'running')")
		.bind(crypto::generate_id())
		.bind(app)
		.execute(&w.db)
		.await
		.unwrap();
	(app, remote)
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn an_application_on_a_server_that_is_not_active_is_deleted_only_with_the_forced_delete(
	db: PgPool,
) {
	let w = World::new(db.clone()).await;
	let (app, _) = app_on_dead_server(&w).await;
	let path = format!("/projects/{}/applications/{app}", w.project);

	let (status, body) = w.send("DELETE", &path, None).await;
	assert_eq!(status, StatusCode::CONFLICT, "{body}");
	assert!(
		body["error"]
			.as_str()
			.unwrap()
			.starts_with("Could not remove the application's containers from edge"),
		"{body}"
	);
	assert_eq!(
		w.count(
			"SELECT COUNT(*) FROM applications WHERE id = $1 AND deleting_since IS NULL",
			app
		)
		.await,
		1,
		"a refused delete lifts its mark"
	);

	let (status, body) = w
		.send("DELETE", &format!("{path}?force=true&confirm=wrong"), None)
		.await;
	assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
	assert_eq!(
		body["error"],
		"force must be the application's slug, typed exactly."
	);
	let (status, body) = w.send("DELETE", &format!("{path}?force=true"), None).await;
	assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

	let (status, body) = w
		.send("DELETE", &format!("{path}?force=true&confirm=pinned"), None)
		.await;
	assert!(status.is_success(), "{status} {body}");
	assert_eq!(
		body["note"],
		"Containers on edge were not removed; remove them there."
	);
	assert_eq!(
		w.count("SELECT COUNT(*) FROM applications WHERE id = $1", app)
			.await,
		0
	);
	let diff: Value = sqlx::query_scalar(
		"SELECT diff FROM audit_events WHERE action = 'app.delete' AND target_id = $1",
	)
	.bind(app)
	.fetch_one(&db)
	.await
	.unwrap();
	assert_eq!(diff["containers_removed"], json!(false), "{diff}");
	assert_eq!(diff["server"], "edge", "{diff}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_forced_delete_asks_the_agent_once_more_and_a_server_that_answers_is_not_dead(
	db: PgPool,
) {
	let w = World::new(db.clone()).await;
	let host = Host::default();
	host.serve(&db, &w.s.config.local_agent_socket);
	let app = w.create_app("web").await;
	running_deploy(&w, app, "succeeded").await;
	// One missed probe marks the server unreachable at once; it is not dead.
	sqlx::query("UPDATE servers SET status = 'unreachable' WHERE id = $1")
		.bind(w.local)
		.execute(&db)
		.await
		.unwrap();
	let (status, body) = w
		.send(
			"DELETE",
			&format!(
				"/projects/{}/applications/{app}?force=true&confirm=web",
				w.project
			),
			None,
		)
		.await;
	assert!(status.is_success(), "{status} {body}");
	assert_eq!(body["note"], Value::Null, "{body}");
	assert_eq!(
		host.removed(),
		[format!("app-{app} (deploy job succeeded)")],
		"the containers were removed, as in a delete without force"
	);
	assert_eq!(
		w.count("SELECT COUNT(*) FROM applications WHERE id = $1", app)
			.await,
		0
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_forced_delete_leaves_the_containers_only_when_the_agent_does_not_answer_now(db: PgPool) {
	let w = World::new(db.clone()).await;
	// Active in the database, and nothing listens on its socket.
	let app = w.create_app("web").await;
	running_deploy(&w, app, "succeeded").await;
	let path = format!("/projects/{}/applications/{app}", w.project);
	let (status, body) = w.send("DELETE", &path, None).await;
	assert_eq!(status, StatusCode::CONFLICT, "{body}");
	let (status, body) = w
		.send("DELETE", &format!("{path}?force=true&confirm=web"), None)
		.await;
	assert!(status.is_success(), "{status} {body}");
	assert_eq!(
		body["note"],
		"Containers on local were not removed; remove them there."
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_forced_delete_needs_the_delete_permission(db: PgPool) {
	let w = World::new(db.clone()).await;
	let (app, _) = app_on_dead_server(&w).await;
	let (bob_token, _) = user_with_team(&w.app, "bob").await;
	let bob = crate::tests::user_id(&db, "bob").await;
	crate::tests::join_as_project_reader(&db, w.team, bob, 8800).await;
	let (status, _) = call(
		&w.app,
		"DELETE",
		&format!(
			"/api/v1/teams/{}/projects/{}/applications/{app}?force=true&confirm=pinned",
			w.team, w.project
		),
		Some(&bob_token),
		None,
	)
	.await;
	assert_eq!(status, StatusCode::FORBIDDEN);
	assert_eq!(
		w.count("SELECT COUNT(*) FROM applications WHERE id = $1", app)
			.await,
		1
	);
}

/// A database of the team on `server`, with a removal job already queued for it, as a delete
/// that could not reach the server left it.
async fn database_on(w: &World, server: i64) -> i64 {
	let database: i64 = crypto::generate_id();
	sqlx::query(
		"INSERT INTO databases (id, project_id, server_id, name, engine, version, credentials, status)
		VALUES ($1, $2, $3, 'orders', 'postgres', '17', 'x', 'running')",
	)
	.bind(database)
	.bind(w.project)
	.bind(server)
	.execute(&w.db)
	.await
	.unwrap();
	database
}

async fn audit_diff(w: &World, action: &'static str, target: i64) -> Value {
	sqlx::query_scalar(
		"SELECT diff FROM audit_events WHERE action = $1 AND target_id = $2 ORDER BY id DESC LIMIT 1",
	)
	.bind(action)
	.bind(target)
	.fetch_one(&w.db)
	.await
	.unwrap()
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_database_on_a_server_that_does_not_answer_is_deleted_only_with_the_forced_delete(
	db: PgPool,
) {
	let w = World::new(db.clone()).await;
	let server = dead_server(&w).await;
	let database = database_on(&w, server).await;
	let path = format!("/projects/{}/databases/{database}", w.project);

	// The plain delete queues the removal, which can only fail: the row stays.
	let (status, body) = w.send("DELETE", &path, None).await;
	assert_eq!(status, StatusCode::ACCEPTED, "{body}");
	assert_eq!(
		w.count(
			"SELECT COUNT(*) FROM jobs WHERE kind = 'database_remove' AND target_id = $1 AND status = 'queued'",
			database
		)
		.await,
		1
	);

	let (status, body) = w
		.send("DELETE", &format!("{path}?force=true&confirm=Orders"), None)
		.await;
	assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
	assert_eq!(
		body["error"],
		"force must be the database's name, typed exactly."
	);
	let (status, body) = w.send("DELETE", &format!("{path}?force=true"), None).await;
	assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
	assert_eq!(
		w.count("SELECT COUNT(*) FROM databases WHERE id = $1", database)
			.await,
		1,
		"a wrong confirmation deletes nothing"
	);

	let (status, body) = w
		.send("DELETE", &format!("{path}?force=true&confirm=orders"), None)
		.await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(
		body["note"],
		"Containers on edge were not removed; remove them there."
	);
	assert_eq!(
		w.count("SELECT COUNT(*) FROM databases WHERE id = $1", database)
			.await,
		0
	);
	assert_eq!(
		w.count(
			"SELECT COUNT(*) FROM jobs WHERE target_id = $1 AND status = 'queued'",
			database
		)
		.await,
		0,
		"the removal job that could only fail is cancelled"
	);
	let diff = audit_diff(&w, "database.delete", database).await;
	assert_eq!(diff["containers_removed"], json!(false), "{diff}");
	assert_eq!(diff["server"], "edge", "{diff}");

	// With the server gone from the way, the row is deletable at all: the server can be retired.
	let (status, body) = w.send("DELETE", &format!("/servers/{server}"), None).await;
	assert!(status.is_success(), "{status} {body}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_forced_database_delete_is_an_ordinary_one_when_the_agent_answers(db: PgPool) {
	let w = World::new(db.clone()).await;
	let host = Host::default();
	host.serve(&db, &w.s.config.local_agent_socket);
	let database = database_on(&w, w.local).await;
	sqlx::query("UPDATE servers SET status = 'unreachable' WHERE id = $1")
		.bind(w.local)
		.execute(&db)
		.await
		.unwrap();

	let (status, body) = w
		.send(
			"DELETE",
			&format!(
				"/projects/{}/databases/{database}?force=true&confirm=orders",
				w.project
			),
			None,
		)
		.await;
	assert_eq!(status, StatusCode::ACCEPTED, "{body}");
	assert_eq!(body["status"], "deleting", "{body}");
	assert_eq!(
		w.count("SELECT COUNT(*) FROM databases WHERE id = $1", database)
			.await,
		1,
		"the removal job takes the row when it has removed the containers"
	);
	assert_eq!(
		w.count(
			"SELECT COUNT(*) FROM jobs WHERE kind = 'database_remove' AND target_id = $1",
			database
		)
		.await,
		1
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_stack_on_a_server_that_does_not_answer_is_deleted_only_with_the_forced_delete(
	db: PgPool,
) {
	let w = World::new(db.clone()).await;
	let server = dead_server(&w).await;
	let (status, stack) = w
		.send(
			"POST",
			&format!("/projects/{}/stacks", w.project),
			Some(json!({
				"name": "Shop",
				"compose_yaml": "services:\n  web:\n    image: traefik/whoami:v1.10\n    expose: [\"80\"]\n",
				"env": {},
				"server_id": server,
			})),
		)
		.await;
	assert_eq!(status, StatusCode::CREATED, "{stack}");
	let id = stack["id"].as_i64().unwrap();
	let slug = stack["slug"].as_str().unwrap().to_owned();
	let path = format!("/projects/{}/stacks/{id}", w.project);

	let (status, body) = w.send("DELETE", &path, None).await;
	assert_eq!(status, StatusCode::ACCEPTED, "{body}");

	let (status, body) = w
		.send("DELETE", &format!("{path}?force=true&confirm=wrong"), None)
		.await;
	assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
	assert_eq!(
		body["error"],
		"force must be the stack's slug, typed exactly."
	);
	assert_eq!(
		w.count("SELECT COUNT(*) FROM stacks WHERE id = $1", id)
			.await,
		1
	);

	let (status, body) = w
		.send("DELETE", &format!("{path}?force=true&confirm={slug}"), None)
		.await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(
		body["note"],
		"Containers on edge were not removed; remove them there."
	);
	assert_eq!(
		w.count("SELECT COUNT(*) FROM stacks WHERE id = $1", id)
			.await,
		0
	);
	assert_eq!(
		w.count(
			"SELECT COUNT(*) FROM jobs WHERE target_id = $1 AND status = 'queued'",
			id
		)
		.await,
		0,
		"the removal job that could only fail is cancelled"
	);
	let diff = audit_diff(&w, "stack.delete", id).await;
	assert_eq!(diff["containers_removed"], json!(false), "{diff}");
	assert_eq!(diff["server"], "edge", "{diff}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn no_deploy_is_accepted_while_the_application_is_being_deleted(db: PgPool) {
	let w = World::new(db.clone()).await;
	let app = w.create_app("web").await;
	let deploy_path = format!("/projects/{}/applications/{app}/deployments", w.project);
	let deploy = || w.send("POST", &deploy_path, Some(json!({})));
	let mark = |interval: &'static str| {
		let db = db.clone();
		async move {
			sqlx::query(sqlx::AssertSqlSafe(format!(
				"UPDATE applications SET deleting_since = NOW() - INTERVAL '{interval}' WHERE id = {app}"
			)))
			.execute(&db)
			.await
			.unwrap();
		}
	};
	mark("1 second").await;
	let (status, body) = deploy().await;
	assert_eq!(status, StatusCode::CONFLICT, "{body}");
	assert_eq!(body["error"], "This application is being deleted.");
	assert_eq!(crate::tests::count(&db, "deployments").await, 0);

	// A delete that died ten minutes ago no longer holds the application.
	mark("11 minutes").await;
	let (status, body) = deploy().await;
	assert!(status.is_success(), "{status} {body}");
	assert_eq!(crate::tests::count(&db, "deployments").await, 1);

	// A second delete while one runs is refused.
	mark("1 second").await;
	let (status, body) = w.delete_app(app).await;
	assert_eq!(status, StatusCode::CONFLICT, "{body}");
	assert_eq!(body["error"], "This application is already being deleted.");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_backup_lost_between_its_row_and_its_job_stops_blocking_and_is_marked_failed(db: PgPool) {
	let w = World::new(db.clone()).await;
	let database = database_with_backups(&w, true).await;
	let backup = crypto::generate_id();
	sqlx::query(
		"INSERT INTO backups (id, database_id, status, created_at)
		VALUES ($1, $2, 'queued', NOW() - INTERVAL '7 hours')",
	)
	.bind(backup)
	.bind(database)
	.execute(&db)
	.await
	.unwrap();
	let sweep = || async {
		sqlx::query(
			"UPDATE databases SET backup_next_run_at = NOW() - INTERVAL '1 second' WHERE id = $1",
		)
		.bind(database)
		.execute(&db)
		.await
		.unwrap();
		crate::backups::schedule::sweep(&w.s).await;
	};

	// With a live job it is still running, however old.
	sqlx::query(
		"INSERT INTO jobs (id, kind, server_id, target_id, lock_key, status)
		VALUES ($1, 'backup', $2, $3, $4, 'running')",
	)
	.bind(crypto::generate_id())
	.bind(w.local)
	.bind(backup)
	.bind(format!("db:{database}"))
	.execute(&db)
	.await
	.unwrap();
	sweep().await;
	assert_eq!(crate::tests::count(&db, "backups").await, 1);

	// Without one it is lost: the schedule goes on, and the prune says what happened.
	sqlx::query("DELETE FROM jobs").execute(&db).await.unwrap();
	sweep().await;
	assert_eq!(crate::tests::count(&db, "backups").await, 2);
	crate::backups::prune_failed(&db).await.unwrap();
	let (status, error): (String, String) =
		sqlx::query_as("SELECT status, error FROM backups WHERE id = $1")
			.bind(backup)
			.fetch_one(&db)
			.await
			.unwrap();
	assert_eq!(
		(status.as_str(), error.as_str()),
		("failed", "lost: no job ran this backup for 6 hours")
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn the_first_prune_after_an_upgrade_deletes_three_thousand_scans_in_batches(db: PgPool) {
	let w = World::new(db.clone()).await;
	sqlx::query(
		"INSERT INTO image_scans (id, team_id, server_id, image_ref, status, finished_at, created_at)
		SELECT 5000000 + n, $1, $2, 'img', 'succeeded', NOW() - INTERVAL '90 days', NOW() - INTERVAL '90 days'
		FROM generate_series(1, 3000) n",
	)
	.bind(w.team)
	.bind(w.local)
	.execute(&db)
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO scan_findings (scan_id, vuln_id, package, version, severity)
		SELECT 5000000 + n, 'CVE-1', 'p', '1', 'low' FROM generate_series(1, 3000) n",
	)
	.execute(&db)
	.await
	.unwrap();
	let removed = crate::scanning::prune(&db).await.unwrap();
	assert_eq!(removed, 3000);
	assert_eq!(crate::tests::count(&db, "image_scans").await, 0);
	assert_eq!(crate::tests::count(&db, "scan_findings").await, 0);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_deploy_queued_while_the_delete_waits_on_the_server_is_refused(db: PgPool) {
	let w = World::new(db.clone()).await;
	let host = Host::default();
	host.serve(&db, &w.s.config.local_agent_socket);
	host.hold.store(true, std::sync::atomic::Ordering::SeqCst);
	let app = w.create_app("web").await;
	running_deploy(&w, app, "succeeded").await;
	let delete = tokio::spawn({
		let (router, token, uri) = (
			w.app.clone(),
			w.token.clone(),
			format!(
				"/api/v1/teams/{}/projects/{}/applications/{app}",
				w.team, w.project
			),
		);
		async move { call(&router, "DELETE", &uri, Some(&token), None).await }
	});
	host.entered.notified().await;

	// The delete is blocked in its call to the server: nothing may queue a deploy meanwhile.
	let (status, body) = w
		.send(
			"POST",
			&format!("/projects/{}/applications/{app}/deployments", w.project),
			Some(json!({})),
		)
		.await;
	assert_eq!(status, StatusCode::CONFLICT, "{body}");
	assert_eq!(body["error"], "This application is being deleted.");
	let (status, body) = w.delete_app(app).await;
	assert_eq!(status, StatusCode::CONFLICT, "{body}");
	assert_eq!(body["error"], "This application is already being deleted.");

	host.release.notify_one();
	let (status, body) = delete.await.unwrap();
	assert!(status.is_success(), "{status} {body}");
	assert_eq!(
		w.count("SELECT COUNT(*) FROM applications WHERE id = $1", app)
			.await,
		0
	);
}
