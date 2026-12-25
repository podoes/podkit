//! The order in which transactions under a project or a server lock their rows (#493). A cycle of
//! waits is a deadlock, and Postgres ends it by aborting one transaction after a second, so a
//! request answers 500 or a scan is lost. Each test stands the statement that must come first in
//! the way `race_tests` does: a transaction holds what the other waits for, until both have been
//! seen waiting in `pg_stat_activity`. The audit these tests belong to is in
//! `verification/README.md`.
//! `cargo test -p podkit-core --lib -- projects::lock_order_tests`.

use axum::http::StatusCode;
use serde_json::json;
use sqlx::PgPool;

use super::race_tests::{World, holding};
use crate::ids::{ApplicationId, ProjectId, ScanId, TeamId};
use crate::teams::delete_tests::until_waiting;
use crate::tests::{db_test, rows_pointing_at};

/// Ends the test when a deadlock leaves neither side finished: Postgres aborts one after a
/// second, so thirty seconds mean a hang of another kind.
async fn finished<T>(task: tokio::task::JoinHandle<T>) -> T {
	tokio::time::timeout(std::time::Duration::from_secs(30), task)
		.await
		.expect("a transaction did not finish in 30 seconds")
		.unwrap()
}

/// A git application on `server`, the kind a preview copies.
async fn git_app(w: &World, project: i64, server: i64, slug: &str) -> ApplicationId {
	let (s, body) = w
		.send(
			"POST",
			&format!("/projects/{project}/applications"),
			Some(json!({
				"name": slug, "slug": slug, "server_id": server,
				"repo_url": "https://example.com/r.git", "git_ref": "main",
				"container_port": 80,
			})),
		)
		.await;
	assert_eq!(s, StatusCode::OK, "create the application: {body}");
	ApplicationId(body["id"].as_i64().unwrap())
}

/// A preview that deletes the server it runs on at the same moment. The preview holds the
/// application it copies (`FOR UPDATE`) and then inserts the copy, whose foreign key wants the
/// server; the delete holds the server and wants every application that still points at it.
/// The preview takes the server first, so the delete waits for it and then finds the copy.
#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_preview_copying_an_application_and_the_delete_of_its_server_do_not_deadlock(db: PgPool) {
	let w = World::new(db.clone()).await;
	let project = w.project("web").await;
	let server = w.remote("edge").await;
	let source = git_app(&w, project, server, "web").await;
	let team = TeamId(w.team);

	let preview_id = crate::ids::PreviewId::generate();
	sqlx::query(
		"INSERT INTO previews (id, team_id, project_id, application_id, number, title, head_sha,
			head_ref, head_repo, from_fork, state)
		VALUES ($1, $2, $3, $4, 7, 'A change', 'abc', 'feature', '', FALSE, 'queued')",
	)
	.bind(preview_id)
	.bind(team)
	.bind(project)
	.bind(source)
	.execute(&db)
	.await
	.unwrap();
	let preview = crate::previews::find_for_pr(&db, source, 7)
		.await
		.unwrap()
		.unwrap();
	let application = crate::applications::find_by_id(&db, source)
		.await
		.unwrap()
		.unwrap();
	let settings = crate::previews::Settings {
		enabled: true,
		..crate::previews::Settings::default()
	};

	// The copy's environment is the first thing the preview inserts after it holds the
	// application: an environment of the same slug, not yet committed, keeps it there.
	let mut pause = db.begin().await.unwrap();
	crate::environments::insert(
		&mut *pause,
		ProjectId(project),
		"PR 7",
		&crate::previews::plan::env_slug(7, &application.slug),
	)
	.await
	.unwrap();

	let making = tokio::spawn({
		let state = w.state.clone();
		async move { crate::previews::build::make(&state, &preview, &application, &settings).await }
	});
	until_waiting(&db, 1).await;
	let deleting = tokio::spawn({
		let w = w.clone();
		async move { w.delete_server(server).await }
	});
	until_waiting(&db, 2).await;
	pause.rollback().await.unwrap();

	let made = finished(making).await;
	assert!(
		matches!(made, Ok(true)),
		"the preview was not made: {made:?}"
	);
	let (status, body) = finished(deleting).await;
	assert_eq!(status, StatusCode::CONFLICT, "{body}");
	assert_eq!(
		body["error"],
		"This server still runs applications, databases or storage buckets. Remove them first."
	);
	let applications: i64 =
		sqlx::query_scalar("SELECT COUNT(*) FROM applications WHERE server_id = $1")
			.bind(server)
			.fetch_one(&db)
			.await
			.unwrap();
	assert_eq!(applications, 2, "the application and its preview copy");
}

