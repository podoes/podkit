//! Deleting a database and its point-in-time archive in the backup target.
//! `cargo test -p podkit-core --lib -- pitr::archive_tests`

use std::fmt::Write as _;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::Request;
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{delete, get};
use serde_json::json;
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

use crate::state::AppState;
use crate::tests::{call, db_test, server_id, state, user_with_team};

const BUCKET: &str = "podkit";

/// An object store with a listing and deletes, which it records. `fail_list` answers 500.
struct S3 {
	keys: Vec<String>,
	deleted: Mutex<Vec<String>>,
	fail_list: bool,
	port: u16,
}

impl S3 {
	fn deleted(&self) -> Vec<String> {
		let mut keys = self.deleted.lock().unwrap().clone();
		keys.sort();
		keys
	}
}

async fn fake_s3(keys: &[&str], fail_list: bool) -> Arc<S3> {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let s3 = Arc::new(S3 {
		keys: keys.iter().map(|k| (*k).to_owned()).collect(),
		deleted: Mutex::new(Vec::new()),
		fail_list,
		port: listener.local_addr().unwrap().port(),
	});
	let handler = s3.clone();
	let app = Router::new().fallback(move |req: Request| {
		let s3 = handler.clone();
		async move {
			let query = req.uri().query().unwrap_or("").to_owned();
			let key = req
				.uri()
				.path()
				.trim_start_matches('/')
				.trim_start_matches(&format!("{BUCKET}/"))
				.to_owned();
			if req.method() == "DELETE" {
				s3.deleted.lock().unwrap().push(key);
				return StatusCode::NO_CONTENT.into_response();
			}
			if s3.fail_list {
				return StatusCode::INTERNAL_SERVER_ERROR.into_response();
			}
			let prefix = url::form_urlencoded::parse(query.as_bytes())
				.find(|(k, _)| k == "prefix")
				.map(|(_, v)| v.into_owned())
				.unwrap_or_default();
			let contents = s3
				.keys
				.iter()
				.filter(|k| k.starts_with(&prefix))
				.fold(String::new(), |mut out, k| {
					let _ = write!(
						out,
						"<Contents><Key>{k}</Key><LastModified>2026-12-01T00:00:00.000Z</LastModified><Size>1</Size></Contents>"
					);
					out
				});
			(
				[(header::CONTENT_TYPE, "application/xml")],
				format!(
					"<ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Name>{BUCKET}</Name><MaxKeys>1000</MaxKeys><IsTruncated>false</IsTruncated>{contents}</ListBucketResult>"
				),
			)
				.into_response()
		}
	});
	tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	s3
}

/// A fake agent on the local server's socket that accepts every removal.
fn fake_agent(state: &AppState) {
	let app = Router::new()
		.route(
			"/v1/health",
			get(|| async {
				axum::Json(proto::Health {
					version: "0.1.3".to_owned(),
					podman_version: "6".to_owned(),
					features: Vec::new(),
					rootless: None,
					egress: None,
					runtimes: Vec::new(),
					default_runtime: None,
					unfiltered_routes: Vec::new(),
				})
			}),
		)
		.route(
			"/v1/services/{name}",
			delete(|| async { StatusCode::NO_CONTENT }),
		)
		.route(
			"/v1/volumes/{name}",
			delete(|| async { StatusCode::NO_CONTENT }),
		);
	let listener = tokio::net::UnixListener::bind(&state.config.local_agent_socket).unwrap();
	tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
}

struct Fx {
	db: PgPool,
	app: Router,
	token: String,
	team: i64,
	project: i64,
	database: i64,
	stop: CancellationToken,
}

