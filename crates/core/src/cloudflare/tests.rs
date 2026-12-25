//! Cloudflare Tunnel against a stand-in Cloudflare API and a stand-in agent: accounts and their
//! sealed token, turning a tunnel on and off, and the domains served through it.
//!
//! `cargo test -p podkit-core -- cloudflare::tests`

use std::sync::{Arc, Mutex};

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::routing::{get, put};
use proto::Health;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::ids::{ApplicationId, ServerId, TeamId};
use crate::state::AppState;
use crate::tests::{call, server_id, state, user_with_team};

/// An account-owned token: it verifies at the account's endpoint only.
const API_TOKEN: &str = "cf-api-token-1234";
/// A user-owned token: it verifies at `/user/tokens/verify` only.
const USER_TOKEN: &str = "cf-user-token-5678";
/// A token the account endpoint knows and reports as expired.
const EXPIRED_TOKEN: &str = "cf-expired-token-9012";
const ACCOUNT: &str = "0123456789abcdef0123456789abcdef";
const RUN_TOKEN: &str = "eyJhIjoicnVuLXRva2VuIn0=";

/// One call the stand-in Cloudflare saw.
#[derive(Clone, Debug)]
struct Seen {
	method: String,
	path: String,
	body: Value,
	bearer: String,
}

#[derive(Default)]
struct Cloudflare {
	calls: Mutex<Vec<Seen>>,
	/// Zone name to zone id.
	zones: Mutex<Vec<(String, String)>>,
	/// `(zone id, record id, name, content)`.
	records: Mutex<Vec<(String, String, String, String)>>,
	/// The message the next configuration `PUT` fails with.
	fail_configure: Mutex<Option<String>>,
	/// The tunnels that exist.
	tunnels: Mutex<Vec<String>>,
}

impl Cloudflare {
	fn seen(&self) -> Vec<Seen> {
		self.calls.lock().unwrap().clone()
	}

	fn bodies(&self, method: &str, suffix: &str) -> Vec<Value> {
		self.seen()
			.into_iter()
			.filter(|c| c.method == method && c.path.ends_with(suffix))
			.map(|c| c.body)
			.collect()
	}
}

#[allow(
	clippy::needless_pass_by_value,
	reason = "callers build the value inline"
)]
fn answer(result: Value) -> (StatusCode, Json<Value>) {
	(
		StatusCode::OK,
		Json(json!({ "success": true, "errors": [], "result": result })),
	)
}

fn refuse(status: StatusCode, message: &str) -> (StatusCode, Json<Value>) {
	(
		status,
		Json(
			json!({ "success": false, "errors": [{ "code": 1000, "message": message }], "result": null }),
		),
	)
}

#[allow(clippy::too_many_lines, reason = "one arm per Cloudflare endpoint")]
async fn handle(
	State(cf): State<Arc<Cloudflare>>,
	method: Method,
	uri: Uri,
	headers: HeaderMap,
	RawQuery(query): RawQuery,
	body: Bytes,
) -> (StatusCode, Json<Value>) {
	let bearer = headers
		.get("authorization")
		.and_then(|v| v.to_str().ok())
		.unwrap_or_default()
		.trim_start_matches("Bearer ")
		.to_owned();
	let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
	let query = query.unwrap_or_default();
	cf.calls.lock().unwrap().push(Seen {
		method: method.to_string(),
		path: uri.path().to_owned(),
		body: body.clone(),
		bearer: bearer.clone(),
	});
	let parts: Vec<&str> = uri.path().trim_matches('/').split('/').collect();
	match (method.as_str(), parts.as_slice()) {
		("GET", ["accounts", account, "tokens", "verify"]) => {
			return match bearer.as_str() {
				_ if *account != ACCOUNT => refuse(StatusCode::FORBIDDEN, "Authentication error"),
				API_TOKEN => answer(json!({ "status": "active" })),
				EXPIRED_TOKEN => answer(json!({ "status": "expired" })),
				_ => refuse(StatusCode::UNAUTHORIZED, "Invalid API Token"),
			};
		}
		("GET", ["user", "tokens", "verify"]) => {
			return if bearer == USER_TOKEN {
				answer(json!({ "status": "active" }))
			} else {
				refuse(StatusCode::UNAUTHORIZED, "Invalid API Token")
			};
		}
		_ => {}
	}
	if bearer != API_TOKEN {
		return refuse(StatusCode::FORBIDDEN, "Invalid API Token");
	}
	let name_param = query
		.split('&')
		.find_map(|p| p.strip_prefix("name="))
		.unwrap_or_default()
		.to_owned();
	match (method.as_str(), parts.as_slice()) {
		("POST", ["accounts", _, "cfd_tunnel"]) => {
			let mut tunnels = cf.tunnels.lock().unwrap();
			let id = format!("tun-{}", tunnels.len() + 1);
			tunnels.push(id.clone());
			answer(json!({ "id": id, "name": body["name"] }))
		}
		("GET", ["accounts", _, "cfd_tunnel", _, "token"]) => answer(json!(RUN_TOKEN)),
		("PUT", ["accounts", _, "cfd_tunnel", _, "configurations"]) => {
			if let Some(message) = cf.fail_configure.lock().unwrap().take() {
				return refuse(StatusCode::BAD_REQUEST, &message);
			}
			answer(json!({}))
		}
		("DELETE", ["accounts", _, "cfd_tunnel", id]) => {
			cf.tunnels.lock().unwrap().retain(|t| t != id);
			answer(json!({}))
		}
		("GET", ["zones"]) => answer(json!(
			cf.zones
				.lock()
				.unwrap()
				.iter()
				.filter(|(name, _)| *name == name_param)
				.map(|(name, id)| json!({ "id": id, "name": name }))
				.collect::<Vec<_>>()
		)),
		("GET", ["zones", zone, "dns_records"]) => answer(json!(
			cf.records
				.lock()
				.unwrap()
				.iter()
				.filter(|(z, _, name, _)| z == zone && *name == name_param)
				.map(|(_, id, name, content)| json!({ "id": id, "name": name, "content": content }))
				.collect::<Vec<_>>()
		)),
		("POST", ["zones", zone, "dns_records"]) => {
			let mut records = cf.records.lock().unwrap();
			let id = format!("rec-{}", records.len() + 1);
			records.push((
				(*zone).to_owned(),
				id.clone(),
				body["name"].as_str().unwrap().to_owned(),
				body["content"].as_str().unwrap().to_owned(),
			));
			answer(json!({ "id": id }))
		}
		("PUT", ["zones", _, "dns_records", id]) => {
			for r in cf.records.lock().unwrap().iter_mut().filter(|r| r.1 == *id) {
				r.3 = body["content"].as_str().unwrap().to_owned();
			}
			answer(json!({ "id": id }))
		}
		("DELETE", ["zones", _, "dns_records", id]) => {
			cf.records.lock().unwrap().retain(|r| r.1 != *id);
			answer(json!({ "id": id }))
		}
		_ => refuse(StatusCode::NOT_FOUND, "no such endpoint"),
	}
}