/// Every table with a foreign key to `servers`, and what a delete of the server does with its
/// rows. A table that is not here has not been read for its lock order against
/// `servers::service::remove`: read it (the table is in `verification/README.md`), then add it.
const SERVER_TABLES: [(&str, &str); 31] = [
	("app_build_settings", "SET NULL"),
	("application_moves", "SET NULL"),
	("applications", "RESTRICT"),
	("applications", "SET NULL"),
	("buckets", "RESTRICT"),
	("build_settings", "SET NULL"),
	("bundle_stopped", "CASCADE"),
	("control_plane_backup_settings", "SET NULL"),
	("cron_tasks", "CASCADE"),
	("databases", "RESTRICT"),
	("environment_servers", "CASCADE"),
	("failover_attempts", "CASCADE"),
	("image_scans", "CASCADE"),
	("jobs", "CASCADE"),
	("metric_alerts", "CASCADE"),
	("model_files", "RESTRICT"),
	("models", "RESTRICT"),
	("networks", "CASCADE"),
	("sandboxes", "CASCADE"),
	("server_build_settings", "CASCADE"),
	("server_drains", "CASCADE"),
	("server_drains", "SET NULL"),
	("server_egress", "CASCADE"),
	("server_firewall_rules", "CASCADE"),
	("server_firewalls", "CASCADE"),
	("server_grants", "CASCADE"),
	("server_metrics", "CASCADE"),
	("server_tunnels", "CASCADE"),
	("stacks", "RESTRICT"),
	("volume_sources", "RESTRICT"),
	("volumes", "RESTRICT"),
];

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn every_table_that_points_at_a_server_has_been_read_for_its_lock_order(db: PgPool) {
	let found: Vec<(String, String)> = sqlx::query_as(
		"SELECT DISTINCT c.conrelid::regclass::text COLLATE \"C\",
			CASE c.confdeltype WHEN 'c' THEN 'CASCADE' WHEN 'r' THEN 'RESTRICT'
				WHEN 'n' THEN 'SET NULL' ELSE c.confdeltype::text END
		FROM pg_constraint c WHERE c.contype = 'f' AND c.confrelid = 'servers'::regclass
		ORDER BY 1, 2",
	)
	.fetch_all(&db)
	.await
	.unwrap();
	let audited: Vec<(String, String)> = SERVER_TABLES
		.iter()
		.map(|(t, v)| ((*t).to_owned(), (*v).to_owned()))
		.collect();
	assert_eq!(found, audited);
}

/// The first environment of a project.
async fn environment_of(db: &PgPool, project: i64) -> i64 {
	sqlx::query_scalar(
		"SELECT id FROM environments WHERE project_id = $1 ORDER BY position LIMIT 1",
	)
	.bind(project)
	.fetch_one(db)
	.await
	.unwrap()
}

/// A request that adds a row naming `server`: a scheduled task, a metric alert, an environment's
/// pool.
#[derive(Clone, Copy, Debug)]
enum Names {
	Task,
	Alert,
	Pool,
}

impl Names {
	const ALL: [Self; 3] = [Self::Task, Self::Alert, Self::Pool];

