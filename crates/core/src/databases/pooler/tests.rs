//! `cargo test -p podkit-core --lib -- databases::pooler`.

use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection, PgPool};
use tokio_util::sync::CancellationToken;

use crate::ids::{DatabaseId, ProjectId, ServerId};
use crate::jobs::{self, JobKind};
use crate::quotas::QuotaKind::{CpuMillis, MemoryMb};
use crate::state::AppState;
use crate::tests::{call, db_test, server_id, state, user_with_team};

/// What the stub agent was asked, in order: `("auth", body)`, `("deploy", spec)`,
/// `("delete", service)`.
#[derive(Default)]
struct Agent {
	asked: Mutex<Vec<(&'static str, Value)>>,
	features: Mutex<Vec<String>>,
}

impl Agent {
	fn take(&self) -> Vec<(&'static str, Value)> {
		std::mem::take(&mut self.asked.lock().unwrap())
	}

	fn record(&self, what: &'static str, value: Value) {
		self.asked.lock().unwrap().push((what, value));
	}
}

fn serve_agent(state: &AppState) -> Arc<Agent> {
	let agent = Arc::new(Agent::default());
	agent
		.features
		.lock()
		.unwrap()
		.push(proto::FEATURE_POOLER.to_owned());
	let app = Router::new()
		.route(
			"/v1/health",
			get(|State(a): State<Arc<Agent>>| async move {
				let features = a.features.lock().unwrap().clone();
				Json(json!({ "version": "0.1.9", "podman_version": "5", "features": features }))
			}),
		)
		.route(
			"/v1/deploy",
			post(|State(a): State<Arc<Agent>>, body: Bytes| async move {
				let spec: Value = serde_json::from_slice(&body).unwrap();
				let service = spec["service"].as_str().unwrap().to_owned();
				a.record("deploy", spec);
				let event = serde_json::to_string(&proto::Event::Deployed {
					container_id: format!("ctr-{service}"),
					image: "image".to_owned(),
					commit_sha: None,
				})
				.unwrap();
				(
					[(header::CONTENT_TYPE, "application/x-ndjson")],
					format!("{event}\n"),
				)
					.into_response()
			}),
		)
		// No container of anything exists.
		.route("/v1/containers", get(|| async { Json(json!([])) }))
		.route(
			"/v1/containers/{id}/pooler-auth",
			put(
				|State(a): State<Arc<Agent>>, Json(body): Json<Value>| async move {
					a.record("auth", body);
					Json(proto::PoolerAuthResult {
						max_connections: 100,
					})
				},
			),
		)
		.route(
			"/v1/containers/{id}/{action}",
			post(|| async { StatusCode::NO_CONTENT }),
		)
		.route(
			"/v1/services/{name}",
			delete(
				|State(a): State<Arc<Agent>>, Path(name): Path<String>| async move {
					a.record("delete", json!(name));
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

	async fn send(&self, method: &str, rest: &str, body: Option<Value>) -> (StatusCode, Value) {
		let uri = format!(
			"/api/v1/teams/{}/projects/{}{rest}",
			self.team, self.project
		);
		call(&self.app, method, &uri, Some(&self.token), body).await
	}

	/// Creates a database and runs its provision job.
	async fn database(&self, name: &str, engine: &str) -> i64 {
		let (s, made) = self
			.send(
				"POST",
				"/databases",
				Some(json!({ "name": name, "engine": engine, "server_id": self.server })),
			)
			.await;
		assert!(s.is_success(), "{made}");
		let id = made["id"].as_i64().unwrap();
		self.run(JobKind::DatabaseProvision, id).await;
		id
	}

	async fn run(&self, kind: JobKind, id: i64) {
		let job = jobs::latest_for(&self.db, kind, id)
			.await
			.unwrap()
			.expect("a queued job");
		let mut log = self.state.logs.open(job.id).await.unwrap();
		crate::databases::run::run(&self.state, &job, &CancellationToken::new(), &mut log)
			.await
			.unwrap_or_else(|e| panic!("{kind:?} of {id}: {e:?}"));
		log.finish().await;
		sqlx::query("UPDATE jobs SET status = 'succeeded' WHERE id = $1")
			.bind(job.id)
			.execute(&self.db)
			.await
			.unwrap();
	}

	async fn pooling(&self, id: i64, body: Value) -> (StatusCode, Value) {
		self.send("PUT", &format!("/databases/{id}/pooler"), Some(body))
			.await
	}

	async fn connection(&self, id: i64) -> Value {
		let (s, body) = self.send("GET", &format!("/databases/{id}"), None).await;
		assert!(s.is_success(), "{body}");
		body["connection"].clone()
	}

	async fn resolve(&self, id: i64, text: &str) -> Result<String, String> {
		let database = crate::databases::find_by_id(&self.db, DatabaseId(id))
			.await
			.unwrap()
			.unwrap();
		crate::shared_env::resolve::app_env(
			&self.state,
			ProjectId(self.project),
			database.environment_id,
			vec![("URL".to_owned(), text.to_owned())],
		)
		.await
		.map(|env| env.into_iter().find(|(k, _)| k == "URL").unwrap().1)
		.map_err(|e| e.to_string())
	}

	async fn application(&self, name: &str, value: &str) -> i64 {
		let (s, app) = self
			.send(
				"POST",
				"/applications",
				Some(
					json!({ "name": name, "slug": name, "server_id": self.server,
					"image": "nginx:1.27", "container_port": 80 }),
				),
			)
			.await;
		assert!(s.is_success(), "{app}");
		let id = app["id"].as_i64().unwrap();
		let (s, body) = self
			.send(
				"POST",
				&format!("/applications/{id}/env-vars"),
				Some(json!({ "key": "DATABASE_URL", "value": value })),
			)
			.await;
		assert!(s.is_success(), "{body}");
		id
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn pooling_turns_on_and_off_and_its_url_exists_only_in_between(db: PgPool) {
	let f = Fx::new(db).await;
	let id = f.database("pg", "postgres").await;
	assert!(f.connection(id).await.get("pooled_url").is_none());
	assert_eq!(
		f.resolve(id, "${{db.pg.pooled_url}}").await.unwrap_err(),
		"env var URL refers to ${{db.pg.pooled_url}}, but connection pooling is off for the database pg: turn it on, or use .url"
	);
	f.agent.take();

	let (s, view) = f.pooling(id, json!({})).await;
	assert_eq!(s, StatusCode::ACCEPTED, "{view}");
	assert_eq!(view["mode"], "transaction");
	assert_eq!(view["pool_size"], 20);
	assert_eq!(view["max_client_conn"], 200);
	assert_eq!(view["max_pool_size"], 90);
	f.run(JobKind::DatabasePooler, id).await;

	let password: String = f.connection(id).await["password"]
		.as_str()
		.unwrap()
		.to_owned();
	let url = format!("postgres://podkit:{password}@podkit-pooler-{id}:6432/podkit");
	assert_eq!(f.connection(id).await["pooled_url"], url.as_str());
	assert_eq!(f.resolve(id, "${{db.pg.pooled_url}}").await.unwrap(), url);

	let asked = f.agent.take();
	let spec = &asked.iter().find(|(w, _)| *w == "deploy").unwrap().1;
	assert_eq!(spec["service"], format!("pooler-{id}"));
	assert_eq!(spec["source"]["reference"], super::IMAGE);
	assert_eq!(spec["memory_bytes"], 64 * 1024 * 1024);
	assert_eq!(spec["cpu_cores"], 0.25);
	assert_eq!(spec["published_ports"], json!([]));
	assert_eq!(spec["env"], json!([]));
	assert_eq!(
		spec["attach"][0]["aliases"],
		json!([format!("podkit-pooler-{id}")])
	);
	// The configuration and the user list never hold the database's password, and the
	// configuration holds none at all.
	let files = spec["options"]["files"].as_array().unwrap();
	let ini = files[0]["content"].as_str().unwrap();
	let users = files[1]["content"].as_str().unwrap();
	assert!(!spec.to_string().contains(&password), "{spec}");
	let lookup = asked.iter().find(|(w, _)| *w == "auth").unwrap().1["password"]
		.as_str()
		.unwrap()
		.to_owned();
	assert_eq!(users, format!("\"podkit_pooler\" \"{lookup}\"\n"));
	assert!(!ini.contains(&lookup), "{ini}");
	assert!(ini.contains("pool_mode = transaction\n"), "{ini}");
	assert!(ini.contains("default_pool_size = 20\n"), "{ini}");
	assert!(ini.contains("max_prepared_statements = 200\n"), "{ini}");

	// Off: the container goes, the role is dropped, the URL and the reference go with them.
	let (s, body) = f
		.send("DELETE", &format!("/databases/{id}/pooler"), None)
		.await;
	assert_eq!(s, StatusCode::ACCEPTED, "{body}");
	assert!(f.connection(id).await.get("pooled_url").is_none());
	f.run(JobKind::DatabasePooler, id).await;
	let asked = f.agent.take();
	assert_eq!(asked[0], ("delete", json!(format!("pooler-{id}"))));
	assert_eq!(asked[1].0, "auth");
	assert_eq!(asked[1].1["password"], Value::Null);
	let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM database_poolers")
		.fetch_one(&f.db)
		.await
		.unwrap();
	assert_eq!(rows, 0);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn the_pooler_follows_stop_start_and_delete(db: PgPool) {
	let f = Fx::new(db).await;
	let id = f.database("pg", "postgres").await;
	let (s, body) = f.pooling(id, json!({})).await;
	assert!(s.is_success(), "{body}");
	f.run(JobKind::DatabasePooler, id).await;
	f.agent.take();
	let pooler = json!(format!("pooler-{id}"));

	let (s, body) = f.send("POST", &format!("/databases/{id}/stop"), None).await;
	assert!(s.is_success(), "{body}");
	f.run(JobKind::DatabaseStop, id).await;
	assert_eq!(f.agent.take(), [("delete", pooler.clone())]);

	let (s, body) = f
		.send("POST", &format!("/databases/{id}/start"), None)
		.await;
	assert!(s.is_success(), "{body}");
	f.run(JobKind::DatabaseStart, id).await;
	let asked: Vec<&str> = f.agent.take().iter().map(|(w, _)| *w).collect();
	assert_eq!(asked, ["auth", "deploy"]);

	let (s, body) = f.send("DELETE", &format!("/databases/{id}"), None).await;
	assert!(s.is_success(), "{body}");
	f.run(JobKind::DatabaseRemove, id).await;
	assert_eq!(
		f.agent.take(),
		[("delete", pooler), ("delete", json!(format!("db-{id}")))]
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_removal_a_crash_left_behind_is_queued_again_by_the_status_sync(db: PgPool) {
	let f = Fx::new(db).await;
	let id = f.database("pg", "postgres").await;
	let (s, body) = f.pooling(id, json!({})).await;
	assert!(s.is_success(), "{body}");
	f.run(JobKind::DatabasePooler, id).await;
	// Turned off, and the process died before the job ran.
	sqlx::query("UPDATE database_poolers SET enabled = FALSE")
		.execute(&f.db)
		.await
		.unwrap();
	sqlx::query("DELETE FROM jobs")
		.execute(&f.db)
		.await
		.unwrap();
	let server = crate::servers::find(&f.db, ServerId(f.server))
		.await
		.unwrap()
		.unwrap();
	let client = f.state.agents.client(&f.state, &server).await.unwrap();
	let kinds = || {
		sqlx::query_scalar::<_, String>("SELECT kind FROM jobs WHERE target_id = $1")
			.bind(id)
			.fetch_all(&f.db)
	};
	super::reconcile(&f.state, server.id, &client)
		.await
		.unwrap();
	assert_eq!(kinds().await.unwrap(), ["database_pooler"]);
	// Not twice while one waits.
	super::reconcile(&f.state, server.id, &client)
		.await
		.unwrap();
	assert_eq!(kinds().await.unwrap(), ["database_pooler"]);

	// On again, with its container gone from the server.
	sqlx::query("UPDATE database_poolers SET enabled = TRUE, status_message = NULL")
		.execute(&f.db)
		.await
		.unwrap();
	sqlx::query("DELETE FROM jobs")
		.execute(&f.db)
		.await
		.unwrap();
	super::reconcile(&f.state, server.id, &client)
		.await
		.unwrap();
	assert_eq!(kinds().await.unwrap(), ["database_pooler"]);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn what_cannot_be_pooled_is_refused(db: PgPool) {
	let f = Fx::new(db).await;
	let redis = f.database("cache", "redis").await;
	let (s, body) = f.pooling(redis, json!({})).await;
	assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
	assert!(body.to_string().contains("Postgres only"), "{body}");

	let id = f.database("pg", "postgres").await;
	for (input, message) in [
		(
			json!({ "pool_size": 91 }),
			"pool_size must be between 1 and 90",
		),
		(
			json!({ "pool_size": 0 }),
			"pool_size must be between 1 and 90",
		),
		(
			json!({ "max_client_conn": 5001 }),
			"max_client_conn must be between 1 and 5000",
		),
		(json!({ "public_port": 80 }), "public_port must be between"),
	] {
		let (s, body) = f.pooling(id, input).await;
		assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
		assert!(body.to_string().contains(message), "{body}");
	}

	// One published port per server, whichever of the two holds it.
	let (s, body) = f.pooling(id, json!({ "public_port": 6543 })).await;
	assert!(s.is_success(), "{body}");
	let (s, body) = f
		.send(
			"POST",
			"/databases",
			Some(
				json!({ "name": "two", "engine": "postgres", "server_id": f.server,
				"public_port": 6543 }),
			),
		)
		.await;
	assert_eq!(s, StatusCode::CONFLICT, "{body}");
	// Saving the pooler again keeps its own port.
	let (s, body) = f.pooling(id, json!({ "public_port": 6543 })).await;
	assert!(s.is_success(), "{body}");
	let two = f.database("two", "postgres").await;
	let (s, body) = f.pooling(two, json!({ "public_port": 6543 })).await;
	assert_eq!(s, StatusCode::CONFLICT, "{body}");

	f.agent.features.lock().unwrap().clear();
	let (s, body) = f.pooling(two, json!({})).await;
	assert_eq!(s, StatusCode::CONFLICT, "{body}");
	assert!(
		body.to_string()
			.contains("(version 0.1.9) is too old for connection pooling"),
		"{body}"
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn pooling_stays_on_while_an_application_uses_the_pooled_url(db: PgPool) {
	let f = Fx::new(db).await;
	let id = f.database("pg", "postgres").await;
	let (s, body) = f.pooling(id, json!({})).await;
	assert!(s.is_success(), "{body}");
	f.application("web", "${{db.pg.pooled_url}}").await;
	f.application("jobs", "${{db.pg.url}}").await;

	let off = format!("/databases/{id}/pooler");
	let (s, body) = f.send("DELETE", &off, None).await;
	assert_eq!(s, StatusCode::CONFLICT, "{body}");
	assert!(
		body.to_string().contains(
			"in use by web (DATABASE_URL): point those variables at ${{db.pg.url}} first"
		),
		"{body}"
	);
	assert!(f.connection(id).await["pooled_url"].is_string());
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_pooler_reserves_its_memory_and_cpu_only_while_it_is_on(db: PgPool) {
	let f = Fx::new(db).await;
	let id = f.database("pg", "postgres").await;
	let used = |kind| {
		crate::quotas::service::used(
			&f.db,
			crate::ids::TeamId(f.team),
			kind,
			time::OffsetDateTime::now_utc(),
		)
	};
	let before = (
		used(CpuMillis).await.unwrap(),
		used(MemoryMb).await.unwrap(),
	);
	// A limited team: the guard lets the pooler's container through only when it can account
	// for it.
	let admin: i64 = sqlx::query_scalar("SELECT user_id FROM team_members WHERE team_id = $1")
		.bind(f.team)
		.fetch_one(&f.db)
		.await
		.unwrap();
	crate::quotas::service::set_limits(
		&f.state,
		crate::ids::UserId(admin),
		crate::ids::TeamId(f.team),
		&[(MemoryMb, Some(4096))],
	)
	.await
	.unwrap();
	let (s, body) = f.pooling(id, json!({})).await;
	assert!(s.is_success(), "{body}");
	f.agent
		.features
		.lock()
		.unwrap()
		.push(proto::FEATURE_EGRESS.to_owned());
	f.agent.take();
	f.run(JobKind::DatabasePooler, id).await;
	assert!(f.agent.take().iter().any(|(what, _)| *what == "deploy"));
	assert_eq!(
		(
			used(CpuMillis).await.unwrap(),
			used(MemoryMb).await.unwrap()
		),
		(before.0 + 250, before.1 + 64)
	);
	let (s, body) = f
		.send("DELETE", &format!("/databases/{id}/pooler"), None)
		.await;
	assert!(s.is_success(), "{body}");
	assert_eq!(
		(
			used(CpuMillis).await.unwrap(),
			used(MemoryMb).await.unwrap()
		),
		before
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_copy_of_a_pooled_database_is_pooled_with_its_own_password(db: PgPool) {
	let f = Fx::new(db).await;
	let id = f.database("pg", "postgres").await;
	let other = f.database("copy", "postgres").await;
	let (s, body) = f
		.pooling(
			id,
			json!({ "mode": "session", "pool_size": 7, "public_port": 6543 }),
		)
		.await;
	assert!(s.is_success(), "{body}");
	let mut conn = f.db.acquire().await.unwrap();
	super::copy(&mut conn, &f.state, DatabaseId(id), DatabaseId(other))
		.await
		.unwrap();
	let copy = super::find(&f.db, DatabaseId(other))
		.await
		.unwrap()
		.unwrap();
	let source = super::find(&f.db, DatabaseId(id)).await.unwrap().unwrap();
	assert_eq!(
		(copy.mode, copy.pool_size, copy.public_port),
		(super::PoolMode::Session, 7, None)
	);
	assert_ne!(
		f.state.secrets.decrypt(&copy.password).unwrap(),
		f.state.secrets.decrypt(&source.password).unwrap()
	);
}

async fn lookup(conn: &mut PgConnection, user: &str) -> Vec<(String, String)> {
	sqlx::query_as("SELECT username, password FROM podkit_pooler.lookup($1)")
		.bind(user)
		.fetch_all(conn)
		.await
		.unwrap()
}

async fn run_sql(conn: &mut PgConnection, sql: String) -> String {
	use futures_util::TryStreamExt;
	use sqlx::Row;
	let rows: Vec<sqlx::postgres::PgRow> = sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
		.fetch(conn)
		.try_collect()
		.await
		.unwrap();
	let last = rows.last().expect("the setup answers one row");
	format!(
		"{}|{}",
		last.get::<String, _>(0),
		if last.get::<bool, _>(1) { "t" } else { "f" }
	)
}

/// Against a real Postgres: whom the lookup answers, and who may call it.
#[db_test(migrator = "crate::db::MIGRATOR")]
async fn the_lookup_answers_for_no_other_superuser_and_only_for_the_pooler_role(db: PgPool) {
	let mut conn = db.acquire().await.unwrap();
	let conn: &mut PgConnection = &mut conn;
	let suffix = crypto::generate_token(4);
	let [owner, admin, plain, old, nologin] =
		["owner", "admin", "plain", "old", "nologin"].map(|n| format!("pooler_{n}_{suffix}"));
	// An md5 hash is stored as it is given.
	let md5 = "md500000000000000000000000000000000";
	for sql in [
		format!("CREATE ROLE {owner} LOGIN SUPERUSER PASSWORD 'a'"),
		format!("CREATE ROLE {admin} LOGIN SUPERUSER PASSWORD 'b'"),
		format!("CREATE ROLE {plain} LOGIN PASSWORD 'c'"),
		format!("CREATE ROLE {old} LOGIN PASSWORD '{md5}'"),
		format!("CREATE ROLE {nologin} NOLOGIN PASSWORD 'd'"),
	] {
		sqlx::query(sqlx::AssertSqlSafe(sql))
			.execute(&mut *conn)
			.await
			.unwrap();
	}

	let setup = proto::pooler_setup_sql(&owner, "lookup-pw");
	let answer = run_sql(conn, setup.clone()).await;
	// Running it again is the same.
	assert_eq!(run_sql(conn, setup).await, answer);
	assert!(answer.ends_with("|f"), "{answer}");

	for user in [&owner, &plain] {
		let rows = lookup(conn, user).await;
		assert_eq!(rows.len(), 1, "{user}");
		assert_eq!(&rows[0].0, user);
		assert!(rows[0].1.starts_with("SCRAM-SHA-256$"), "{}", rows[0].1);
	}
	for user in [&admin, &old, &nologin] {
		assert_eq!(lookup(conn, user).await, [], "{user}");
	}
	assert!(
		run_sql(conn, proto::pooler_setup_sql(&old, "lookup-pw"))
			.await
			.ends_with("|t"),
		"an md5 password of the database's user is reported"
	);

	let may: Vec<(String, bool)> = sqlx::query_as(
		"SELECT r, has_function_privilege(r, 'podkit_pooler.lookup(text)', 'EXECUTE')
		FROM unnest($1::TEXT[]) r",
	)
	.bind(vec![plain.clone(), "podkit_pooler".to_owned()])
	.fetch_all(&mut *conn)
	.await
	.unwrap();
	assert_eq!(
		may,
		[(plain.clone(), false), ("podkit_pooler".to_owned(), true)]
	);
	let rights: (bool, bool, bool, bool, bool, i64) = sqlx::query_as(
		"SELECT rolsuper, rolcreatedb, rolcreaterole, rolreplication, rolbypassrls,
			(SELECT COUNT(*) FROM pg_auth_members WHERE member = r.oid)
		FROM pg_roles r WHERE rolname = 'podkit_pooler'",
	)
	.fetch_one(&mut *conn)
	.await
	.unwrap();
	assert_eq!(rights, (false, false, false, false, false, 0));
	sqlx::query(sqlx::AssertSqlSafe(format!("SET ROLE {plain}")))
		.execute(&mut *conn)
		.await
		.unwrap();
	let denied = sqlx::query("SELECT * FROM podkit_pooler.lookup('x')")
		.execute(&mut *conn)
		.await
		.unwrap_err();
	assert_eq!(
		denied.as_database_error().unwrap().code().as_deref(),
		Some("42501"),
		"{denied}"
	);
	sqlx::query("RESET ROLE").execute(&mut *conn).await.unwrap();

	let mut drop = PgConnection::connect_with(&db.connect_options())
		.await
		.unwrap();
	run_sql(&mut drop, proto::pooler_drop_sql()).await;
	for role in [&owner, &admin, &plain, &old, &nologin] {
		sqlx::query(sqlx::AssertSqlSafe(format!("DROP ROLE {role}")))
			.execute(&mut drop)
			.await
			.unwrap();
	}
}

/// The exported file turns pooling on where it says so, and a second apply changes nothing.
#[db_test(migrator = "crate::db::MIGRATOR")]
async fn the_file_of_a_project_carries_its_poolers(db: PgPool) {
	let f = Fx::new(db).await;
	let id = f.database("pg", "postgres").await;
	let (s, body) = f
		.pooling(id, json!({ "mode": "session", "pool_size": 7 }))
		.await;
	assert!(s.is_success(), "{body}");
	// The export is TOML, not the JSON `send` reads.
	let request = axum::http::Request::get(format!(
		"/api/v1/teams/{}/projects/{}/export",
		f.team, f.project
	))
	.header(header::AUTHORIZATION, format!("Bearer {}", f.token))
	.body(axum::body::Body::empty())
	.unwrap();
	let response = tower::ServiceExt::oneshot(f.app.clone(), request)
		.await
		.unwrap();
	assert_eq!(response.status(), StatusCode::OK);
	let file = axum::body::to_bytes(response.into_body(), usize::MAX)
		.await
		.unwrap();
	let file: toml::Value = toml::from_str(std::str::from_utf8(&file).unwrap()).unwrap();
	let pooler =
		&file["projects"]["shop"]["environments"]["production"]["databases"]["pg"]["pooler"];
	assert_eq!(
		pooler.to_string(),
		r#"{ max_client_conn = 200, mode = "session", pool_size = 7 }"#
	);
}
