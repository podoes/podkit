pub mod api_tokens;
pub mod apps;
pub mod avatars;
pub mod browser;
pub mod cron_ui;
pub mod dbs;
#[cfg(test)]
mod followups;
pub mod git_providers;
pub mod grid;
pub mod health;
pub mod importers;
pub mod infrastructure_ui;
#[cfg(test)]
mod layers;
pub mod log_search;
pub mod mcp_servers;
pub mod models_env;
pub mod notifications_ui;
#[cfg(test)]
pub(crate) mod permission_table;
pub mod registries_ui;
pub mod rich;
pub mod route_table;
pub mod scanning;
pub mod smtp;
pub mod stacks_ui;
pub mod tailscale;
#[cfg(test)]
mod tenancy;
#[cfg(test)]
mod tenancy_hardening;
pub mod throttle;
pub mod two_factor;
pub mod uptime_ui;
pub mod volume_backups;

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use crypto::age::{SecretBox, generate_identity};
use serde_json::Value;
pub use sqlx::PgPool;
pub use sqlx::test as db_test;
use tower::ServiceExt;

use crate::agents::AgentPool;
use crate::jobs::worker::Jobs;
use crate::logs::LogHub;
use crate::state::{AppState, Config, Registration, TeamCreation};

/// The router of this crate over a test [`state`]: the API, without the web UI. A test of
/// a page, or of anything else that needs the pages, lives in `podkit-ui`, whose `app` has both.
pub async fn app(db: PgPool) -> Router {
	crate::routes::routes(state(db)).await.unwrap()
}

/// The `podkit-agent` a live test starts, built by `cargo build -p agent`.
///
/// # Panics
/// When there is none above the test binary.
pub fn agent_binary() -> std::path::PathBuf {
	// Next to the profile directory; how deep the test binary sits under it depends on cargo.
	let exe = std::env::current_exe().unwrap();
	exe.ancestors()
		.map(|dir| dir.join("podkit-agent"))
		.find(|binary| binary.is_file())
		.unwrap_or_else(|| {
			panic!(
				"no podkit-agent above {}; run `cargo build -p agent` first",
				exe.display()
			)
		})
}

/// Names the `podkit-agent` that a gated container runs as its health check, because the agent
/// in a live test is the test binary itself. The check runs inside the application's image
/// (`traefik/whoami` has no libc and no loader), so it needs a static binary:
/// `PODKIT_LIVE_STATIC_AGENT` names one (built for `x86_64-unknown-linux-musl`). Unset, it is the
/// `podkit-agent` that `cargo build -p agent` leaves next to the test binary, which only runs
/// where the container can reach the host's libraries (a Nix store the agent binds in).
///
/// # Panics
/// When `cargo build -p agent` fails.
pub fn use_the_real_agent_for_health_checks() {
	if let Some(path) = std::env::var_os("PODKIT_LIVE_STATIC_AGENT") {
		agent::health::set_agent_exe(path.into());
		return;
	}
	let target = std::env::current_exe()
		.unwrap()
		.parent()
		.and_then(std::path::Path::parent)
		.unwrap()
		.to_path_buf();
	let build = std::process::Command::new("cargo")
		.args(["build", "-p", "agent", "--bin", "podkit-agent"])
		.env("SQLX_OFFLINE", "true")
		.status()
		.expect("cargo build -p agent");
	assert!(build.success());
	agent::health::set_agent_exe(target.join("podkit-agent"));
}

/// The Podman socket a live test runs against: `PODKIT_LIVE_PODMAN_SOCKET`, a service of its
/// own, never the host's. Unset (or empty) the test has nothing to run on: it says so and
/// the caller returns, so `--ignored` on a machine without one is a skip, not a panic.
pub fn live_podman_socket(test: &str) -> Option<String> {
	let socket = socket_in(std::env::var("PODKIT_LIVE_PODMAN_SOCKET").ok());
	if socket.is_none() {
		eprintln!(
			"skipping {test}: set PODKIT_LIVE_PODMAN_SOCKET to the socket of a Podman service of its own (never the host's)"
		);
	}
	socket
}

/// What the variable's value says: a socket, or nothing to run on.
pub fn socket_in(value: Option<String>) -> Option<String> {
	value.filter(|s| !s.trim().is_empty())
}

