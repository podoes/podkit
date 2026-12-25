//! The preflight verdicts, and the upgrade state machine against a stand-in agent.
//! `cargo test -p podkit-core --lib -- databases::upgrade`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use proto::{UpgradeDatabase, UpgradeProbe};
use serde_json::{Value, json};
use sqlx::PgPool;
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;

use super::preflight::{Facts, Finding, Level, preflight};
use crate::jobs::{self, JobKind};
use crate::state::AppState;
use crate::tests::{call, db_test, join_by_invite, server_id, state, user_with_team};

fn probe() -> UpgradeProbe {
	UpgradeProbe {
		databases: vec![UpgradeDatabase {
			name: "podkit".to_owned(),
			bytes: 1 << 30,
			encoding: "UTF8".to_owned(),
			collate: "en_US.utf8".to_owned(),
			allow_connections: true,
			extensions: vec!["plpgsql".to_owned()],
		}],
		target_extensions: vec!["citext".to_owned(), "plpgsql".to_owned()],
		free_bytes: Some(10 << 30),
		..UpgradeProbe::default()
	}
}

fn facts() -> Facts<'static> {
	Facts {
		running: true,
		pitr_enabled: false,
		has_backup_target: true,
		last_backup: None,
		now: OffsetDateTime::UNIX_EPOCH,
		backed_up_database: "podkit",
	}
}

fn at_level(findings: &[Finding], level: Level) -> Vec<&'static str> {
	findings
		.iter()
		.filter(|f| f.level == level)
		.map(|f| f.title)
		.collect()
}

#[test]
fn a_clean_database_passes() {
	let findings = preflight(&probe(), &facts());
	assert_eq!(at_level(&findings, Level::Block), Vec::<&str>::new());
	assert_eq!(at_level(&findings, Level::Warning), Vec::<&str>::new());
}

#[test]
fn a_missing_extension_blocks_and_is_named() {
	let mut report = probe();
	report.databases[0].extensions.push("postgis".to_owned());
	let findings = preflight(&report, &facts());
	assert_eq!(
		at_level(&findings, Level::Block),
		["Extensions in the new image"]
	);
	let detail = &findings
		.iter()
		.find(|f| f.level == Level::Block)
		.unwrap()
		.detail;
	assert!(detail.contains("postgis (database podkit)"), "{detail}");
}

#[test]
fn too_little_disk_blocks() {
	let mut report = probe();
	// The data is 1 GB; a copy needs a fifth more and half a gigabyte.
	report.free_bytes = Some((1 << 30) + (1 << 29));
	assert_eq!(
		at_level(&preflight(&report, &facts()), Level::Block),
		["Disk space for a second copy"]
	);
}

#[test]
fn point_in_time_recovery_and_a_missing_backup_target_warn() {
	let findings = preflight(
		&probe(),
		&Facts {
			pitr_enabled: true,
			has_backup_target: false,
			..facts()
		},
	);
	assert_eq!(
		at_level(&findings, Level::Warning),
		["Point-in-time recovery", "Backup"]
	);
	assert!(at_level(&findings, Level::Block).is_empty());
}

#[test]
fn what_a_dump_would_lose_blocks() {
	let mut report = probe();
	report.prepared_transactions = 1;
	report.tablespaces = 1;
	report.maintenance_database_settings = 1;
	report.databases.push(UpgradeDatabase {
		name: "closed".to_owned(),
		encoding: "UTF8".to_owned(),
		collate: "C".to_owned(),
		allow_connections: false,
		..UpgradeDatabase::default()
	});
	assert_eq!(
		at_level(&preflight(&report, &facts()), Level::Block),
		[
			"Databases that take no connections",
			"Prepared transactions",
			"Tablespaces",
			"Settings of the postgres database",
		]
	);
}

/// What the stand-in agent was asked, in order, and how it answers.
#[derive(Default)]
struct Agent {
	asked: Mutex<Vec<(&'static str, Value)>>,
	old: Mutex<bool>,
	/// The message the next copies fail with.
	copy_fails: Mutex<Option<String>>,
	/// Whether deploys fail.
	deploy_fails: Mutex<bool>,
	probe: Mutex<UpgradeProbe>,
	/// The data volumes deployed, the latest last: what the agent records.
	served: Mutex<Vec<String>>,
	/// Volumes that are gone.
	missing: Mutex<Vec<String>>,
}

impl Agent {
	fn take(&self) -> Vec<(&'static str, Value)> {
		std::mem::take(&mut self.asked.lock().unwrap())
	}