impl Fx {
	/// A database that archives into a backup target under the prefix `pre`.
	async fn new(db: PgPool) -> Self {
		let state = state(db.clone());
		fake_agent(&state);
		let app = crate::routes::routes(state.clone()).await.unwrap();
		let (token, team) = user_with_team(&app, "alice").await;
		let (status, project) = call(
			&app,
			"POST",
			&format!("/api/v1/teams/{team}/projects"),
			Some(&token),
			Some(json!({ "name": "web", "slug": "web" })),
		)
		.await;
		assert!(status.is_success(), "{status} {project}");
		let project = project["id"].as_i64().unwrap();
		let server = server_id(&db, team).await;
		let (status, created) = call(
			&app,
			"POST",
			&format!("/api/v1/teams/{team}/projects/{project}/databases"),
			Some(&token),
			Some(json!({ "name": "orders", "engine": "postgres", "server_id": server })),
		)
		.await;
		assert!(status.is_success(), "{status} {created}");
		let database = created["id"].as_i64().unwrap();
		sqlx::query("DELETE FROM jobs").execute(&db).await.unwrap();
		let secret = state.secrets.encrypt("s3cret").unwrap();
		sqlx::query(
			"INSERT INTO backup_targets (id, team_id, name, endpoint, region, bucket, path_style,
				prefix, access_key_id, secret_access_key)
			VALUES (9901, $1, 'garage', $2, 'us-east-1', $3, TRUE, 'pre', 'AKID', $4)",
		)
		.bind(team)
		.bind("http://127.0.0.1:1")
		.bind(BUCKET)
		.bind(secret)
		.execute(&db)
		.await
		.unwrap();
		sqlx::query(
			"UPDATE databases SET status = 'running', container_id = 'abc', pitr_enabled = TRUE,
				backup_target_id = 9901 WHERE id = $1",
		)
		.bind(database)
		.execute(&db)
		.await
		.unwrap();
		let stop = CancellationToken::new();
		tokio::spawn(crate::jobs::worker::run_dispatcher(state, stop.clone()));
		Self {
			db,
			app,
			token,
			team,
			project,
			database,
			stop,
		}
	}

	async fn delete(&self, purge: bool) {
		let (status, body) = call(
			&self.app,
			"DELETE",
			&format!(
				"/api/v1/teams/{}/projects/{}/databases/{}?purge_data={purge}",
				self.team, self.project, self.database
			),
			Some(&self.token),
			None,
		)
		.await;
		assert!(status.is_success(), "{status} {body}");
		for _ in 0..600 {
			let left: i64 = sqlx::query_scalar("SELECT count(*) FROM databases WHERE id = $1")
				.bind(self.database)
				.fetch_one(&self.db)
				.await
				.unwrap();
			if left == 0 {
				return;
			}
			tokio::time::sleep(Duration::from_millis(50)).await;
		}
		panic!("the database was never removed");
	}
}

impl Drop for Fx {
	fn drop(&mut self) {
		self.stop.cancel();
	}
}

fn archive(database: i64) -> Vec<String> {
	vec![
		format!("pre/pitr/db-{database}/base/20261206T030000Z.tar.gz"),
		format!("pre/pitr/db-{database}/wal/000000010000000000000010.gz"),
		format!("pre/pitr/db-{database}/wal/000000010000000000000011.gz"),
	]
}

/// The database's id is made with the fixture, so the store is made after it and the target
/// pointed at it.
async fn stand_in(
	db: &PgPool,
	with: impl Fn(i64) -> Vec<String>,
	fail_list: bool,
) -> (Fx, Arc<S3>) {
	let fx = Fx::new(db.clone()).await;
	let keys = with(fx.database);
	let refs: Vec<&str> = keys.iter().map(String::as_str).collect();
	let s3 = fake_s3(&refs, fail_list).await;
	sqlx::query("UPDATE backup_targets SET endpoint = $1 WHERE id = 9901")
		.bind(format!("http://127.0.0.1:{}", s3.port))
		.execute(db)
		.await
		.unwrap();
	(fx, s3)
}

/// Neighbours of the archive: another database whose id starts the same, and a dump.
fn with_neighbours(database: i64) -> Vec<String> {
	let mut keys = archive(database);
	keys.push(format!(
		"pre/pitr/db-{database}0/wal/000000010000000000000010.gz"
	));
	keys.push(format!("pre/db-{database}/dump.sql.gz"));
	keys
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn purging_a_database_removes_its_archive_and_nothing_else(db: PgPool) {
	let (fx, s3) = stand_in(&db, with_neighbours, false).await;
	fx.delete(true).await;
	let mut want = archive(fx.database);
	want.sort();
	assert_eq!(s3.deleted(), want);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn deleting_a_database_and_keeping_its_data_keeps_its_archive(db: PgPool) {
	let (fx, s3) = stand_in(&db, with_neighbours, false).await;
	fx.delete(false).await;
	assert_eq!(s3.deleted(), Vec::<String>::new());
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_backup_target_that_cannot_be_listed_does_not_hold_the_purge_back(db: PgPool) {
	let (fx, s3) = stand_in(&db, with_neighbours, true).await;
	fx.delete(true).await;
	assert_eq!(s3.deleted(), Vec::<String>::new());
}