/// The setup token [`app_with_registration`] arms.
pub const SETUP_TOKEN: &str = "test-setup-token-0123456789";

/// Like [`app`], with another registration policy (tests default to `Open`). On `first-user`
/// the first account needs [`SETUP_TOKEN`], as on a freshly started instance.
pub async fn app_with_registration(db: PgPool, registration: Registration) -> Router {
	crate::routes::routes(state_with_registration(db, registration))
		.await
		.unwrap()
}

/// [`app`] on a policy with the setup token armed as [`SETUP_TOKEN`], whatever the policy.
pub async fn app_with_setup_token(db: PgPool, registration: Registration) -> Router {
	crate::routes::routes(state_with_setup_token(db, registration))
		.await
		.unwrap()
}

/// The state of [`app_with_registration`]; `podkit-ui` builds its own router over it.
pub fn state_with_registration(db: PgPool, registration: Registration) -> AppState {
	let mut state = state(db);
	let mut config = (*state.config).clone();
	config.registration = registration;
	state.config = Arc::new(config);
	if registration == Registration::FirstUser {
		state.setup = Arc::new(crate::auth::setup::SetupToken::for_test(SETUP_TOKEN));
	}
	state
}

/// The state of [`state`] with another team creation policy (tests default to `Anyone`).
pub fn state_with_team_creation(db: PgPool, team_creation: TeamCreation) -> AppState {
	let mut state = state(db);
	let mut config = (*state.config).clone();
	config.team_creation = team_creation;
	state.config = Arc::new(config);
	state
}

/// The state of [`app_with_setup_token`]; `podkit-ui` builds its own router over it.
pub fn state_with_setup_token(db: PgPool, registration: Registration) -> AppState {
	let mut state = state(db);
	let mut config = (*state.config).clone();
	config.registration = registration;
	state.config = Arc::new(config);
	state.setup = Arc::new(crate::auth::setup::SetupToken::for_test(SETUP_TOKEN));
	state
}

/// A resolver for tests: every name is 127.0.0.1.
struct Loopback;

impl outbound::Lookup for Loopback {
	fn lookup<'a>(
		&'a self,
		_host: &'a str,
	) -> std::pin::Pin<
		Box<dyn std::future::Future<Output = std::io::Result<Vec<std::net::IpAddr>>> + Send + 'a>,
	> {
		Box::pin(async { Ok(vec![std::net::IpAddr::from([127, 0, 0, 1])]) })
	}
}

/// A full `AppState` over `db` with a throwaway data dir and no live agent.
pub fn state(db: PgPool) -> AppState {
	outbound::install_ring_provider();
	let data_dir = tempfile::tempdir().unwrap().keep();
	let log_dir = data_dir.join("logs").join("jobs");
	std::fs::create_dir_all(&log_dir).unwrap();
	let local_agent_socket = data_dir.join("agent.sock");
	AppState {
		db,
		secrets: Arc::new(SecretBox::from_identity_str(&generate_identity()).unwrap()),
		agents: Arc::new(AgentPool::new(local_agent_socket.clone())),
		jobs: Arc::new(Jobs::new()),
		logs: Arc::new(LogHub::new(log_dir)),
		http: reqwest::Client::new().into(),
		outbound: {
			// The stubs of the tests listen on 127.0.0.1: allow it, and let every name the
			// tests make up (`hooks.example.com`) resolve there too, where nothing listens, so
			// nothing reaches the real network. A test of the policy itself turns this off.
			let outbound =
				outbound::Outbound::with_lookup(false, Vec::new(), Arc::new(Loopback)).unwrap();
			outbound.loopback_ok(true);
			outbound
		},
		// Tests make many first accounts; the setup token has tests of its own.
		setup: Arc::new(crate::auth::setup::SetupToken::not_required()),
		shutdown: tokio_util::sync::CancellationToken::new(),
		access_recheck: crate::auth::access::RECHECK,
		#[cfg(feature = "cloud")]
		billing: crate::billing::Billing::cloud(),
		config: Arc::new(Config {
			ingress_port: 8088,
			https_port: 8443,
			acme_email: None,
			ingress_proxy: proto::Proxy::Traefik,
			acme_directory: None,
			acme_ca_file: None,
			agent_binaries_dir: data_dir.clone(),
			hf_endpoint: "http://127.0.0.1:1".to_owned(),
			template_catalog_url: "http://127.0.0.1:1".to_owned(),
			cloudflare_api: "http://127.0.0.1:1".to_owned(),
			model_ready_timeout: None,
			model_ready_interval: std::time::Duration::from_millis(20),
			local_agent_socket,
			data_dir,
			registration: Registration::Open,
			team_creation: TeamCreation::Anyone,
			outbound_private: None,
			deploy_deadline: crate::jobs::worker::DEFAULT_DEPLOY_DEADLINE,
			public_url: None,
			smtp: None,
		}),
	}
}