	/// The foreign key of the row it adds, as `rows_pointing_at` shows it.
	fn column(self) -> &'static str {
		match self {
			Self::Task => "cron_tasks.server_id",
			Self::Alert => "metric_alerts.server_id",
			Self::Pool => "environment_servers.server_id",
		}
	}

	/// What a refused delete says the server is named by.
	fn label(self) -> &'static str {
		match self {
			Self::Task => "scheduled tasks",
			Self::Alert => "metric alerts",
			Self::Pool => "environment pools",
		}
	}

	async fn ask(self, w: &World, project: i64, server: i64) -> (StatusCode, serde_json::Value) {
		let environment = environment_of(&w.db, project).await;
		match self {
			Self::Task => {
				w.send(
					"POST",
					&format!("/projects/{project}/cron"),
					Some(json!({
						"environment_id": environment, "name": "nightly", "kind": "container",
						"image": "alpine:3", "command": "true", "schedule": "0 3 * * *",
						"server_id": server,
					})),
				)
				.await
			}
			Self::Alert => {
				w.send(
					"POST",
					"/notifications/alerts",
					Some(json!({
						"name": "hot", "scope": "server", "server_id": server,
						"metric": "cpu", "threshold": 90.0, "duration_minutes": 5,
					})),
				)
				.await
			}
			Self::Pool => {
				w.send(
					"PUT",
					&format!("/projects/{project}/environments/{environment}/servers"),
					Some(json!({ "server_ids": [server] })),
				)
				.await
			}
		}
	}

	/// The same row, inserted by a transaction that has not committed.
	async fn insert(
		self,
		w: &World,
		project: i64,
		server: i64,
		id: i64,
	) -> sqlx::Transaction<'static, sqlx::Postgres> {
		let mut tx = w.db.begin().await.unwrap();
		let environment = environment_of(&w.db, project).await;
		let sql = match self {
			Self::Task => {
				"INSERT INTO cron_tasks (id, project_id, environment_id, server_id, name, kind,
					image, command, schedule)
				VALUES ($1, $2, $3, $4, 'nightly', 'container', 'alpine:3', 'true', '0 3 * * *')"
			}
			Self::Alert => {
				"INSERT INTO metric_alerts (id, team_id, name, scope, server_id, metric, threshold,
					duration_minutes)
				VALUES ($1, $5, 'hot', 'server', $4, 'cpu', 90, 5)"
			}
			Self::Pool => {
				"INSERT INTO environment_servers (environment_id, server_id) VALUES ($3, $4)"
			}
		};
		sqlx::query(sql)
			.bind(id)
			.bind(project)
			.bind(environment)
			.bind(server)
			.bind(w.team)
			.execute(&mut *tx)
			.await
			.unwrap();
		tx
	}
}

/// A request that names a server a delete holds waits for the delete and is told the server is
/// gone, never 500 and never a row that names a server that is not there.
#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_request_that_names_a_server_a_delete_holds_is_not_found(db: PgPool) {
	let w = World::new(db.clone()).await;
	let project = w.project("web").await;
	for what in Names::ALL {
		for round in 0..4 {
			let server = w.remote(&format!("{what:?}-{round}")).await;
			let mut delete = holding(&db, "servers", server).await;
			let asked = tokio::spawn({
				let w = w.clone();
				async move { what.ask(&w, project, server).await }
			});
			until_waiting(&db, 1).await;
			sqlx::query("DELETE FROM servers WHERE id = $1")
				.bind(server)
				.execute(&mut *delete)
				.await
				.unwrap();
			delete.commit().await.unwrap();

			let (status, body) = finished(asked).await;
			assert_eq!(
				(status, body["error"].as_str()),
				(StatusCode::NOT_FOUND, Some("server not found")),
				"{what:?}, round {round}: {body}"
			);
			assert_eq!(
				rows_pointing_at(&db, "servers", server).await,
				Vec::<String>::new()
			);
		}
	}
}

/// A delete that meets a row that names its server and is still being committed waits for it and
/// refuses with what to remove first, and the row stands.
#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_server_delete_that_meets_a_task_an_alert_or_a_pool_refuses_and_the_row_stands(
	db: PgPool,
) {
	let w = World::new(db.clone()).await;
	let project = w.project("web").await;
	for (n, what) in (0_i64..).zip(Names::ALL) {
		let server = w.remote(&format!("{what:?}")).await;
		let adding = what.insert(&w, project, server, 9100 + n).await;
		let deleted = tokio::spawn({
			let w = w.clone();
			async move { w.delete_server(server).await }
		});
		until_waiting(&db, 1).await;
		adding.commit().await.unwrap();

		let (status, body) = finished(deleted).await;
		assert_eq!(status, StatusCode::CONFLICT, "{what:?}: {body}");
		let message = body["error"].as_str().unwrap();
		assert!(
			message.contains(what.label()),
			"{what:?} is not named in {message:?}"
		);
		assert_eq!(
			rows_pointing_at(&db, "servers", server).await,
			[format!("{}: 1", what.column())]
		);
	}
}

