//! The request log through the API, against a stub agent that keeps lines in the agent's real
//! store. `cargo test -p podkit-core --lib -- request_log`

use std::sync::{Arc, Mutex};

use agent::logstore::LogStore;
use agent::requestlog::RequestStore;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use proto::requests::{ClientIpMode, RequestLogConfig};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

use crate::applications::Application;
use crate::ids::{ApplicationId, ServerId, TeamId};
use crate::jobs::{self, JobKind};
use crate::quotas::QuotaKind;
use crate::state::AppState;
use crate::tests::{call, db_test, join_by_invite, server_id, signup, state, user_with_team};

struct Agent {
	store: Arc<RequestStore>,
	logs: Arc<LogStore>,
	configs: Mutex<Vec<RequestLogConfig>>,
	deployed: Mutex<Vec<Value>>,
	features: Mutex<Vec<String>>,
}

impl Agent {
	/// What Traefik would write for one request to the router of `app`.
	fn serve(&self, app: i64, path: &str, status: u16, client: &str) {
		let now = time::OffsetDateTime::now_utc()
			.format(&time::format_description::well_known::Rfc3339)
			.unwrap();
		let line = json!({
			"StartUTC": now, "RouterName": format!("app-{app}@docker"), "RequestMethod": "GET",
			"RequestHost": "shop.test", "RequestPath": path, "DownstreamStatus": status,
			"Duration": 5_000_000, "DownstreamContentSize": 2, "ClientHost": client,
		});
		self.store.ingest(&line.to_string(), &self.logs);
	}

	fn last_config(&self) -> RequestLogConfig {
		self.configs.lock().unwrap().last().cloned().unwrap()
	}
}