/// Undoes every migration, for a test that runs them itself: a test's database is a copy of
/// `template1`, which may be migrated already (`scripts/test-db.sh`).
pub async fn empty(db: &PgPool) {
	sqlx::raw_sql("DROP SCHEMA public CASCADE; CREATE SCHEMA public")
		.execute(db)
		.await
		.unwrap();
}

pub async fn call(
	app: &Router,
	method: &str,
	uri: &str,
	token: Option<&str>,
	body: Option<Value>,
) -> (StatusCode, Value) {
	let mut req = Request::builder().method(method).uri(uri);
	if let Some(t) = token {
		req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
	}
	let req = match body {
		Some(b) => req
			.header(header::CONTENT_TYPE, "application/json")
			.body(Body::from(b.to_string())),
		None => req.body(Body::empty()),
	}
	.unwrap();
	let resp = app.clone().oneshot(req).await.unwrap();
	let status = resp.status();
	let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
		.await
		.unwrap();
	let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
	(status, json)
}

/// Registers a user and logs in, with no team; returns the token.
pub async fn signup(app: &Router, name: &str) -> String {
	let email = format!("{name}@example.com");
	let creds =
		serde_json::json!({ "name": name, "email": email, "password": "correct horse battery" });
	let (s, _) = call(
		app,
		"POST",
		"/api/v1/auth/register",
		None,
		Some(creds.clone()),
	)
	.await;
	assert!(s.is_success(), "register {name}: {s}");
	let (s, login) = call(app, "POST", "/api/v1/auth/login", None, Some(creds)).await;
	assert_eq!(s, StatusCode::OK, "login {name}");
	login["token"].as_str().unwrap().to_owned()
}

/// Registers a user, logs in, creates a team; returns (token, team id).
pub async fn user_with_team(app: &Router, name: &str) -> (String, i64) {
	let token = signup(app, name).await;
	let (s, team) = call(
		app,
		"POST",
		"/api/v1/teams",
		Some(token.as_str()),
		Some(serde_json::json!({ "name": name, "slug": name })),
	)
	.await;
	assert!(s.is_success(), "create team {name}: {s}");
	(token, team["id"].as_i64().unwrap())
}

/// `member`'s account (their session token) joins `team` with `role` through an invite from
/// `owner`: the way into a team for someone the owner shares no team with.
pub async fn join_by_invite(
	app: &Router,
	owner: &str,
	team: i64,
	member: &str,
	email: &str,
	role: i64,
) {
	let (s, invite) = call(
		app,
		"POST",
		&format!("/api/v1/teams/{team}/invites"),
		Some(owner),
		Some(serde_json::json!({ "email": email, "role_id": role })),
	)
	.await;
	assert!(s.is_success(), "invite {email}: {s} {invite}");
	let link = invite["link"]
		.as_str()
		.expect("an invite nobody emailed hands back its link");
	let (s, body) = call(
		app,
		"POST",
		"/api/v1/auth/invites/accept",
		Some(member),
		Some(serde_json::json!({ "token": link.rsplit('/').next().unwrap() })),
	)
	.await;
	assert!(s.is_success(), "accept {email}: {s} {body}");
}

/// The one `i64` that `sql` selects (`$1` bound to `arg` when given). For tests of
/// the UI, which must not carry queries themselves.
pub async fn scalar(db: &PgPool, sql: &'static str, arg: Option<i64>) -> i64 {
	let query = sqlx::query_scalar(sql);
	match arg {
		Some(arg) => query.bind(arg).fetch_one(db).await.unwrap(),
		None => query.fetch_one(db).await.unwrap(),
	}
}

/// Runs `sql`, a fixed statement. For tests of the UI, which must not carry queries themselves.
pub async fn execute(db: &PgPool, sql: &'static str) {
	sqlx::query(sql).execute(db).await.unwrap();
}