/// What a server's own bookkeeping keeps, in flight when the server is deleted: the delete takes
/// it with the server, and nothing is left that names the server.
#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_server_delete_that_meets_a_job_a_metric_or_a_scan_takes_it_with_the_server(db: PgPool) {
	let w = World::new(db.clone()).await;
	for (n, sql) in [
		"INSERT INTO jobs (id, kind, server_id, target_id, lock_key) VALUES (9201, 'image_scan', $1, 1, 'scan:1')",
		"INSERT INTO server_metrics (server_id, at, mem_used, mem_total, disk_used, disk_total, net_rx, net_tx)
			VALUES ($1, NOW(), 1, 2, 3, 4, 5, 6)",
		"INSERT INTO image_scans (id, team_id, server_id, image_ref) VALUES (9203, $2, $1, 'alpine:3')",
	]
	.into_iter()
	.enumerate()
	{
		let server = w.remote(&format!("edge-{n}")).await;
		let mut adding = db.begin().await.unwrap();
		sqlx::query(sql)
			.bind(server)
			.bind(w.team)
			.execute(&mut *adding)
			.await
			.unwrap();
		let deleted = tokio::spawn({
			let w = w.clone();
			async move { w.delete_server(server).await }
		});
		until_waiting(&db, 1).await;
		adding.commit().await.unwrap();

		let (status, body) = finished(deleted).await;
		assert_eq!(status, StatusCode::OK, "{sql}: {body}");
		assert_eq!(rows_pointing_at(&db, "servers", server).await, Vec::<String>::new());
	}
}

/// A scan that turned out to be a repeat moves its links to the earlier scan and is deleted
/// (`scanning::store::merge_into`), and a delete of the server takes both scans with it. The
/// merge holds a share lock on the earlier scan, which the links it adds point at, and then wants
/// the repeat's row; a delete that took the repeat first and then wanted the earlier one would
/// close the cycle. The delete takes the server's scans in id order, so it meets the earlier one
/// first and waits for the merge holding nothing.
#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_scan_merging_into_an_earlier_one_and_the_delete_of_its_server_do_not_deadlock(
	db: PgPool,
) {
	let w = World::new(db.clone()).await;
	let user = crate::ids::UserId(crate::tests::user_id(&db, "alice").await);
	for round in 0..4_i64 {
		let server = w.remote(&format!("scan-{round}")).await;
		let (earlier, repeat) = (9300 + round * 2, 9301 + round * 2);
		for (id, finished) in [(earlier, "NOW()"), (repeat, "NULL")] {
			sqlx::query(sqlx::AssertSqlSafe(format!(
				"INSERT INTO image_scans (id, team_id, server_id, image_digest, image_ref, finished_at)
				VALUES ($1, $2, $3, 'sha256:aa', 'alpine:3', {finished})"
			)))
			.bind(id)
			.bind(w.team)
			.bind(server)
			.execute(&db)
			.await
			.unwrap();
		}
		sqlx::query(
			"INSERT INTO scan_links (resource_kind, resource_id, scan_id)
			VALUES ('application', $2, $1)",
		)
		.bind(repeat)
		.bind(round)
		.execute(&db)
		.await
		.unwrap();

		let mut merge = db.begin().await.unwrap();
		crate::scanning::store::relink(&mut merge, ScanId(repeat), ScanId(earlier))
			.await
			.unwrap();
		let deleted = tokio::spawn({
			let (state, team) = (w.state.clone(), TeamId(w.team));
			async move {
				crate::servers::service::remove(&state, user, team, crate::ids::ServerId(server))
					.await
					.map(|_| ())
			}
		});
		until_waiting(&db, 1).await;
		crate::scanning::store::drop_repeat(&mut merge, ScanId(repeat))
			.await
			.unwrap_or_else(|e| panic!("round {round}: the merge was the deadlock victim: {e}"));
		merge.commit().await.unwrap();

		let removed = finished(deleted).await;
		assert!(removed.is_ok(), "round {round}: {removed:?}");
		assert_eq!(
			rows_pointing_at(&db, "servers", server).await,
			Vec::<String>::new()
		);
	}
}