fn serve_agent(state: &AppState) -> Arc<Agent> {
	let dir = tempfile::tempdir().unwrap().keep();
	let agent = Arc::new(Agent {
		store: Arc::new(RequestStore::open(&dir.join("requests"))),
		logs: Arc::new(LogStore::open(&dir.join("logs"))),
		configs: Mutex::default(),
		deployed: Mutex::default(),
		features: Mutex::new(vec![proto::FEATURE_REQUEST_LOG.to_owned()]),
	});
	let app = Router::new()
		.route(
			"/v1/health",
			get(|State(a): State<Arc<Agent>>| async move {
				let features = a.features.lock().unwrap().clone();
				Json(json!({ "version": "0.2.0", "podman_version": "5", "features": features }))
			}),
		)
		.route(
			"/v1/requests/config",
			put(
				|State(a): State<Arc<Agent>>, Json(config): Json<RequestLogConfig>| async move {
					a.configs.lock().unwrap().push(config.clone());
					Json(a.store.set_config(config).unwrap())
				},
			),
		)
		.route(
			"/v1/requests/search",
			post(
				|State(a): State<Arc<Agent>>, Json(req)| async move { Json(a.store.search(&req)) },
			),
		)
		.route(
			"/v1/deploy",
			post(|State(a): State<Arc<Agent>>, body: Bytes| async move {
				a.deployed
					.lock()
					.unwrap()
					.push(serde_json::from_slice(&body).unwrap());
				let event = serde_json::to_string(&proto::Event::Deployed {
					container_id: "ctr".to_owned(),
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
		.route("/v1/containers", get(|| async { Json(json!([])) }))
		.route(
			"/v1/services/{name}",
			axum::routing::delete(|| async { StatusCode::NO_CONTENT }),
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
		Self::with(db.clone(), state(db)).await
	}

	async fn with(db: PgPool, state: AppState) -> Self {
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

	async fn send(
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

	async fn application(&self, slug: &str) -> i64 {
		let (s, made) = self
			.send(
				&self.token,
				"POST",
				"/applications",
				Some(json!({ "name": slug, "slug": slug, "image": "nginx:1",
					"container_port": 80, "server_id": self.server })),
			)
			.await;
		assert!(s.is_success(), "{made}");
		made["id"].as_i64().unwrap()
	}

	async fn set(&self, app: i64, body: Value) -> (StatusCode, Value) {
		let rest = format!("/applications/{app}/requests/settings");
		self.send(&self.token, "PUT", &rest, Some(body)).await
	}

	async fn search(&self, token: &str, app: i64, query: &str) -> (StatusCode, Value) {
		let rest = format!("/applications/{app}/requests{query}");
		self.send(token, "GET", &rest, None).await
	}

	async fn paths(&self, app: i64, query: &str) -> Vec<String> {
		let (s, body) = self.search(&self.token, app, query).await;
		assert!(s.is_success(), "{body}");
		body["requests"]
			.as_array()
			.unwrap()
			.iter()
			.map(|r| r["path"].as_str().unwrap().to_owned())
			.collect()
	}

	async fn tick(&self) {
		let server = crate::servers::find(&self.db, ServerId(self.server))
			.await
			.unwrap()
			.unwrap();
		let client = self
			.state
			.agents
			.client(&self.state, &server)
			.await
			.unwrap();
		super::sync::tick(&self.state, &server, &client).await;
	}

	/// Queues a deploy of `app` and runs its job, as the worker does.
	async fn deploy(&self, app: i64) {
		let stored: Application = crate::applications::find_by_id(&self.db, ApplicationId(app))
			.await
			.unwrap()
			.unwrap();
		let queued = crate::deployments::queue(&self.state, &stored, None, None)
			.await
			.unwrap();
		let job = jobs::latest_for(&self.db, JobKind::Deploy, queued.id.0)
			.await
			.unwrap()
			.unwrap();
		let mut log = self.state.logs.open(job.id).await.unwrap();
		crate::deployments::run::run(&self.state, &job, &CancellationToken::new(), &mut log)
			.await
			.unwrap_or_else(|e| panic!("deploy: {e:?}"));
		log.finish().await;
		sqlx::query("UPDATE jobs SET status = 'succeeded' WHERE id = $1")
			.bind(job.id)
			.execute(&self.db)
			.await
			.unwrap();
	}

	async fn token_with(&self, scopes: &[&str]) -> String {
		let (s, body) = call(
			&self.app,
			"POST",
			&format!("/api/v1/teams/{}/api-tokens", self.team),
			Some(&self.token),
			Some(json!({ "name": scopes.join("-").replace(':', "-"), "scopes": scopes })),
		)
		.await;
		assert!(s.is_success(), "{body}");
		body["secret"].as_str().unwrap().to_owned()
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn request_log_is_off_until_switched_on_and_the_settings_round_trip(db: PgPool) {
	let f = Fx::new(db).await;
	let app = f.application("web").await;
	let settings = format!("/applications/{app}/requests/settings");
	let (_, off) = f.send(&f.token, "GET", &settings, None).await;
	assert_eq!(
		off,
		json!({ "enabled": false, "retention_hours": 24, "keep_query": false,
			"client_ip": "masked", "awaiting_deploy": false, "unavailable": null })
	);

	for bad in [
		json!({ "enabled": true, "retention_hours": 169 }),
		json!({ "enabled": true, "retention_hours": 0 }),
		json!({ "enabled": true, "client_ip": "all" }),
	] {
		let (s, body) = f.set(app, bad).await;
		assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
	}
	let (s, on) = f
		.set(
			app,
			json!({ "enabled": true, "retention_hours": 168, "keep_query": true, "client_ip": "none" }),
		)
		.await;
	assert_eq!(s, StatusCode::OK, "{on}");
	let (_, read) = f.send(&f.token, "GET", &settings, None).await;
	assert_eq!(
		read,
		json!({ "enabled": true, "retention_hours": 168, "keep_query": true,
			"client_ip": "none", "awaiting_deploy": true, "unavailable": null })
	);
	// The agent was told at once.
	let config = f.agent.last_config();
	assert_eq!(config.max_bytes, 256 << 20);
	assert_eq!(config.apps.len(), 1);
	assert_eq!(config.apps[0].retention_hours, 168);
	assert_eq!(config.apps[0].client_ip, ClientIpMode::None);
	assert!(config.apps[0].enabled && config.apps[0].keep_query && config.apps[0].forward);

	let audited: i64 = sqlx::query_scalar(
		"SELECT COUNT(*) FROM audit_events WHERE action = 'application.request_log'",
	)
	.fetch_one(&f.db)
	.await
	.unwrap();
	assert_eq!(audited, 1);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn request_log_keeps_queries_only_when_asked_and_masks_as_configured(db: PgPool) {
	let f = Fx::new(db).await;
	let app = f.application("web").await;
	let line = async |body: Value, path: &str| {
		assert_eq!(f.set(app, body).await.0, StatusCode::OK);
		f.agent.serve(app, path, 200, "203.0.113.77");
		let (_, found) = f.search(&f.token, app, "").await;
		let last = found["requests"]
			.as_array()
			.unwrap()
			.last()
			.unwrap()
			.clone();
		(
			last["path"].as_str().unwrap().to_owned(),
			last["client"].as_str().unwrap_or_default().to_owned(),
		)
	};
	assert_eq!(
		line(json!({ "enabled": true }), "/a?token=s3cret").await,
		("/a".to_owned(), "203.0.113.0".to_owned())
	);
	assert_eq!(
		line(
			json!({ "enabled": true, "keep_query": true, "client_ip": "full" }),
			"/b?page=2"
		)
		.await,
		("/b?page=2".to_owned(), "203.0.113.77".to_owned())
	);
	assert_eq!(
		line(json!({ "enabled": true, "client_ip": "none" }), "/c").await,
		("/c".to_owned(), String::new())
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn request_log_searches_one_application_and_hides_queries_from_a_token_without_read_sensitive(
	db: PgPool,
) {
	let f = Fx::new(db).await;
	let (web, api) = (f.application("web").await, f.application("api").await);
	for app in [web, api] {
		assert_eq!(
			f.set(app, json!({ "enabled": true, "keep_query": true }))
				.await
				.0,
			StatusCode::OK
		);
	}
	f.agent
		.serve(web, "/reset?code=hunter2", 200, "203.0.113.7");
	f.agent.serve(web, "/pay", 502, "203.0.113.7");
	f.agent.serve(api, "/other-app", 502, "203.0.113.7");

	assert_eq!(f.paths(web, "").await, ["/reset?code=hunter2", "/pay"]);
	assert_eq!(f.paths(web, "?status=5xx").await, ["/pay"]);
	assert_eq!(f.paths(web, "?q=hunter2").await, ["/reset?code=hunter2"]);
	let (_, found) = f.search(&f.token, web, "?status=5xx").await;
	assert_eq!(found["summary"]["matched"], 1);
	assert_eq!(found["summary"]["errors_5xx"], 1);
	assert_eq!(
		f.search(&f.token, web, "?status=9xx").await.0,
		StatusCode::BAD_REQUEST
	);

	let plain = f.token_with(&["read"]).await;
	let (s, seen) = f.search(&plain, web, "").await;
	assert_eq!(s, StatusCode::OK, "{seen}");
	assert!(!seen.to_string().contains("hunter2"), "{seen}");
	assert_eq!(seen["requests"][0]["path"], "/reset");
	// Nor can it be found out by asking for it.
	for query in ["?q=hunter2", "?path=/reset%3Fcode=h"] {
		let (_, probed) = f.search(&plain, web, query).await;
		assert_eq!(probed["requests"], json!([]), "{query}");
	}
	let sensitive = f.token_with(&["read", "read:sensitive"]).await;
	let (_, all) = f.search(&sensitive, web, "").await;
	assert_eq!(all["requests"][0]["path"], "/reset?code=hunter2");
	// A token that only reads cannot switch it.
	let rest = format!("/applications/{web}/requests/settings");
	let (s, _) = f
		.send(&plain, "PUT", &rest, Some(json!({ "enabled": false })))
		.await;
	assert_eq!(s, StatusCode::FORBIDDEN);

	// The same search, as an MCP resource of the same token.
	let uri = format!("podkit://projects/{}/application/{web}/requests", f.project);
	let (s, read) = call(
		&f.app,
		"POST",
		"/mcp",
		Some(&plain),
		Some(
			json!({ "jsonrpc": "2.0", "id": 1, "method": "resources/read", "params": { "uri": uri } }),
		),
	)
	.await;
	assert_eq!(s, StatusCode::OK, "{read}");
	let text = read["result"]["contents"][0]["text"].as_str().unwrap();
	assert!(text.contains("/pay") && !text.contains("hunter2"), "{text}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn request_log_answers_404_to_another_team_and_403_to_someone_without_update(db: PgPool) {
	let f = Fx::new(db).await;
	let app = f.application("web").await;
	assert_eq!(
		f.set(app, json!({ "enabled": true })).await.0,
		StatusCode::OK
	);
	f.agent.serve(app, "/private", 200, "203.0.113.7");

	let (bob, bobs) = user_with_team(&f.app, "bob").await;
	for (team, method, rest) in [
		(f.team, "GET", ""),
		(f.team, "GET", "/settings"),
		(f.team, "PUT", "/settings"),
		(bobs, "GET", ""),
		(bobs, "GET", "/settings"),
	] {
		let uri = format!(
			"/api/v1/teams/{team}/projects/{}/applications/{app}/requests{rest}",
			f.project
		);
		let body = (method == "PUT").then(|| json!({ "enabled": false }));
		let (s, answer) = call(&f.app, method, &uri, Some(&bob), body).await;
		assert_eq!(s, StatusCode::NOT_FOUND, "{method} {uri}: {answer}");
	}

	let viewer = signup(&f.app, "vic").await;
	let role: i64 = sqlx::query_scalar("SELECT id FROM roles WHERE name = 'Viewer' LIMIT 1")
		.fetch_one(&f.db)
		.await
		.unwrap();
	join_by_invite(&f.app, &f.token, f.team, &viewer, "vic@example.com", role).await;
	assert_eq!(f.search(&viewer, app, "").await.0, StatusCode::OK);
	let rest = format!("/applications/{app}/requests/settings");
	let (s, body) = f
		.send(&viewer, "PUT", &rest, Some(json!({ "enabled": false })))
		.await;
	assert_eq!(s, StatusCode::FORBIDDEN, "{body}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn request_log_is_refused_where_it_would_record_nothing(db: PgPool) {
	let f = Fx::new(db).await;
	let app = f.application("web").await;
	f.agent.features.lock().unwrap().clear();
	let (s, body) = f.set(app, json!({ "enabled": true })).await;
	assert_eq!(s, StatusCode::CONFLICT, "{body}");
	assert_eq!(
		body["error"],
		"the agent on server local (version 0.2.0) is too old for the request log: update podkit-agent"
	);
	f.agent
		.features
		.lock()
		.unwrap()
		.push(proto::FEATURE_REQUEST_LOG.to_owned());

	sqlx::query("UPDATE servers SET ingress_proxy = 'podgate' WHERE id = $1")
		.bind(f.server)
		.execute(&f.db)
		.await
		.unwrap();
	let (s, body) = f.set(app, json!({ "enabled": true })).await;
	assert_eq!(s, StatusCode::CONFLICT, "{body}");
	assert_eq!(
		body["error"],
		"server local runs podgate, which cannot record only the applications that ask for it: \
		 the request log needs Traefik"
	);
	// Switching off stays possible.
	assert_eq!(
		f.set(app, json!({ "enabled": false })).await.0,
		StatusCode::OK
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn request_log_reaches_the_proxy_with_the_next_deploy_and_leaves_with_the_application(
	db: PgPool,
) {
	let f = Fx::new(db).await;
	let (web, api) = (f.application("web").await, f.application("api").await);
	f.deploy(web).await;
	assert_eq!(
		f.set(web, json!({ "enabled": true })).await.0,
		StatusCode::OK
	);
	f.deploy(web).await;
	f.deploy(api).await;
	let asked: Vec<Value> = f
		.agent
		.deployed
		.lock()
		.unwrap()
		.iter()
		.map(|spec| spec["routing"]["request_log"].clone())
		.collect();
	assert_eq!(asked, [Value::Null, json!(true), Value::Null]);
	let (_, settings) = f
		.send(
			&f.token,
			"GET",
			&format!("/applications/{web}/requests/settings"),
			None,
		)
		.await;
	assert_eq!(settings["awaiting_deploy"], false);

	f.agent.serve(web, "/x", 200, "203.0.113.7");
	f.tick().await;
	let team = TeamId(f.team);
	let disk = crate::quotas::service::used(
		&f.db,
		team,
		QuotaKind::DiskMb,
		time::OffsetDateTime::now_utc(),
	)
	.await
	.unwrap();
	assert_eq!(
		disk, 1,
		"a few hundred bytes of requests count as disk, in whole MB"
	);

	let (s, body) = f
		.send(&f.token, "DELETE", &format!("/applications/{web}"), None)
		.await;
	assert!(s.is_success(), "{body}");
	f.tick().await;
	assert!(f.agent.last_config().apps.is_empty());
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn request_log_of_another_teams_application_is_not_forwarded_to_the_servers_team(db: PgPool) {
	let f = Fx::new(db).await;
	let app = f.application("web").await;
	assert_eq!(
		f.set(app, json!({ "enabled": true })).await.0,
		StatusCode::OK
	);
	// The server belongs to another team and is lent to this one.
	let (_, bobs) = user_with_team(&f.app, "bob").await;
	sqlx::query("UPDATE servers SET team_id = $2 WHERE id = $1")
		.bind(f.server)
		.bind(bobs)
		.execute(&f.db)
		.await
		.unwrap();
	sqlx::query(
		"INSERT INTO log_settings (team_id, retention_days, max_mb, request_max_mb)
		VALUES ($1, 7, 1024, 32)",
	)
	.bind(bobs)
	.execute(&f.db)
	.await
	.unwrap();
	f.tick().await;
	let config = f.agent.last_config();
	assert_eq!(config.max_bytes, 32 << 20);
	assert!(!config.apps[0].forward);
}