/// Rows in `table`. For asserting that a refused request changed nothing.
pub async fn count(db: &PgPool, table: &str) -> i64 {
	sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
		.fetch_one(db)
		.await
		.unwrap()
}

/// Every column that points at `parent` (`users` or `teams`), from the schema itself.
async fn references(db: &PgPool, parent: &str) -> Vec<(String, String)> {
	sqlx::query_as(
		"SELECT c.conrelid::regclass::text, a.attname
		FROM pg_constraint c JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = ANY (c.conkey)
		WHERE c.contype = 'f' AND c.confrelid = ($1::text)::regclass",
	)
	.bind(parent)
	.fetch_all(db)
	.await
	.unwrap()
}

/// The rows of every table that point at the `parent` row `id`, as `table.column: count`:
/// empty once everything that belonged to it is gone.
pub async fn rows_pointing_at(db: &PgPool, parent: &str, id: i64) -> Vec<String> {
	let mut found = Vec::new();
	for (table, column) in references(db, parent).await {
		let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
			"SELECT COUNT(*) FROM {table} WHERE {column} = $1"
		)))
		.bind(id)
		.fetch_one(db)
		.await
		.unwrap();
		if n > 0 {
			found.push(format!("{table}.{column}: {n}"));
		}
	}
	found
}

/// The id of the user called `name`.
pub async fn user_id(db: &PgPool, name: &str) -> i64 {
	sqlx::query_scalar("SELECT id FROM users WHERE name = $1")
		.bind(name)
		.fetch_one(db)
		.await
		.unwrap()
}

/// The id of the role the user called `name` holds in `team`.
pub async fn member_role(db: &PgPool, team: i64, name: &str) -> i64 {
	sqlx::query_scalar(
		"SELECT m.role_id FROM team_members m JOIN users u ON u.id = m.user_id
		 WHERE m.team_id = $1 AND u.name = $2",
	)
	.bind(team)
	.bind(name)
	.fetch_one(db)
	.await
	.unwrap()
}

/// Defines a role owned by `team`.
pub async fn team_role(db: &PgPool, id: i64, team: i64, name: &str) {
	sqlx::query("INSERT INTO roles (id, team_id, name, is_default) VALUES ($1, $2, $3, FALSE)")
		.bind(id)
		.bind(team)
		.bind(name)
		.execute(db)
		.await
		.unwrap();
}

/// The id of the project with `slug`.
pub async fn project_id(db: &PgPool, slug: &str) -> i64 {
	sqlx::query_scalar("SELECT id FROM projects WHERE slug = $1")
		.bind(slug)
		.fetch_one(db)
		.await
		.unwrap()
}

/// Puts one application straight into `project`, running on `server`.
pub async fn seed_application_on(db: &PgPool, project: i64, server: i64) {
	sqlx::query(
		"INSERT INTO applications (id, project_id, server_id, name, slug, repo_url, container_port)
		 VALUES (5002, $1, $2, 'Pinned', 'pinned', 'https://example.com/r.git', 3000)",
	)
	.bind(project)
	.bind(server)
	.execute(db)
	.await
	.unwrap();
}

/// Puts an application and a database straight into `project`, on its team's
/// local server, so pages that list them have something to show.
pub async fn seed_app_and_database(db: &PgPool, team: i64, project: i64) {
	let server: i64 = sqlx::query_scalar("SELECT id FROM servers WHERE team_id = $1")
		.bind(team)
		.fetch_one(db)
		.await
		.unwrap();
	sqlx::query(
		"INSERT INTO applications (id, project_id, server_id, name, slug, repo_url, container_port)
		 VALUES (5001, $1, $2, 'Storefront', 'storefront', 'https://example.com/r.git', 3000)",
	)
	.bind(project)
	.bind(server)
	.execute(db)
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO databases (id, project_id, server_id, name, engine, version, credentials)
		 VALUES (6001, $1, $2, 'orders', 'postgres', '17', 'x')",
	)
	.bind(project)
	.bind(server)
	.execute(db)
	.await
	.unwrap();
}