/// A stand-in Cloudflare API; the address it listens on.
async fn fake_cloudflare() -> (Arc<Cloudflare>, String) {
	let cf = Arc::new(Cloudflare::default());
	cf.zones.lock().unwrap().extend([
		("example.com".to_owned(), "zone-example".to_owned()),
		("shop.example.com".to_owned(), "zone-shop".to_owned()),
	]);
	let app = Router::new().fallback(handle).with_state(cf.clone());
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = format!("http://{}", listener.local_addr().unwrap());
	tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	(cf, url)
}

#[derive(Default)]
struct Agent {
	tokens: Mutex<Vec<Value>>,
	deletes: Mutex<u32>,
	/// Its data directory was wiped: `GET /v1/tunnel` says no token is held.
	wiped: Mutex<bool>,
	/// The ingresses it was told to ensure, as JSON.
	ensures: Mutex<Vec<Value>>,
	/// `GET /v1/health` never answers: a host that is up and stuck.
	hang: std::sync::atomic::AtomicBool,
}

/// An agent on the local socket that keeps the tunnel calls it is sent.
fn fake_agent(state: &AppState, features: &[&str]) -> Arc<Agent> {
	let agent = Arc::new(Agent::default());
	let health = Health {
		version: "0.1.0".to_owned(),
		podman_version: "6.0.0".to_owned(),
		features: features.iter().map(|f| (*f).to_owned()).collect(),
		rootless: None,
		egress: None,
		runtimes: Vec::new(),
		default_runtime: None,
		unfiltered_routes: Vec::new(),
	};
	let (puts, deletes, ensures, wiped, hung) = (
		agent.clone(),
		agent.clone(),
		agent.clone(),
		agent.clone(),
		agent.clone(),
	);
	let app = Router::new()
		.route(
			"/v1/health",
			get(move || {
				let (health, hung) = (health.clone(), hung.clone());
				async move {
					if hung.hang.load(std::sync::atomic::Ordering::SeqCst) {
						std::future::pending::<()>().await;
					}
					Json(health)
				}
			}),
		)
		.route(
			"/v1/containers",
			get(|| async {
				Json(json!([{
					"id": "abc", "name": proto::TRAEFIK_CONTAINER, "state": "running",
					"exit_code": null, "gave_up": false,
				}]))
			}),
		)
		.route(
			"/v1/ingress/ensure",
			axum::routing::post(move |body: Bytes| async move {
				ensures
					.ensures
					.lock()
					.unwrap()
					.push(serde_json::from_slice(&body).unwrap());
				StatusCode::NO_CONTENT
			}),
		)
		.route(
			"/v1/tunnel",
			put(move |body: Bytes| async move {
				puts.tokens
					.lock()
					.unwrap()
					.push(serde_json::from_slice(&body).unwrap());
				StatusCode::NO_CONTENT
			})
			.get(move || async move { Json(json!({ "held": !*wiped.wiped.lock().unwrap() })) })
			.delete(move || async move {
				*deletes.deletes.lock().unwrap() += 1;
				StatusCode::NO_CONTENT
			}),
		);
	let listener = tokio::net::UnixListener::bind(&state.config.local_agent_socket).unwrap();
	tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	agent
}

struct Rig {
	app: Router,
	s: AppState,
	cf: Arc<Cloudflare>,
	agent: Arc<Agent>,
	token: String,
	team: i64,
	server: i64,
	project: i64,
	db: PgPool,
}

impl Rig {
	async fn new(db: PgPool) -> Self {
		let mut s = state(db.clone());
		let (cf, url) = fake_cloudflare().await;
		Arc::make_mut(&mut s.config).cloudflare_api = url;
		let agent = fake_agent(&s, &[proto::FEATURE_TUNNEL]);
		let app = crate::routes::routes(s.clone()).await.unwrap();
		let (token, team) = user_with_team(&app, "alice").await;
		let (status, project) = call(
			&app,
			"POST",
			&format!("/api/v1/teams/{team}/projects"),
			Some(&token),
			Some(json!({ "name": "web", "slug": "web" })),
		)
		.await;
		assert!(status.is_success(), "{project}");
		Self {
			server: server_id(&db, team).await,
			project: project["id"].as_i64().unwrap(),
			app,
			s,
			cf,
			agent,
			token,
			team,
			db,
		}
	}