	fn record(&self, what: &'static str, value: Value) {
		self.asked.lock().unwrap().push((what, value));
	}
}

fn ndjson(event: &proto::Event) -> axum::response::Response {
	let line = serde_json::to_string(event).unwrap();
	(
		[(header::CONTENT_TYPE, "application/x-ndjson")],
		format!("{line}\n"),
	)
		.into_response()
}

#[allow(clippy::too_many_lines, reason = "one stand-in route after another")]
fn serve_agent(state: &AppState) -> Arc<Agent> {
	let agent = Arc::new(Agent::default());
	*agent.probe.lock().unwrap() = probe();
	let app = Router::new()
		.route(
			"/v1/health",
			get(|State(a): State<Arc<Agent>>| async move {
				let features = if *a.old.lock().unwrap() {
					vec![]
				} else {
					vec![proto::FEATURE_DATABASE_UPGRADE]
				};
				Json(json!({ "version": "0.2.9", "podman_version": "5", "features": features }))
			}),
		)
		.route(
			"/v1/deploy",
			post(|State(a): State<Arc<Agent>>, body: Bytes| async move {
				let spec: Value = serde_json::from_slice(&body).unwrap();
				let service = spec["service"].as_str().unwrap().to_owned();
				if let Some(volume) = spec["volumes"][0]["name"].as_str() {
					let mut served = a.served.lock().unwrap();
					served.retain(|v| v != volume);
					served.push(volume.to_owned());
				}
				a.record("deploy", spec);
				if *a.deploy_fails.lock().unwrap() {
					return ndjson(&proto::Event::Failed {
						message: "no room".to_owned(),
					});
				}
				ndjson(&proto::Event::Deployed {
					container_id: format!("ctr-{service}"),
					image: "image".to_owned(),
					commit_sha: None,
				})
			}),
		)
		.route("/v1/containers", get(|| async { Json(json!([])) }))
		.route(
			"/v1/database-upgrades/probe",
			post(
				|State(a): State<Arc<Agent>>| async move { Json(a.probe.lock().unwrap().clone()) },
			),
		)
		.route(
			"/v1/database-upgrades",
			post(
				|State(a): State<Arc<Agent>>, Json(body): Json<Value>| async move {
					a.record("copy", body);
					match a.copy_fails.lock().unwrap().clone() {
						Some(message) => ndjson(&proto::Event::Failed { message }),
						None => ndjson(&proto::Event::Done),
					}
				},
			),
		)
		.route(
			"/v1/database-upgrades/{id}",
			delete(|State(a): State<Arc<Agent>>| async move {
				a.record("clear", Value::Null);
				StatusCode::NO_CONTENT
			})
			.get(
				|State(a): State<Arc<Agent>>, Query(q): Query<HashMap<String, String>>| async move {
					Json(proto::DatabaseVolumes {
						served: a.served.lock().unwrap().clone(),
						exists: !a.missing.lock().unwrap().contains(&q["volume"]),
					})
				},
			),
		)
		.route(
			"/v1/services/{name}",
			delete(
				|State(a): State<Arc<Agent>>, Path(name): Path<String>| async move {
					a.record("delete_service", json!(name));
					StatusCode::NO_CONTENT
				},
			),
		)
		.route(
			"/v1/volumes/{name}",
			delete(
				|State(a): State<Arc<Agent>>,
				 Path(name): Path<String>,
				 Query(q): Query<HashMap<String, String>>| async move {
					let served = a.served.lock().unwrap().clone();
					let kept = match q.get("unless").map(String::as_str) {
						Some("served") => served.contains(&name),
						Some("serving") => served.last() == Some(&name),
						_ => false,
					};
					if kept {
						return (
							StatusCode::CONFLICT,
							Json(json!({ "error": proto::VOLUME_KEPT })),
						)
							.into_response();
					}
					a.record("delete_volume", json!(name));
					StatusCode::NO_CONTENT.into_response()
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

	async fn send_as(
		&self,
		token: &str,
		method: &str,
		rest: &str,
		body: Option<Value>,
	) -> (StatusCode, Value) {
		let uri = format!(
			"/api/v1/teams/{}/projects/{}{rest}",
			self.team, self.project
		);
		call(&self.app, method, &uri, Some(token), body).await
	}

	async fn send(&self, method: &str, rest: &str, body: Option<Value>) -> (StatusCode, Value) {
		self.send_as(&self.token, method, rest, body).await
	}

	/// A running Postgres 17 database called `pg`.
	async fn database(&self) -> i64 {
		let (s, made) = self
			.send(
				"POST",
				"/databases",
				Some(json!({ "name": "pg", "engine": "postgres", "version": "17",
					"server_id": self.server })),
			)
			.await;
		assert!(s.is_success(), "{made}");
		let id = made["id"].as_i64().unwrap();
		self.run(JobKind::DatabaseProvision, id).await.unwrap();
		self.agent.take();
		id
	}

	/// Runs the newest job as the worker does, failure handling included.
	async fn run(&self, kind: JobKind, id: i64) -> Result<(), String> {
		let job = jobs::latest_for(&self.db, kind, id)
			.await
			.unwrap()
			.expect("a queued job");
		let mut log = self.state.logs.open(job.id).await.unwrap();
		let result =
			crate::databases::run::run(&self.state, &job, &CancellationToken::new(), &mut log)
				.await;
		log.finish().await;
		sqlx::query("UPDATE jobs SET status = 'succeeded' WHERE id = $1")
			.bind(job.id)
			.execute(&self.db)
			.await
			.unwrap();
		if let Err(failure) = &result {
			jobs::fail_target(&self.state, kind, id, failure).await;
		}
		result.map_err(|e| format!("{e:?}"))
	}

	async fn upgrade(&self, id: i64) {
		let (s, body) = self
			.send(
				"POST",
				&format!("/databases/{id}/upgrade"),
				// There is no backup target, which is a warning.
				Some(json!({ "version": "18", "acknowledge_warnings": true })),
			)
			.await;
		assert_eq!(s, StatusCode::ACCEPTED, "{body}");
	}

	async fn status(&self, id: i64) -> Value {
		let (s, body) = self
			.send("GET", &format!("/databases/{id}/upgrade"), None)
			.await;
		assert!(s.is_success(), "{body}");
		body["upgrade"].clone()
	}

	/// The database's (status, version).
	async fn row(&self, id: i64) -> (String, String) {
		sqlx::query_as("SELECT status, version FROM databases WHERE id = $1")
			.bind(id)
			.fetch_one(&self.db)
			.await
			.unwrap()
	}

	async fn upgrade_id(&self, id: i64) -> i64 {
		sqlx::query_scalar("SELECT MAX(id) FROM database_upgrades WHERE database_id = $1")
			.bind(id)
			.fetch_one(&self.db)
			.await
			.unwrap()
	}

	async fn set_phase(&self, id: i64, phase: &str) {
		sqlx::query(
			"UPDATE database_upgrades SET phase = $2
			WHERE id = (SELECT MAX(id) FROM database_upgrades WHERE database_id = $1)",
		)
		.bind(id)
		.bind(phase)
		.execute(&self.db)
		.await
		.unwrap();
	}
}

/// What a deploy mounted and ran: (image, volume, path).
fn deployed(asked: &[(&'static str, Value)]) -> (String, String, String) {
	let (_, spec) = asked
		.iter()
		.rfind(|(what, _)| *what == "deploy")
		.expect("a deploy");
	let field = |v: &Value| v.as_str().unwrap().to_owned();
	(
		field(&spec["source"]["reference"]),
		field(&spec["volumes"][0]["name"]),
		field(&spec["volumes"][0]["path"]),
	)
}

fn old_server(id: i64) -> (String, String, String) {
	(
		"docker.io/library/postgres:17-alpine".to_owned(),
		format!("podkit-db-{id}-data"),
		"/var/lib/postgresql/data".to_owned(),
	)
}

fn new_server(id: i64, upgrade: i64) -> (String, String, String) {
	(
		"docker.io/library/postgres:18-alpine".to_owned(),
		format!("podkit-db-{id}-data-g{upgrade}"),
		"/var/lib/postgresql".to_owned(),
	)
}

fn volumes_deleted(asked: &[(&'static str, Value)]) -> Vec<String> {
	asked
		.iter()
		.filter(|(what, _)| *what == "delete_volume")
		.map(|(_, name)| name.as_str().unwrap().to_owned())
		.collect()
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn an_upgrade_copies_into_a_new_volume_and_serves_from_it(db: PgPool) {
	let f = Fx::new(db).await;
	let id = f.database().await;
	f.upgrade(id).await;
	assert_eq!(f.row(id).await, ("upgrading".to_owned(), "17".to_owned()));
	for (method, rest, body) in [
		("POST", format!("/databases/{id}/stop"), None),
		("POST", format!("/databases/{id}/restart"), None),
		("PUT", format!("/databases/{id}/settings"), Some(json!({}))),
		("DELETE", format!("/databases/{id}?purge_data=true"), None),
		("PUT", format!("/databases/{id}/pooler"), Some(json!({}))),
	] {
		let (s, answer) = f.send(method, &rest, body).await;
		assert_eq!(s, StatusCode::CONFLICT, "{method} {rest}: {answer}");
		assert_eq!(
			answer["error"], "an upgrade of this database is in progress",
			"{rest}"
		);
	}

	f.run(JobKind::DatabaseUpgrade, id).await.unwrap();
	let upgrade = f.upgrade_id(id).await;
	let asked = f.agent.take();
	assert_eq!(
		asked.iter().map(|(what, _)| *what).collect::<Vec<_>>(),
		["copy", "clear", "deploy"]
	);
	let copy = &asked[0].1;
	assert_eq!(copy["old_volume"], format!("podkit-db-{id}-data"));
	// A generated id, which a restored control plane does not hand out again.
	assert!(upgrade > 1 << 53, "{upgrade}");
	assert_eq!(
		copy["new_volume"],
		format!("podkit-db-{id}-data-g{upgrade}")
	);
	assert_eq!(copy["from_major"], 17);
	assert_eq!(deployed(&asked), new_server(id, upgrade));
	assert_eq!(f.row(id).await, ("running".to_owned(), "18".to_owned()));
	let status = f.status(id).await;
	assert_eq!(status["phase"], "done");
	assert_eq!(status["kept_version"], "17");
	assert_eq!(status["can_roll_back"], true);
	// The old copy counts as disk: 1 GB of data.
	let used = crate::quotas::service::used(
		&f.db,
		crate::ids::TeamId(f.team),
		crate::quotas::QuotaKind::DiskMb,
		OffsetDateTime::now_utc(),
	)
	.await
	.unwrap();
	assert_eq!(used, 1024);
	let days: i32 = sqlx::query_scalar(
		"SELECT ROUND(EXTRACT(EPOCH FROM kept_until - NOW()) / 86400)::int FROM database_upgrades",
	)
	.fetch_one(&f.db)
	.await
	.unwrap();
	assert_eq!(days, 7);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_failed_copy_leaves_the_old_version_serving_and_says_nothing_of_its_data(db: PgPool) {
	let f = Fx::new(db).await;
	let id = f.database().await;
	*f.agent.copy_fails.lock().unwrap() =
		Some("the copy failed: ERROR: invalid input: \"s3cret-row\"".to_owned());
	f.upgrade(id).await;
	let failure = f.run(JobKind::DatabaseUpgrade, id).await.unwrap_err();
	assert!(!failure.contains("s3cret"), "{failure}");
	let upgrade = f.upgrade_id(id).await;
	let asked = f.agent.take();
	assert_eq!(deployed(&asked), old_server(id));
	assert_eq!(f.row(id).await, ("running".to_owned(), "17".to_owned()));
	let status = f.status(id).await;
	assert_eq!(status["phase"], "failed");
	assert_eq!(
		status["error"],
		"the copy failed: the server's error is in the job log"
	);
	// Only the partial copy goes, never the data that serves.
	let deleted = volumes_deleted(&asked);
	assert_eq!(
		deleted,
		[
			format!("podkit-db-{id}-data-g{upgrade}"),
			format!("podkit-db-{id}-wal-g{upgrade}"),
		]
	);
	assert!(status["kept_version"].is_null(), "{status}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn an_upgrade_cut_off_at_any_step_ends_on_exactly_one_version(db: PgPool) {
	let f = Fx::new(db).await;
	let id = f.database().await;

	// Before anything was touched.
	f.upgrade(id).await;
	f.set_phase(id, "preparing").await;
	f.run(JobKind::DatabaseUpgrade, id).await.unwrap_err();
	assert_eq!(f.row(id).await, ("running".to_owned(), "17".to_owned()));
	assert!(f.agent.take().is_empty());

	// While copying: the temporary containers go before the old server starts.
	f.upgrade(id).await;
	f.set_phase(id, "copying").await;
	f.run(JobKind::DatabaseUpgrade, id).await.unwrap();
	let asked = f.agent.take();
	assert_eq!(asked[0].0, "clear");
	assert_eq!(asked[1].0, "deploy");
	assert_eq!(deployed(&asked), old_server(id));
	assert_eq!(f.row(id).await, ("running".to_owned(), "17".to_owned()));

	// Just after the swap: the new one is started, again until it works.
	*f.agent.deploy_fails.lock().unwrap() = true;
	f.upgrade(id).await;
	f.run(JobKind::DatabaseUpgrade, id).await.unwrap_err();
	let upgrade = f.upgrade_id(id).await;
	assert_eq!(f.row(id).await, ("upgrading".to_owned(), "18".to_owned()));
	assert_eq!(f.status(id).await["phase"], "swapped");
	f.agent.take();
	// Not at once; after a minute the status sync queues it again.
	super::reconcile(&f.state, crate::ids::ServerId(f.server))
		.await
		.unwrap();
	let queued = "SELECT COUNT(*) FROM jobs WHERE kind = 'database_upgrade' AND status = 'queued'";
	let count: i64 = sqlx::query_scalar(queued).fetch_one(&f.db).await.unwrap();
	assert_eq!(count, 0);
	sqlx::query("UPDATE database_upgrades SET updated_at = NOW() - INTERVAL '2 minutes'")
		.execute(&f.db)
		.await
		.unwrap();
	super::reconcile(&f.state, crate::ids::ServerId(f.server))
		.await
		.unwrap();
	let count: i64 = sqlx::query_scalar(queued).fetch_one(&f.db).await.unwrap();
	assert_eq!(count, 1);
	*f.agent.deploy_fails.lock().unwrap() = false;
	f.run(JobKind::DatabaseUpgrade, id).await.unwrap();
	assert_eq!(deployed(&f.agent.take()), new_server(id, upgrade));
	assert_eq!(f.row(id).await, ("running".to_owned(), "18".to_owned()));
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_roll_back_needs_the_name_and_delete_now_never_takes_the_serving_copy(db: PgPool) {
	let f = Fx::new(db).await;
	let id = f.database().await;
	f.upgrade(id).await;
	f.run(JobKind::DatabaseUpgrade, id).await.unwrap();
	let upgrade = f.upgrade_id(id).await;
	f.agent.take();

	let rollback = format!("/databases/{id}/upgrade/rollback");
	let (s, body) = f
		.send("POST", &rollback, Some(json!({ "confirm": "PG" })))
		.await;
	assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
	assert_eq!(f.row(id).await, ("running".to_owned(), "18".to_owned()));
	let (s, body) = f
		.send("POST", &rollback, Some(json!({ "confirm": "pg" })))
		.await;
	assert_eq!(s, StatusCode::ACCEPTED, "{body}");
	f.run(JobKind::DatabaseUpgrade, id).await.unwrap();
	let asked = f.agent.take();
	assert_eq!(
		asked.iter().map(|(what, _)| *what).collect::<Vec<_>>(),
		["clear", "delete_service", "delete_service", "deploy"]
	);
	assert_eq!(deployed(&asked), old_server(id));
	assert_eq!(f.row(id).await, ("running".to_owned(), "17".to_owned()));
	let status = f.status(id).await;
	assert_eq!(status["phase"], "rolled_back");
	assert_eq!(status["kept_version"], "18");
	assert_eq!(status["can_roll_back"], false);

	// A second upgrade would leave a third copy.
	let (s, body) = f
		.send(
			"POST",
			&format!("/databases/{id}/upgrade"),
			Some(json!({ "version": "18" })),
		)
		.await;
	assert_eq!(s, StatusCode::CONFLICT, "{body}");

	let kept = format!("/databases/{id}/upgrade/kept-copy");
	let (s, body) = f.send("DELETE", &kept, None).await;
	assert_eq!(s, StatusCode::ACCEPTED, "{body}");
	f.run(JobKind::DatabaseUpgrade, id).await.unwrap();
	assert_eq!(
		volumes_deleted(&f.agent.take()),
		[
			format!("podkit-db-{id}-data-g{upgrade}"),
			format!("podkit-db-{id}-wal-g{upgrade}"),
		]
	);
	let (s, body) = f.send("DELETE", &kept, None).await;
	assert_eq!(s, StatusCode::CONFLICT, "{body}");

	// After an upgrade the kept copy is the old one.
	f.upgrade(id).await;
	f.run(JobKind::DatabaseUpgrade, id).await.unwrap();
	f.agent.take();
	let upgrade = f.upgrade_id(id).await;
	sqlx::query("UPDATE database_upgrades SET kept_until = NOW() WHERE phase = 'done'")
		.execute(&f.db)
		.await
		.unwrap();
	// Even a row that says the serving copy is due removes nothing.
	sqlx::query("UPDATE databases SET generation = 0 WHERE id = $1")
		.bind(id)
		.execute(&f.db)
		.await
		.unwrap();
	jobs::enqueue(
		&f.state,
		JobKind::DatabaseUpgrade,
		crate::ids::ServerId(f.server),
		id,
		crate::jobs::LockKey::Database(crate::ids::DatabaseId(id)),
	)
	.await
	.unwrap();
	f.run(JobKind::DatabaseUpgrade, id).await.unwrap();
	assert_eq!(volumes_deleted(&f.agent.take()), Vec::<String>::new());
	sqlx::query("UPDATE databases SET generation = $2 WHERE id = $1")
		.bind(id)
		.bind(upgrade)
		.execute(&f.db)
		.await
		.unwrap();
	jobs::enqueue(
		&f.state,
		JobKind::DatabaseUpgrade,
		crate::ids::ServerId(f.server),
		id,
		crate::jobs::LockKey::Database(crate::ids::DatabaseId(id)),
	)
	.await
	.unwrap();
	f.run(JobKind::DatabaseUpgrade, id).await.unwrap();
	assert_eq!(
		volumes_deleted(&f.agent.take()),
		[
			format!("podkit-db-{id}-data"),
			format!("podkit-db-{id}-wal"),
		]
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn blocks_warnings_old_agents_and_roles_are_refused(db: PgPool) {
	let f = Fx::new(db).await;
	let id = f.database().await;
	let path = format!("/databases/{id}/upgrade");
	let start = |ack: bool| Some(json!({ "version": "18", "acknowledge_warnings": ack }));

	f.agent.probe.lock().unwrap().free_bytes = Some(1);
	let (s, body) = f.send("POST", &path, start(true)).await;
	assert_eq!(s, StatusCode::CONFLICT, "{body}");
	assert!(
		body["error"]
			.as_str()
			.unwrap()
			.starts_with("the preflight blocks the upgrade. Disk space for a second copy:"),
		"{body}"
	);

	*f.agent.probe.lock().unwrap() = probe();
	f.agent.probe.lock().unwrap().connections = 2;
	let (s, body) = f.send("POST", &path, start(false)).await;
	assert_eq!(s, StatusCode::CONFLICT, "{body}");
	assert!(
		body["error"]
			.as_str()
			.unwrap()
			.starts_with("acknowledge the warnings"),
		"{body}"
	);

	*f.agent.old.lock().unwrap() = true;
	let (s, body) = f.send("POST", &path, start(true)).await;
	assert_eq!(s, StatusCode::CONFLICT, "{body}");
	assert_eq!(
		body["error"],
		"the agent on server local (version 0.2.9) is too old to upgrade databases: update podkit-agent"
	);
	*f.agent.old.lock().unwrap() = false;

	let (s, body) = f
		.send("POST", &path, Some(json!({ "version": "17" })))
		.await;
	assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");

	let (viewer, _) = user_with_team(&f.app, "vera").await;
	join_by_invite(&f.app, &f.token, f.team, &viewer, "vera@example.com", 5).await;
	let (s, body) = f.send_as(&viewer, "GET", &path, None).await;
	assert_eq!(s, StatusCode::OK, "{body}");
	for (method, rest, request) in [
		("POST", path.clone(), start(true)),
		(
			"POST",
			format!("{path}/preflight"),
			Some(json!({ "version": "18" })),
		),
		(
			"POST",
			format!("{path}/rollback"),
			Some(json!({ "confirm": "pg" })),
		),
		("DELETE", format!("{path}/kept-copy"), None),
	] {
		let (s, body) = f.send_as(&viewer, method, &rest, request).await;
		assert_eq!(s, StatusCode::FORBIDDEN, "{method} {rest}: {body}");
	}
	assert_eq!(f.row(id).await, ("running".to_owned(), "17".to_owned()));
}

async fn limit_team(f: &Fx) {
	sqlx::query(
		"INSERT INTO team_quotas (team_id, kind, hard_limit)
		VALUES ($1, 'cpu_millis', 8000), ($1, 'memory_mb', 8192)",
	)
	.bind(f.team)
	.execute(&f.db)
	.await
	.unwrap();
}

async fn unlimit_team(f: &Fx) {
	sqlx::query("DELETE FROM team_quotas WHERE team_id = $1")
		.bind(f.team)
		.execute(&f.db)
		.await
		.unwrap();
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_database_without_the_limits_the_quota_asks_for_is_never_stopped(db: PgPool) {
	let f = Fx::new(db).await;
	let id = f.database().await;
	sqlx::query("UPDATE databases SET memory_limit_mb = NULL, cpu_limit = NULL")
		.execute(&f.db)
		.await
		.unwrap();
	let path = format!("/databases/{id}/upgrade");
	let asked = Some(json!({ "version": "18", "acknowledge_warnings": true }));
	limit_team(&f).await;
	let (s, body) = f.send("POST", &path, asked.clone()).await;
	assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");

	// The quota came between the request and the copy.
	unlimit_team(&f).await;
	f.upgrade(id).await;
	limit_team(&f).await;
	let failure = f.run(JobKind::DatabaseUpgrade, id).await.unwrap_err();
	assert!(failure.contains("set a CPU limit"), "{failure}");
	assert!(f.agent.take().is_empty());
	assert_eq!(f.row(id).await, ("running".to_owned(), "17".to_owned()));

	unlimit_team(&f).await;
	f.upgrade(id).await;
	f.run(JobKind::DatabaseUpgrade, id).await.unwrap();
	limit_team(&f).await;
	let (s, body) = f
		.send(
			"POST",
			&format!("{path}/rollback"),
			Some(json!({ "confirm": "pg" })),
		)
		.await;
	assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
	assert_eq!(f.row(id).await, ("running".to_owned(), "18".to_owned()));
}

async fn queue_upgrade_job(f: &Fx, id: i64) {
	jobs::enqueue(
		&f.state,
		JobKind::DatabaseUpgrade,
		crate::ids::ServerId(f.server),
		id,
		crate::jobs::LockKey::Database(crate::ids::DatabaseId(id)),
	)
	.await
	.unwrap();
}

/// The records as a backup taken during the copy has them, after an upgrade that had finished.
async fn restore_to_copying(f: &Fx, id: i64) {
	sqlx::query(
		"UPDATE database_upgrades SET phase = 'copying', kept_until = NULL, finished_at = NULL",
	)
	.execute(&f.db)
	.await
	.unwrap();
	sqlx::query("UPDATE databases SET version = '17', generation = 0, status = 'upgrading'")
		.execute(&f.db)
		.await
		.unwrap();
	queue_upgrade_job(f, id).await;
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_restore_from_before_the_upgrade_ended_keeps_the_new_volume_and_serves_it(db: PgPool) {
	let f = Fx::new(db).await;
	let id = f.database().await;
	f.upgrade(id).await;
	f.run(JobKind::DatabaseUpgrade, id).await.unwrap();
	let upgrade = f.upgrade_id(id).await;
	f.agent.take();

	restore_to_copying(&f, id).await;
	f.run(JobKind::DatabaseUpgrade, id).await.unwrap();
	let asked = f.agent.take();
	assert_eq!(volumes_deleted(&asked), Vec::<String>::new());
	assert_eq!(deployed(&asked), new_server(id, upgrade));
	assert_eq!(f.row(id).await, ("running".to_owned(), "18".to_owned()));
	let status = f.status(id).await;
	assert_eq!(status["phase"], "done");
	assert_eq!(status["kept_version"], "17");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_restore_from_before_a_roll_back_keeps_the_old_version_serving(db: PgPool) {
	let f = Fx::new(db).await;
	let id = f.database().await;
	f.upgrade(id).await;
	f.run(JobKind::DatabaseUpgrade, id).await.unwrap();
	let upgrade = f.upgrade_id(id).await;
	// The server went back to the old volume afterwards.
	f.agent
		.served
		.lock()
		.unwrap()
		.push(format!("podkit-db-{id}-data"));
	f.agent.take();

	restore_to_copying(&f, id).await;
	f.run(JobKind::DatabaseUpgrade, id).await.unwrap();
	let asked = f.agent.take();
	assert_eq!(volumes_deleted(&asked), Vec::<String>::new());
	assert_eq!(deployed(&asked), old_server(id));
	let status = f.status(id).await;
	assert_eq!(status["phase"], "rolled_back");
	assert_eq!(status["kept_version"], "18");
	// The new copy goes when its retention ends, as it is not the one serving.
	sqlx::query("UPDATE database_upgrades SET kept_until = NOW()")
		.execute(&f.db)
		.await
		.unwrap();
	queue_upgrade_job(&f, id).await;
	f.run(JobKind::DatabaseUpgrade, id).await.unwrap();
	assert_eq!(
		volumes_deleted(&f.agent.take()),
		[
			format!("podkit-db-{id}-data-g{upgrade}"),
			format!("podkit-db-{id}-wal-g{upgrade}"),
		]
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn the_copy_the_server_ran_last_is_never_deleted_or_rolled_back_over(db: PgPool) {
	let f = Fx::new(db).await;
	let id = f.database().await;
	f.upgrade(id).await;
	f.run(JobKind::DatabaseUpgrade, id).await.unwrap();
	let old = format!("podkit-db-{id}-data");

	f.agent.missing.lock().unwrap().push(old.clone());
	let (s, body) = f
		.send(
			"POST",
			&format!("/databases/{id}/upgrade/rollback"),
			Some(json!({ "confirm": "pg" })),
		)
		.await;
	assert_eq!(s, StatusCode::CONFLICT, "{body}");
	assert_eq!(
		body["error"],
		"the PostgreSQL 17 data is no longer on the server"
	);

	// The records call the old copy unused; the server ran it last.
	f.agent.served.lock().unwrap().push(old);
	f.agent.take();
	let (s, body) = f
		.send(
			"DELETE",
			&format!("/databases/{id}/upgrade/kept-copy"),
			None,
		)
		.await;
	assert_eq!(s, StatusCode::ACCEPTED, "{body}");
	f.run(JobKind::DatabaseUpgrade, id).await.unwrap();
	assert_eq!(volumes_deleted(&f.agent.take()), Vec::<String>::new());
	let status = f.status(id).await;
	assert_eq!(status["error"], proto::VOLUME_KEPT);
	assert!(status["kept_version"].is_null(), "{status}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_volume_the_agent_refused_to_write_over_is_not_deleted(db: PgPool) {
	let f = Fx::new(db).await;
	let id = f.database().await;
	*f.agent.copy_fails.lock().unwrap() = Some(proto::UPGRADE_TARGET_EXISTS.to_owned());
	f.upgrade(id).await;
	f.run(JobKind::DatabaseUpgrade, id).await.unwrap_err();
	assert_eq!(volumes_deleted(&f.agent.take()), Vec::<String>::new());
	assert_eq!(f.row(id).await, ("running".to_owned(), "17".to_owned()));
	let status = f.status(id).await;
	assert_eq!(status["phase"], "failed");
	assert_eq!(status["error"], proto::UPGRADE_TARGET_EXISTS);
	assert!(status["kept_version"].is_null(), "{status}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn wal_is_shipped_until_the_copy_and_a_revert_asks_for_a_new_base_backup(db: PgPool) {
	let f = Fx::new(db).await;
	let id = f.database().await;
	sqlx::query(
		"INSERT INTO backup_targets
			(id, team_id, name, endpoint, region, bucket, access_key_id, secret_access_key)
		VALUES (1, $1, 't', 'http://127.0.0.1:1', 'r', 'b', 'k', 's')",
	)
	.bind(f.team)
	.execute(&f.db)
	.await
	.unwrap();
	sqlx::query("UPDATE databases SET pitr_enabled = TRUE, backup_target_id = 1")
		.execute(&f.db)
		.await
		.unwrap();

	f.upgrade(id).await;
	for (phase, shipped) in [("queued", true), ("preparing", true), ("copying", false)] {
		f.set_phase(id, phase).await;
		let found = crate::backups::pitr::shippable(&f.db).await.unwrap();
		assert_eq!(found.len(), usize::from(shipped), "{phase}");
	}

	// Cut off while copying.
	f.run(JobKind::DatabaseUpgrade, id).await.unwrap();
	let due: bool = sqlx::query_scalar(
		"SELECT pitr_enabled_at IS NOT NULL
			AND EXISTS (SELECT 1 FROM jobs WHERE kind = 'pitr_base' AND status = 'queued')
		FROM databases",
	)
	.fetch_one(&f.db)
	.await
	.unwrap();
	assert!(due);
}