/// Gives every server of `team` the hardware snapshot `hardware`.
pub async fn set_hardware(db: &PgPool, team: i64, hardware: &proto::Hardware) {
	sqlx::query("UPDATE servers SET hardware = $2 WHERE team_id = $1")
		.bind(team)
		.bind(sqlx::types::Json(hardware))
		.execute(db)
		.await
		.unwrap();
}

/// The id of the team's (local) server. Only the instance administrator's teams get one when
/// they are created, so a team made by anyone else is given it here, as a fixture.
pub async fn server_id(db: &PgPool, team: i64) -> i64 {
	sqlx::query(
		"INSERT INTO servers (id, team_id, name, hostname, podman_socket_path, is_local, status)
		SELECT $2, $1, 'local', 'localhost', '/run/podman.sock', TRUE, 'active'
		WHERE NOT EXISTS (SELECT 1 FROM servers WHERE team_id = $1)",
	)
	.bind(team)
	.bind(crate::ids::ServerId::generate())
	.execute(db)
	.await
	.unwrap();
	sqlx::query_scalar("SELECT id FROM servers WHERE team_id = $1 ORDER BY id LIMIT 1")
		.bind(team)
		.fetch_one(db)
		.await
		.unwrap()
}

/// A ready download and a model serving it, in `project` on the team's
/// server. Returns (model file id, model id).
pub async fn seed_model(
	db: &PgPool,
	team: i64,
	project: i64,
	name: &str,
	status: &str,
	container_id: Option<&str>,
) -> (i64, i64) {
	let server = server_id(db, team).await;
	let (files, model) = (crypto::generate_id(), crypto::generate_id());
	sqlx::query(
		"INSERT INTO model_files
			(id, team_id, server_id, repo, revision, selection, total_bytes, downloaded_bytes,
			 status, volume_name)
		VALUES ($1, $2, $3, 'acme/open', 'main', '{\"include\":[],\"files\":[\"q.gguf\"]}', 2000000000,
			2000000000, 'ready', $4)",
	)
	.bind(files)
	.bind(team)
	.bind(server)
	.bind(format!("model-files-{files}"))
	.execute(db)
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO models
			(id, project_id, server_id, model_files_id, name, slug, engine, image, port,
			 model_path, served_name, context_size, status, container_id)
		VALUES ($1, $2, $3, $4, $5, $6, 'llama_cpu', 'img', 8080, 'q.gguf', $7, 4096, $8, $9)",
	)
	.bind(model)
	.bind(project)
	.bind(server)
	.bind(files)
	.bind(name)
	.bind(format!("slug-{model}"))
	.bind(format!("served-{model}"))
	.bind(status)
	.bind(container_id)
	.execute(db)
	.await
	.unwrap();
	(files, model)
}

/// Sets a download's status and progress.
pub async fn set_file_status(db: &PgPool, id: i64, status: &str, downloaded: i64) {
	sqlx::query("UPDATE model_files SET status = $2, downloaded_bytes = $3 WHERE id = $1")
		.bind(id)
		.bind(status)
		.bind(downloaded)
		.execute(db)
		.await
		.unwrap();
}

/// Forgets what every server reported about its hardware.
pub async fn clear_hardware(db: &PgPool) {
	sqlx::query("UPDATE servers SET hardware = NULL")
		.execute(db)
		.await
		.unwrap();
}

/// Sets a model's status and error.
pub async fn set_model_status(db: &PgPool, id: i64, status: &str, error: Option<&str>) {
	sqlx::query("UPDATE models SET status = $2, error = $3 WHERE id = $1")
		.bind(id)
		.bind(status)
		.bind(error)
		.execute(db)
		.await
		.unwrap();
}

/// Marks a download failed with `error`.
pub async fn fail_file(db: &PgPool, id: i64, error: &str) {
	sqlx::query("UPDATE model_files SET status = 'failed', error = $2 WHERE id = $1")
		.bind(id)
		.bind(error)
		.execute(db)
		.await
		.unwrap();
}

/// The id of the team with `slug`.
pub async fn team_id(db: &PgPool, slug: &str) -> i64 {
	sqlx::query_scalar("SELECT id FROM teams WHERE slug = $1")
		.bind(slug)
		.fetch_one(db)
		.await
		.unwrap()
}