	async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
		call(
			&self.app,
			method,
			&format!("/api/v1/teams/{}{path}", self.team),
			Some(&self.token),
			body,
		)
		.await
	}

	async fn account(&self, name: &str) -> i64 {
		let (status, account) = self
			.call(
				"POST",
				"/cloudflare-accounts",
				Some(json!({ "name": name, "account_id": ACCOUNT, "api_token": API_TOKEN })),
			)
			.await;
		assert_eq!(status, StatusCode::OK, "{account}");
		account["id"].as_i64().unwrap()
	}

	async fn enable(&self, account: i64) -> (StatusCode, Value) {
		self.call(
			"PUT",
			&format!("/servers/{}/tunnel", self.server),
			Some(json!({ "cloudflare_account_id": account })),
		)
		.await
	}

	async fn application(&self, slug: &str) -> i64 {
		let (status, app) = self
			.call(
				"POST",
				&format!("/projects/{}/applications", self.project),
				Some(json!({
					"name": slug, "slug": slug, "server_id": self.server,
					"repo_url": "https://github.com/acme/shop", "git_ref": "main",
					"container_port": 3000,
				})),
			)
			.await;
		assert!(status.is_success(), "{app}");
		app["id"].as_i64().unwrap()
	}

	async fn domain(&self, app: i64, body: Value) -> (StatusCode, Value) {
		self.call(
			"POST",
			&format!("/projects/{}/applications/{app}/domains", self.project),
			Some(body),
		)
		.await
	}
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn an_account_is_checked_with_cloudflare_sealed_and_never_returned(db: PgPool) {
	let r = Rig::new(db.clone()).await;
	let id = r.account("prod").await;

	let verify = &r.cf.seen()[0];
	assert_eq!(
		(
			verify.method.as_str(),
			verify.path.as_str(),
			verify.bearer.as_str()
		),
		(
			"GET",
			format!("/accounts/{ACCOUNT}/tokens/verify").as_str(),
			API_TOKEN
		)
	);
	let stored: Vec<u8> = sqlx::query_scalar("SELECT api_token FROM cloudflare_accounts")
		.fetch_one(&db)
		.await
		.unwrap();
	assert!(
		!stored
			.windows(API_TOKEN.len())
			.any(|w| w == API_TOKEN.as_bytes())
	);
	assert_eq!(r.s.secrets.decrypt(&stored).unwrap(), API_TOKEN);

	let (status, list) = r.call("GET", "/cloudflare-accounts", None).await;
	assert_eq!(status, StatusCode::OK);
	assert_eq!(list[0]["id"], id);
	assert_eq!(list[0]["account_id"], ACCOUNT);
	assert!(!list.to_string().contains(API_TOKEN), "{list}");

	let audit: i64 = sqlx::query_scalar(
		"SELECT COUNT(*) FROM audit_events WHERE action = 'cloudflare_account.create'",
	)
	.fetch_one(&db)
	.await
	.unwrap();
	assert_eq!(audit, 1);
}