/// Two people drag the environments of a project into different orders at the same moment. Each
/// updates the rows in the order it was given; one that holds the first row and wants the second
/// meets one that holds the second and wants the first. The reorder takes the rows in id order
/// first, so the second one waits for the first holding nothing.
#[db_test(migrator = "crate::db::MIGRATOR")]
async fn two_reorders_of_a_projects_environments_in_opposite_orders_do_not_deadlock(db: PgPool) {
	let w = World::new(db.clone()).await;
	let project = w.project("web").await;
	let user = crate::ids::UserId(crate::tests::user_id(&db, "alice").await);
	let (status, body) = w.create_environment(project).await;
	assert!(status.is_success(), "{body}");
	let mut ids: Vec<i64> =
		sqlx::query_scalar("SELECT id FROM environments WHERE project_id = $1 ORDER BY id")
			.bind(project)
			.fetch_all(&db)
			.await
			.unwrap();
	assert_eq!(ids.len(), 2);

	// An older reorder, in flight: it has moved the first row and not yet the second.
	let mut older = db.begin().await.unwrap();
	sqlx::query("UPDATE environments SET position = 5 WHERE id = $1")
		.bind(ids[0])
		.execute(&mut *older)
		.await
		.unwrap();
	ids.reverse();
	let newer = tokio::spawn({
		let (db, team) = (db.clone(), TeamId(w.team));
		let order: Vec<_> = ids.iter().map(|i| crate::ids::EnvironmentId(*i)).collect();
		async move {
			crate::environments::service::reorder(&db, user, team, ProjectId(project), &order).await
		}
	});
	until_waiting(&db, 1).await;
	sqlx::query("UPDATE environments SET position = 6 WHERE id = $1")
		.bind(ids[0])
		.execute(&mut *older)
		.await
		.unwrap_or_else(|e| panic!("the older reorder was the deadlock victim: {e}"));
	older.commit().await.unwrap();

	let reordered = finished(newer).await;
	assert!(reordered.is_ok(), "{reordered:?}");
}

/// Two saves of a provider's domains name them in opposite orders. Each inserts a row at a time,
/// so one that holds the first and wants the second meets one that holds the second and wants the
/// first. The save inserts them in key order, so the second one waits for the first holding
/// nothing.
#[db_test(migrator = "crate::db::MIGRATOR")]
async fn two_saves_of_a_providers_domains_in_opposite_orders_do_not_deadlock(db: PgPool) {
	let w = World::new(db.clone()).await;
	let user = crate::ids::UserId(crate::tests::user_id(&db, "alice").await);
	let provider = 9_500_i64;
	sqlx::query(
		"INSERT INTO auth_providers (id, team_id, kind, slug, name, client_id, client_secret)
		VALUES ($1, $2, 'oidc', 'idp', 'IdP', 'client', ''::bytea)",
	)
	.bind(provider)
	.bind(w.team)
	.execute(&db)
	.await
	.unwrap();

	// An older save, in flight: it has the first domain and not yet the second.
	let mut older = db.begin().await.unwrap();
	sqlx::query("INSERT INTO auth_provider_domains (provider_id, domain) VALUES ($1, 'a.example')")
		.bind(provider)
		.execute(&mut *older)
		.await
		.unwrap();
	let newer = tokio::spawn({
		let state = w.state.clone();
		let scope = crate::sso::providers::Scope::Team(TeamId(w.team));
		async move {
			crate::sso::domains::set(
				&state,
				user,
				scope,
				crate::ids::AuthProviderId(provider),
				"b.example a.example",
			)
			.await
		}
	});
	until_waiting(&db, 1).await;
	sqlx::query("INSERT INTO auth_provider_domains (provider_id, domain) VALUES ($1, 'b.example')")
		.bind(provider)
		.execute(&mut *older)
		.await
		.unwrap_or_else(|e| panic!("the older save was the deadlock victim: {e}"));
	older.commit().await.unwrap();

	let saved = finished(newer).await;
	assert!(saved.is_ok(), "{saved:?}");
}