/// One hour of gateway usage, `hours_ago` hours back.
#[allow(clippy::too_many_arguments, reason = "a row of model_usage")]
pub async fn seed_usage(
	db: &PgPool,
	key_hash: &str,
	model: i64,
	hours_ago: i32,
	requests: i64,
	input: i64,
	output: i64,
	application: Option<i64>,
) {
	sqlx::query(
		"INSERT INTO model_usage
			(key_hash, model_id, hour, application_id, requests, input_tokens, output_tokens)
		VALUES ($1, $2, date_trunc('hour', NOW()) - make_interval(hours => $3), $4, $5, $6, $7)",
	)
	.bind(key_hash)
	.bind(model)
	.bind(hours_ago)
	.bind(application)
	.bind(requests)
	.bind(input)
	.bind(output)
	.execute(db)
	.await
	.unwrap();
}

/// The hash of a model's playground key.
pub async fn playground_hash(db: &PgPool, model: i64) -> String {
	sqlx::query_scalar("SELECT key_hash FROM playground_keys WHERE model_id = $1")
		.bind(model)
		.fetch_one(db)
		.await
		.unwrap()
}

/// The id of `team`'s local server.
pub async fn local_server_id(db: &PgPool, team: i64) -> i64 {
	server_id(db, team).await
}

/// A real, unencrypted Ed25519 key, for what is sent through the API and the forms.
pub const SSH_KEY: &str = include_str!("../ssh_keys/fixtures/ed25519_openssh");

/// A vault entry of `team` holding placeholder key bytes, for rows that only need the foreign
/// key. Returns its id.
pub async fn seed_key(db: &PgPool, team: i64, name: &str) -> i64 {
	let id = crypto::generate_id();
	sqlx::query(
		"INSERT INTO ssh_keys (id, team_id, name, algorithm, private_key)
		 VALUES ($1, $2, $3, 'ed25519', decode('00', 'hex'))",
	)
	.bind(id)
	.bind(team)
	.bind(name)
	.execute(db)
	.await
	.unwrap();
	id
}

/// Adds a server of `team` that is not active, to check it can't be picked.
pub async fn add_pending_server(db: &PgPool, team: i64) -> i64 {
	let key = seed_key(db, team, "builder key").await;
	sqlx::query_scalar(
		"INSERT INTO servers (id, team_id, name, hostname, ssh_user, ssh_key_id, podman_socket_path, is_local, status)
		 VALUES (7001, $1, 'builder', '203.0.113.9', 'root', $2, '/x', FALSE, 'pending') RETURNING id",
	)
	.bind(team)
	.bind(key)
	.fetch_one(db)
	.await
	.unwrap()
}

/// Whether the application with `slug` has a stored deploy key, git token
/// and webhook secret. The values themselves never leave the database.
pub async fn stored_secrets(db: &PgPool, slug: &str) -> (bool, bool, bool) {
	sqlx::query_as(
		"SELECT deploy_key_id IS NOT NULL, git_token IS NOT NULL, webhook_secret IS NOT NULL
		 FROM applications WHERE slug = $1",
	)
	.bind(slug)
	.fetch_one(db)
	.await
	.unwrap()
}

/// The id of the application with `slug`.
pub async fn application_id(db: &PgPool, slug: &str) -> i64 {
	sqlx::query_scalar("SELECT id FROM applications WHERE slug = $1")
		.bind(slug)
		.fetch_one(db)
		.await
		.unwrap()
}

/// A deployment of `application` in `status`.
pub async fn seed_deployment(db: &PgPool, application: i64, status: &str) {
	sqlx::query("INSERT INTO deployments (id, application_id, status) VALUES ($1, $2, $3)")
		.bind(application + 1)
		.bind(application)
		.bind(status)
		.execute(db)
		.await
		.unwrap();
}

/// Inserts a deployment of `application` straight into `status`, as if it
/// had run: a commit, a start and an end time 75 seconds apart.
pub async fn insert_deployment(
	db: &PgPool,
	application: i64,
	id: i64,
	status: &str,
	image: Option<&str>,
	container: Option<&str>,
) {
	sqlx::query(
		"INSERT INTO deployments (id, application_id, status, image_tag, container_id,
			commit_sha, started_at, finished_at)
		VALUES ($1, $2, $3, $4, $5, 'abcdef1234567890', NOW() - INTERVAL '75 seconds', NOW())",
	)
	.bind(id)
	.bind(application)
	.bind(status)
	.bind(image)
	.bind(container)
	.execute(db)
	.await
	.unwrap();
}