async fn add(r: &Rig, account_id: &str, api_token: &str) -> (StatusCode, Value) {
	r.call(
		"POST",
		"/cloudflare-accounts",
		Some(json!({ "name": "prod", "account_id": account_id, "api_token": api_token })),
	)
	.await
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_user_owned_token_is_accepted_after_the_account_endpoint_refuses_it(db: PgPool) {
	let r = Rig::new(db.clone()).await;
	let (status, body) = add(&r, ACCOUNT, USER_TOKEN).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	let paths: Vec<_> = r.cf.seen().into_iter().map(|c| c.path).collect();
	assert_eq!(
		paths,
		[
			format!("/accounts/{ACCOUNT}/tokens/verify"),
			"/user/tokens/verify".to_owned()
		]
	);
	assert_eq!(crate::tests::count(&db, "cloudflare_accounts").await, 1);
	assert!(!body.to_string().contains(USER_TOKEN), "{body}");
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn an_account_owned_token_is_accepted_without_asking_the_user_endpoint(db: PgPool) {
	let r = Rig::new(db).await;
	r.account("prod").await;
	assert_eq!(r.cf.seen().len(), 1, "{:?}", r.cf.seen());
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_token_neither_endpoint_accepts_is_refused_with_cloudflares_words(db: PgPool) {
	let r = Rig::new(db.clone()).await;
	let (status, body) = add(&r, ACCOUNT, "wrong-token-0000").await;
	assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
	assert_eq!(body["error"], "Invalid API Token");
	assert!(!body.to_string().contains("wrong-token-0000"), "{body}");

	let other = "f".repeat(32);
	let (status, body) = add(&r, &other, API_TOKEN).await;
	assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
	assert_eq!(body["error"], "Authentication error; Invalid API Token");
	assert!(!body.to_string().contains(API_TOKEN), "{body}");
	assert_eq!(crate::tests::count(&db, "cloudflare_accounts").await, 0);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn an_expired_token_is_refused_without_trying_the_user_endpoint(db: PgPool) {
	let r = Rig::new(db.clone()).await;
	let (status, body) = add(&r, ACCOUNT, EXPIRED_TOKEN).await;
	assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
	assert_eq!(body["error"], "the token is expired");
	assert!(!body.to_string().contains(EXPIRED_TOKEN), "{body}");
	assert_eq!(r.cf.seen().len(), 1);
	assert_eq!(crate::tests::count(&db, "cloudflare_accounts").await, 0);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_token_cloudflare_refuses_and_a_bad_account_id_store_nothing(db: PgPool) {
	let r = Rig::new(db.clone()).await;
	let (status, body) = r
		.call(
			"POST",
			"/cloudflare-accounts",
			Some(json!({ "name": "prod", "account_id": ACCOUNT, "api_token": "wrong" })),
		)
		.await;
	assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
	assert_eq!(body["error"], "Invalid API Token", "Cloudflare's own words");

	let calls_before = r.cf.seen().len();
	let (status, body) = r
		.call(
			"POST",
			"/cloudflare-accounts",
			Some(json!({ "name": "prod", "account_id": "short", "api_token": API_TOKEN })),
		)
		.await;
	assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
	assert_eq!(r.cf.seen().len(), calls_before, "refused before any call");
	assert_eq!(crate::tests::count(&db, "cloudflare_accounts").await, 0);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_tunnel_is_made_its_token_goes_to_the_agent_and_a_second_is_refused(db: PgPool) {
	let r = Rig::new(db.clone()).await;
	let account = r.account("prod").await;
	let (status, body) = r.enable(account).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(body["enabled"], true);
	assert_eq!(body["tunnel_id"], "tun-1");
	assert!(!body.to_string().contains(RUN_TOKEN));

	let created = r.cf.bodies("POST", "/cfd_tunnel");
	let name = created[0]["name"].as_str().unwrap();
	assert!(
		name.starts_with("podkit-") && name.ends_with(&format!("-{}", r.server)),
		"{name}"
	);
	assert_eq!(created[0]["config_src"], "cloudflare");

	let sent = r.agent.tokens.lock().unwrap().clone();
	assert_eq!(sent, [json!({ "token": RUN_TOKEN })]);
	assert_eq!(
		r.agent.ensures.lock().unwrap().len(),
		1,
		"a running Traefik is told to take its tunnel entrypoint now"
	);
	assert!(
		!r.agent.ensures.lock().unwrap()[0]
			.to_string()
			.contains(RUN_TOKEN)
	);
	let stored: Vec<u8> = sqlx::query_scalar("SELECT tunnel_token FROM server_tunnels")
		.fetch_one(&db)
		.await
		.unwrap();
	assert_eq!(r.s.secrets.decrypt(&stored).unwrap(), RUN_TOKEN);

	let (status, body) = r.enable(account).await;
	assert_eq!(status, StatusCode::CONFLICT, "{body}");
	assert_eq!(
		r.cf.tunnels.lock().unwrap().len(),
		1,
		"no second tunnel was made"
	);

	let (status, body) = r
		.call("DELETE", &format!("/cloudflare-accounts/{account}"), None)
		.await;
	assert_eq!(
		status,
		StatusCode::CONFLICT,
		"a tunnel needs its account: {body}"
	);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_podgate_server_is_refused_and_a_tunnel_the_agent_did_not_take_is_deleted_again(
	db: PgPool,
) {
	let r = Rig::new(db.clone()).await;
	let account = r.account("prod").await;
	sqlx::query("UPDATE servers SET ingress_proxy = 'podgate'")
		.execute(&db)
		.await
		.unwrap();
	let (status, body) = r.enable(account).await;
	assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
	assert_eq!(
		body["error"],
		"Cloudflare Tunnel needs Traefik on this server for now."
	);
	assert!(
		r.cf.bodies("POST", "/cfd_tunnel").is_empty(),
		"nothing was made at Cloudflare"
	);

	sqlx::query("UPDATE servers SET ingress_proxy = 'traefik'")
		.execute(&db)
		.await
		.unwrap();
	// An agent that rejects the token: the tunnel just made must not be left behind.
	let _ = std::fs::remove_file(&r.s.config.local_agent_socket);
	let listener = tokio::net::UnixListener::bind(&r.s.config.local_agent_socket).unwrap();
	let health = Health {
		version: "0.1.0".to_owned(),
		podman_version: "6.0.0".to_owned(),
		features: vec![proto::FEATURE_TUNNEL.to_owned()],
		rootless: None,
		egress: None,
		runtimes: Vec::new(),
		default_runtime: None,
		unfiltered_routes: Vec::new(),
	};
	let broken = Router::new()
		.route("/v1/health", get(move || async move { Json(health) }))
		.route(
			"/v1/tunnel",
			put(|| async { StatusCode::INTERNAL_SERVER_ERROR }),
		);
	tokio::spawn(async move { axum::serve(listener, broken).await.unwrap() });
	let (status, _) = r.enable(account).await;
	assert!(!status.is_success());
	assert!(
		r.cf.tunnels.lock().unwrap().is_empty(),
		"the unused tunnel was deleted"
	);
	assert_eq!(crate::tests::count(&db, "server_tunnels").await, 0);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_domain_through_the_tunnel_configures_it_and_points_a_proxied_record_at_it(db: PgPool) {
	let r = Rig::new(db.clone()).await;
	let account = r.account("prod").await;
	r.enable(account).await;
	let web = r.application("web").await;
	let api = r.application("api").await;

	let (status, made) = r
		.domain(
			web,
			json!({ "hostname": "App.Example.com", "via_tunnel": true }),
		)
		.await;
	assert_eq!(status, StatusCode::OK, "{made}");
	assert_eq!(made["via_tunnel"], true);

	let configs = r.cf.bodies("PUT", "/configurations");
	assert_eq!(
		configs[0],
		json!({ "config": { "ingress": [
			{ "hostname": "app.example.com", "service": "http://podkit-traefik:8081" },
			{ "service": "http_status:404" },
		] } })
	);
	assert_eq!(
		r.cf.records.lock().unwrap().clone(),
		[(
			"zone-example".to_owned(),
			"rec-1".to_owned(),
			"app.example.com".to_owned(),
			"tun-1.cfargotunnel.com".to_owned()
		)]
	);
	let record = r.cf.bodies("POST", "/dns_records");
	assert_eq!(record[0]["type"], "CNAME");
	assert_eq!(record[0]["proxied"], true);

	// The longest suffix that is a zone of the account holds the record, and the routes keep
	// every host of the server, whichever application it is of.
	let (status, made) = r
		.domain(
			api,
			json!({ "hostname": "b.shop.example.com", "via_tunnel": true }),
		)
		.await;
	assert_eq!(status, StatusCode::OK, "{made}");
	assert_eq!(r.cf.records.lock().unwrap()[1].0, "zone-shop");
	let configs = r.cf.bodies("PUT", "/configurations");
	let hosts: Vec<&str> = configs[1]["config"]["ingress"]
		.as_array()
		.unwrap()
		.iter()
		.filter_map(|i| i["hostname"].as_str())
		.collect();
	assert_eq!(hosts, ["app.example.com", "b.shop.example.com"]);

	// Removing one takes its route and its record, and leaves the other.
	let (status, _) = r
		.call(
			"DELETE",
			&format!(
				"/projects/{}/applications/{web}/domains/{}",
				r.project,
				made_id(&r, "app.example.com").await
			),
			None,
		)
		.await;
	assert_eq!(status, StatusCode::OK);
	let configs = r.cf.bodies("PUT", "/configurations");
	assert_eq!(
		configs[2]["config"]["ingress"],
		json!([
			{ "hostname": "b.shop.example.com", "service": "http://podkit-traefik:8081" },
			{ "service": "http_status:404" },
		])
	);
	let left: Vec<String> =
		r.cf.records
			.lock()
			.unwrap()
			.iter()
			.map(|x| x.2.clone())
			.collect();
	assert_eq!(left, ["b.shop.example.com"]);

	// While one is served through it, the tunnel stays.
	let (status, body) = r
		.call("DELETE", &format!("/servers/{}/tunnel", r.server), None)
		.await;
	assert_eq!(status, StatusCode::CONFLICT, "{body}");
	assert!(
		body["error"]
			.as_str()
			.unwrap()
			.contains("b.shop.example.com")
	);
}

async fn made_id(r: &Rig, host: &str) -> i64 {
	sqlx::query_scalar("SELECT id FROM custom_domains WHERE hostname = $1")
		.bind(host)
		.fetch_one(&r.db)
		.await
		.unwrap()
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_host_with_no_zone_and_a_cloudflare_failure_store_no_domain(db: PgPool) {
	let r = Rig::new(db.clone()).await;
	let account = r.account("prod").await;
	r.enable(account).await;
	let web = r.application("web").await;

	let (status, body) = r
		.domain(
			web,
			json!({ "hostname": "app.other.org", "via_tunnel": true }),
		)
		.await;
	assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
	assert_eq!(
		body["error"],
		"No zone for app.other.org in this Cloudflare account."
	);
	assert!(
		r.cf.bodies("PUT", "/configurations").is_empty(),
		"nothing was configured"
	);

	*r.cf.fail_configure.lock().unwrap() = Some("Tunnel configuration is invalid".to_owned());
	let (status, body) = r
		.domain(
			web,
			json!({ "hostname": "app.example.com", "via_tunnel": true }),
		)
		.await;
	assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
	assert_eq!(body["error"], "Tunnel configuration is invalid");
	assert_eq!(crate::tests::count(&db, "custom_domains").await, 0);
	assert!(
		r.cf.records.lock().unwrap().is_empty(),
		"no record without the route"
	);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn only_a_whole_host_of_a_server_with_a_tunnel_may_use_it(db: PgPool) {
	let r = Rig::new(db.clone()).await;
	let web = r.application("web").await;
	let (status, body) = r
		.domain(
			web,
			json!({ "hostname": "app.example.com", "via_tunnel": true }),
		)
		.await;
	assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
	assert!(
		body["error"]
			.as_str()
			.unwrap()
			.contains("no Cloudflare Tunnel"),
		"{body}"
	);

	let account = r.account("prod").await;
	r.enable(account).await;
	for bad in [
		json!({ "hostname": "app.example.com", "via_tunnel": true, "path_prefix": "/api" }),
		json!({ "hostname": "*.example.com", "via_tunnel": true }),
	] {
		let (status, body) = r.domain(web, bad.clone()).await;
		assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {body}");
	}
	assert_eq!(crate::tests::count(&db, "custom_domains").await, 0);
	assert!(r.cf.bodies("POST", "/dns_records").is_empty());
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn rules_keyed_on_the_callers_address_are_refused_on_a_tunneled_domain(db: PgPool) {
	let r = Rig::new(db.clone()).await;
	let account = r.account("prod").await;
	r.enable(account).await;
	let web = r.application("web").await;
	r.domain(
		web,
		json!({ "hostname": "app.example.com", "via_tunnel": true }),
	)
	.await;

	let rules = crate::access_rules::service::RulesInput {
		allow: "10.0.0.0/8".to_owned(),
		redirect_permanent: true,
		..Default::default()
	};
	let refused = crate::access_rules::service::save(
		&r.db,
		crate::ids::UserId(crate::tests::user_id(&db, "alice").await),
		TeamId(r.team),
		crate::ids::ProjectId(r.project),
		ApplicationId(web),
		&rules,
	)
	.await;
	assert_eq!(
		refused.unwrap_err().to_string(),
		"Access rules keyed on the caller's address do not work through the tunnel yet."
	);

	// The other way round: the rule is there first.
	let plain = r.application("plain").await;
	crate::access_rules::service::save(
		&r.db,
		crate::ids::UserId(crate::tests::user_id(&db, "alice").await),
		TeamId(r.team),
		crate::ids::ProjectId(r.project),
		ApplicationId(plain),
		&rules,
	)
	.await
	.unwrap();
	let (status, body) = r
		.domain(
			plain,
			json!({ "hostname": "other.example.com", "via_tunnel": true }),
		)
		.await;
	assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_deploy_routes_the_tunneled_host_apart_from_the_certified_ones(db: PgPool) {
	let mut r = Rig::new(db.clone()).await;
	Arc::make_mut(&mut r.s.config).acme_email = Some("ops@example.com".to_owned());
	let account = r.account("prod").await;
	r.enable(account).await;
	let web = r.application("web").await;
	r.domain(
		web,
		json!({ "hostname": "app.example.com", "via_tunnel": true }),
	)
	.await;
	r.domain(web, json!({ "hostname": "www.example.com" }))
		.await;
	// The second domain shares the application, not the host: both are its own.
	let application = crate::applications::find_by_id(&db, ApplicationId(web))
		.await
		.unwrap()
		.unwrap();
	let server = crate::servers::find(&db, ServerId(r.server))
		.await
		.unwrap()
		.unwrap();

	let routing = crate::deployments::routing::custom_routing(&r.s, &application, &server)
		.await
		.unwrap();
	assert_eq!(routing.tunnel_hosts, ["app.example.com"]);
	assert_eq!(
		routing.https_hosts,
		["www.example.com"],
		"no certificate is ordered for the tunnel host"
	);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn turning_the_tunnel_off_deletes_it_and_the_account_can_go(db: PgPool) {
	let r = Rig::new(db.clone()).await;
	let account = r.account("prod").await;
	r.enable(account).await;
	let (status, body) = r
		.call("DELETE", &format!("/servers/{}/tunnel", r.server), None)
		.await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(body["enabled"], false);
	assert_eq!(*r.agent.deletes.lock().unwrap(), 1);
	assert_eq!(
		r.agent.ensures.lock().unwrap().len(),
		2,
		"and drops it again"
	);
	assert!(r.cf.tunnels.lock().unwrap().is_empty());
	assert_eq!(crate::tests::count(&db, "server_tunnels").await, 0);
	let (status, _) = r
		.call("DELETE", &format!("/cloudflare-accounts/{account}"), None)
		.await;
	assert_eq!(status, StatusCode::OK);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn deleting_an_application_takes_its_tunneled_domains_off_cloudflare(db: PgPool) {
	let r = Rig::new(db.clone()).await;
	let account = r.account("prod").await;
	r.enable(account).await;
	let web = r.application("web").await;
	r.domain(
		web,
		json!({ "hostname": "app.example.com", "via_tunnel": true }),
	)
	.await;
	let (status, body) = r
		.call(
			"DELETE",
			&format!("/projects/{}/applications/{web}", r.project),
			None,
		)
		.await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert!(r.cf.records.lock().unwrap().is_empty());
	let configs = r.cf.bodies("PUT", "/configurations");
	assert_eq!(
		configs.last().unwrap()["config"]["ingress"],
		json!([{ "service": "http_status:404" }])
	);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn another_team_cannot_use_an_account_or_a_server_it_does_not_own(db: PgPool) {
	let r = Rig::new(db.clone()).await;
	let account = r.account("prod").await;
	let (bob, bob_team) = user_with_team(&r.app, "bob").await;
	let (status, _) = call(
		&r.app,
		"GET",
		&format!("/api/v1/teams/{bob_team}/cloudflare-accounts"),
		Some(&bob),
		None,
	)
	.await;
	assert_eq!(status, StatusCode::OK);
	// His own server, her account.
	let his_server = server_id(&db, bob_team).await;
	let (status, body) = call(
		&r.app,
		"PUT",
		&format!("/api/v1/teams/{bob_team}/servers/{his_server}/tunnel"),
		Some(&bob),
		Some(json!({ "cloudflare_account_id": account })),
	)
	.await;
	assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
	let (status, _) = call(
		&r.app,
		"PUT",
		&format!("/api/v1/teams/{}/servers/{}/tunnel", r.team, r.server),
		Some(&bob),
		Some(json!({ "cloudflare_account_id": account })),
	)
	.await;
	assert_ne!(status, StatusCode::OK, "not his team");
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_server_is_not_switched_to_podgate_while_it_has_a_tunnel(db: PgPool) {
	let r = Rig::new(db.clone()).await;
	let account = r.account("prod").await;
	r.enable(account).await;
	let (status, body) = r
		.call(
			"PUT",
			&format!("/servers/{}/proxy", r.server),
			Some(json!({ "proxy": "podgate" })),
		)
		.await;
	assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
	assert_eq!(
		body["error"],
		"Turn off the Cloudflare Tunnel before switching this server to podgate."
	);
	let stored: Option<String> =
		sqlx::query_scalar("SELECT ingress_proxy FROM servers WHERE id = $1")
			.bind(r.server)
			.fetch_one(&db)
			.await
			.unwrap();
	assert_ne!(stored.as_deref(), Some("podgate"));
	let (status, _) = r
		.call(
			"PUT",
			&format!("/servers/{}/proxy", r.server),
			Some(json!({ "proxy": "traefik" })),
		)
		.await;
	assert_eq!(status, StatusCode::OK, "Traefik is fine");
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_server_that_lost_its_token_is_sent_it_again(db: PgPool) {
	let r = Rig::new(db.clone()).await;
	let account = r.account("prod").await;
	r.enable(account).await;
	let server = crate::servers::find(&db, ServerId(r.server))
		.await
		.unwrap()
		.unwrap();
	let client = r.s.agents.client(&r.s, &server).await.unwrap();
	let health = client.health().await.unwrap();

	crate::cloudflare::service::reconcile(&r.s, &server, &client, &health).await;
	assert_eq!(
		r.agent.tokens.lock().unwrap().len(),
		1,
		"it holds one: nothing is sent"
	);

	*r.agent.wiped.lock().unwrap() = true;
	crate::cloudflare::service::reconcile(&r.s, &server, &client, &health).await;
	let sent = r.agent.tokens.lock().unwrap().clone();
	assert_eq!(sent.len(), 2);
	assert_eq!(sent[1], json!({ "token": RUN_TOKEN }));
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_tunnel_of_a_server_whose_agent_is_gone_can_be_turned_off_and_the_server_deleted(
	db: PgPool,
) {
	let r = Rig::new(db.clone()).await;
	let account = r.account("prod").await;
	// A remote server that never got an agent, with a tunnel made while it had one.
	let key = crate::ids::SshKeyId::generate().0;
	sqlx::query("INSERT INTO ssh_keys (id, team_id, name, algorithm, private_key) VALUES ($1, $2, 'k', 'ed25519', ''::bytea)")
		.bind(key).bind(r.team).execute(&db).await.unwrap();
	let edge = crate::ids::ServerId::generate().0;
	sqlx::query(
		"INSERT INTO servers (id, team_id, name, hostname, ssh_user, ssh_key_id, podman_socket_path, is_local, status)
		VALUES ($1, $2, 'edge', '198.51.100.7', 'root', $3, '/run/podman.sock', FALSE, 'unreachable')",
	)
	.bind(edge).bind(r.team).bind(key).execute(&db).await.unwrap();
	sqlx::query(
		"INSERT INTO server_tunnels (server_id, cloudflare_account_id, tunnel_id, tunnel_token)
		VALUES ($1, $2, 'tun-gone', ''::bytea)",
	)
	.bind(edge)
	.bind(account)
	.execute(&db)
	.await
	.unwrap();
	r.cf.tunnels.lock().unwrap().push("tun-gone".to_owned());

	let (status, body) = r.call("DELETE", &format!("/servers/{edge}"), None).await;
	assert_eq!(status, StatusCode::CONFLICT, "{body}");
	assert!(
		body["error"]
			.as_str()
			.unwrap()
			.contains("Cloudflare tunnels (tun-gone)"),
		"{body}"
	);

	let (status, body) = r
		.call("DELETE", &format!("/servers/{edge}/tunnel"), None)
		.await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(body["enabled"], false);
	assert_eq!(
		body["note"],
		"The server's agent did not answer, so cloudflared was not stopped on the host; the tunnel is deleted at Cloudflare."
	);
	assert!(
		r.cf.tunnels.lock().unwrap().is_empty(),
		"deleted at Cloudflare"
	);
	assert_eq!(
		*r.agent.deletes.lock().unwrap(),
		0,
		"that agent is another server's"
	);

	let (status, body) = r.call("DELETE", &format!("/servers/{edge}"), None).await;
	assert!(status.is_success(), "{status} {body}");
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_tunnel_of_a_hung_agent_is_turned_off_after_one_health_timeout_and_never_asks_it_again(
	db: PgPool,
) {
	let r = Rig::new(db.clone()).await;
	let account = r.account("prod").await;
	let (status, body) = r.enable(account).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	let ensures = r.agent.ensures.lock().unwrap().len();

	r.agent
		.hang
		.store(true, std::sync::atomic::Ordering::SeqCst);
	let started = std::time::Instant::now();
	let (status, body) = r
		.call("DELETE", &format!("/servers/{}/tunnel", r.server), None)
		.await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert!(
		body["note"]
			.as_str()
			.unwrap()
			.starts_with("The server's agent did not answer"),
		"{body}"
	);
	assert!(
		started.elapsed() < std::time::Duration::from_secs(15),
		"one health timeout, not a second call to the same agent: {:?}",
		started.elapsed()
	);
	assert_eq!(
		*r.agent.deletes.lock().unwrap(),
		0,
		"the hung agent was not asked to stop it"
	);
	assert_eq!(
		r.agent.ensures.lock().unwrap().len(),
		ensures,
		"nor to set its proxy up"
	);
	assert_eq!(crate::tests::count(&db, "server_tunnels").await, 0);
}

/// What a token that expired or was revoked leaves: the sealed one the account holds is refused.
async fn expire_token(r: &Rig, account: i64) {
	let sealed = r.s.secrets.encrypt(EXPIRED_TOKEN).unwrap();
	sqlx::query("UPDATE cloudflare_accounts SET api_token = $2 WHERE id = $1")
		.bind(account)
		.bind(sealed)
		.execute(&r.db)
		.await
		.unwrap();
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_tunnel_whose_token_expired_is_forgotten_with_force_and_the_trap_opens(db: PgPool) {
	let r = Rig::new(db.clone()).await;
	let account = r.account("prod").await;
	r.enable(account).await;
	let web = r.application("web").await;
	let (status, made) = r
		.domain(
			web,
			json!({ "hostname": "app.example.com", "via_tunnel": true }),
		)
		.await;
	assert_eq!(status, StatusCode::OK, "{made}");
	let domain = made_id(&r, "app.example.com").await;
	expire_token(&r, account).await;
	let tunnel = format!("/servers/{}/tunnel", r.server);
	let name: String = sqlx::query_scalar("SELECT name FROM servers WHERE id = $1")
		.bind(r.server)
		.fetch_one(&db)
		.await
		.unwrap();

	// The trap: the domain, the tunnel and the account all refuse.
	let (status, _) = r
		.call(
			"DELETE",
			&format!(
				"/projects/{}/applications/{web}/domains/{domain}",
				r.project
			),
			None,
		)
		.await;
	assert!(!status.is_success(), "{status}");
	let (status, _) = r.call("DELETE", &tunnel, None).await;
	assert_eq!(status, StatusCode::CONFLICT);
	let (status, _) = r
		.call("DELETE", &format!("/cloudflare-accounts/{account}"), None)
		.await;
	assert_eq!(status, StatusCode::CONFLICT);

	// A mistyped name forgets nothing.
	let (status, body) = r
		.call("DELETE", &format!("{tunnel}?force=true&confirm=nope"), None)
		.await;
	assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
	assert_eq!(
		body["error"],
		"force must be the server's name, typed exactly."
	);
	assert_eq!(crate::tests::count(&db, "server_tunnels").await, 1);

	let (status, body) = r
		.call(
			"DELETE",
			&format!("{tunnel}?force=true&confirm={name}"),
			None,
		)
		.await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(body["enabled"], false);
	let note = body["note"].as_str().unwrap();
	assert!(
		note.starts_with("Cloudflare did not delete the tunnel"),
		"{note}"
	);
	assert!(note.contains("1 domain(s)"), "{note}");
	assert_eq!(crate::tests::count(&db, "server_tunnels").await, 0);
	assert_eq!(
		r.cf.tunnels.lock().unwrap().clone(),
		["tun-1"],
		"Cloudflare kept it, and the answer says so"
	);
	assert_eq!(
		*r.agent.deletes.lock().unwrap(),
		1,
		"cloudflared was stopped"
	);
	let diff: Value =
		sqlx::query_scalar("SELECT diff FROM audit_events WHERE action = 'server.tunnel_disable'")
			.fetch_one(&db)
			.await
			.unwrap();
	assert_eq!(diff["forced"], json!(true), "{diff}");
	assert_eq!(diff["deleted_at_cloudflare"], json!(false), "{diff}");
	assert_eq!(
		diff["domains_released"],
		json!(["app.example.com"]),
		"{diff}"
	);

	// What was stuck is free: the domain goes without Cloudflare, and so does the account.
	let (status, body) = r
		.call(
			"DELETE",
			&format!(
				"/projects/{}/applications/{web}/domains/{domain}",
				r.project
			),
			None,
		)
		.await;
	assert_eq!(status, StatusCode::OK, "{body}");
	let (status, body) = r
		.call("DELETE", &format!("/cloudflare-accounts/{account}"), None)
		.await;
	assert_eq!(status, StatusCode::OK, "{body}");
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_forced_turn_off_with_a_working_token_deletes_the_tunnel_as_usual(db: PgPool) {
	let r = Rig::new(db.clone()).await;
	let account = r.account("prod").await;
	r.enable(account).await;
	let name: String = sqlx::query_scalar("SELECT name FROM servers WHERE id = $1")
		.bind(r.server)
		.fetch_one(&db)
		.await
		.unwrap();
	let (status, body) = r
		.call(
			"DELETE",
			&format!("/servers/{}/tunnel?force=true&confirm={name}", r.server),
			None,
		)
		.await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(body["note"], Value::Null, "{body}");
	assert!(r.cf.tunnels.lock().unwrap().is_empty());
	assert_eq!(crate::tests::count(&db, "server_tunnels").await, 0);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn an_account_whose_token_expired_takes_a_new_one_that_cloudflare_confirms(db: PgPool) {
	let r = Rig::new(db.clone()).await;
	let account = r.account("prod").await;
	expire_token(&r, account).await;
	let (status, body) = r.enable(account).await;
	assert!(!status.is_success(), "{status} {body}");

	let path = format!("/cloudflare-accounts/{account}/token");
	// A token Cloudflare does not confirm replaces nothing.
	let (status, body) = r
		.call("PUT", &path, Some(json!({ "api_token": EXPIRED_TOKEN })))
		.await;
	assert!(!status.is_success(), "{status} {body}");
	let (status, _) = r.enable(account).await;
	assert!(
		!status.is_success(),
		"the old token is still the one stored"
	);

	let (status, body) = r
		.call("PUT", &path, Some(json!({ "api_token": API_TOKEN })))
		.await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(body["id"], account);
	assert!(
		!body.to_string().contains(API_TOKEN),
		"the token does not come back"
	);
	let (status, body) = r.enable(account).await;
	assert_eq!(
		status,
		StatusCode::OK,
		"the stored token is the new one: {body}"
	);
	let diff: Value = sqlx::query_scalar(
		"SELECT diff FROM audit_events WHERE action = 'cloudflare_account.token_replace'",
	)
	.fetch_one(&db)
	.await
	.unwrap();
	assert!(!diff.to_string().contains(API_TOKEN), "{diff}");
}

/// Two rows of one host are one agent, which runs one `cloudflared`: a second row's tunnel
/// would take the first one's place.
#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_host_with_a_tunnel_gets_no_second_one_through_another_row(db: PgPool) {
	let r = Rig::new(db.clone()).await;
	let account = r.account("prod").await;
	assert_eq!(r.enable(account).await.0, StatusCode::OK);
	let (_, bobs) = user_with_team(&r.app, "bob").await;
	let other_row = server_id(&db, bobs).await;
	sqlx::query("UPDATE server_tunnels SET server_id = $1")
		.bind(other_row)
		.execute(&db)
		.await
		.unwrap();
	let (status, body) = r.enable(account).await;
	assert_eq!(status, StatusCode::CONFLICT, "{body}");
	assert_eq!(r.cf.tunnels.lock().unwrap().len(), 1);
}