/// The status of deployment `id`.
pub async fn deployment_status(db: &PgPool, id: i64) -> String {
	sqlx::query_scalar("SELECT status FROM deployments WHERE id = $1")
		.bind(id)
		.fetch_one(db)
		.await
		.unwrap()
}

/// Moves deployment `id` to `status`, bypassing the state machine.
pub async fn set_deployment_status(db: &PgPool, id: i64, status: &str) {
	sqlx::query("UPDATE deployments SET status = $2 WHERE id = $1")
		.bind(id)
		.bind(status)
		.execute(db)
		.await
		.unwrap();
}

/// Gives deployment `id` a failure message.
pub async fn set_deployment_error(db: &PgPool, id: i64, message: &str) {
	sqlx::query("UPDATE deployments SET error_message = $2 WHERE id = $1")
		.bind(id)
		.bind(message)
		.execute(db)
		.await
		.unwrap();
}

/// The image tag of deployment `id`.
pub async fn deployment_image(db: &PgPool, id: i64) -> Option<String> {
	sqlx::query_scalar("SELECT image_tag FROM deployments WHERE id = $1")
		.bind(id)
		.fetch_one(db)
		.await
		.unwrap()
}

/// The id of the newest deployment of any application.
pub async fn newest_deployment(db: &PgPool) -> i64 {
	sqlx::query_scalar("SELECT MAX(id) FROM deployments")
		.fetch_one(db)
		.await
		.unwrap()
}

/// The id of the job that deploys deployment `deployment`.
pub async fn deploy_job_id(db: &PgPool, deployment: i64) -> i64 {
	sqlx::query_scalar("SELECT id FROM jobs WHERE target_id = $1")
		.bind(deployment)
		.fetch_one(db)
		.await
		.unwrap()
}

/// The id of the only row in `table`.
pub async fn only_id(db: &PgPool, table: &str) -> i64 {
	sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT id FROM {table}")))
		.fetch_one(db)
		.await
		.unwrap()
}

/// The id of the env var named `key`.
pub async fn env_var_id(db: &PgPool, key: &str) -> i64 {
	sqlx::query_scalar("SELECT id FROM env_vars WHERE key = $1")
		.bind(key)
		.fetch_one(db)
		.await
		.unwrap()
}

/// The stored (encrypted) value of the env var named `key`.
pub async fn env_var_ciphertext(db: &PgPool, key: &str) -> Vec<u8> {
	sqlx::query_scalar("SELECT value FROM env_vars WHERE key = $1")
		.bind(key)
		.fetch_one(db)
		.await
		.unwrap()
}

/// Takes `action` on `resource` away from `role`, to test each permission alone.
pub async fn revoke_permission(db: &PgPool, role: i64, action: &str, resource: &str) {
	sqlx::query(
		"DELETE FROM role_permissions WHERE role_id = $1 AND permission_id =
			(SELECT id FROM permissions WHERE action = $2 AND resource = $3)",
	)
	.bind(role)
	.bind(action)
	.bind(resource)
	.execute(db)
	.await
	.unwrap();
}

/// Renames every application, e.g. to a hostile name.
pub async fn rename_applications(db: &PgPool, name: &str) {
	sqlx::query("UPDATE applications SET name = $1")
		.bind(name)
		.execute(db)
		.await
		.unwrap();
}

/// The name of `team`.
pub async fn team_name(db: &PgPool, team: i64) -> String {
	sqlx::query_scalar("SELECT name FROM teams WHERE id = $1")
		.bind(team)
		.fetch_one(db)
		.await
		.unwrap()
}

/// Adds `user` to `team` with a new role, `role`, that may read projects and nothing else.
pub async fn join_as_project_reader(db: &PgPool, team: i64, user: i64, role: i64) {
	team_role(db, role, team, "viewer").await;
	sqlx::query(
		"INSERT INTO role_permissions (role_id, permission_id)
		 SELECT $1, id FROM permissions WHERE action = 'read' AND resource = 'project'",
	)
	.bind(role)
	.execute(db)
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO team_members (id, team_id, user_id, role_id) VALUES ($1 + 1, $2, $3, $1)",
	)
	.bind(role)
	.bind(team)
	.bind(user)
	.execute(db)
	.await
	.unwrap();
}
