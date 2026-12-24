//! podkit's control plane: auth, team/project/application management, and
//! the durable job queue that drives each server's `podkit-agent`.

use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crypto::age::SecretBox;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use podkit_core::agents::AgentPool;
use podkit_core::config::ServerConfig;
use podkit_core::error::{AppResult, ServerError};
use podkit_core::jobs::worker::{self, Jobs};
use podkit_core::logs::LogHub;
use podkit_core::state::{self, AppState, Config, Smtp, check_acme_overrides};
use podkit_core::{
	auth, auto_update, autodeploy, backups, client_ip, db, maintenance, mcp_servers, metrics, net,
	registries, sandboxes, servers, ssh_keys, templates, volume_backups,
};

use podkit_ui::routes;

mod malloc;

/// Worker threads of the async runtime: one per core up to four. The server is
/// I/O-bound (Postgres, the agents' sockets, HTTP), so more only cost stacks and
/// allocator arenas; `TOKIO_WORKER_THREADS` still overrides it.
fn worker_threads() -> usize {
	std::thread::available_parallelism().map_or(2, |n| n.get().min(4))
}

fn main() -> AppResult<()> {
	if matches!(std::env::args().nth(1).as_deref(), Some("--version" | "-V")) {
		println!("podkit {}", env!("CARGO_PKG_VERSION"));
		return Ok(());
	}
	// The compose reader is this binary started again. It sets its own limits and must
	// stay one thread, so it runs before the allocator tuning and the async runtime exist.
	if let Some(code) = podkit_core::stacks::compose::contain::worker_cli() {
		std::process::exit(code);
	}
	if let Some(code) = podkit_core::control_plane_backup::restore::cli() {
		std::process::exit(code);
	}
	if let Some(code) = podkit_core::keygen::cli() {
		std::process::exit(code);
	}
	malloc::tune();
	let mut runtime = tokio::runtime::Builder::new_multi_thread();
	runtime.enable_all();
	if std::env::var_os("TOKIO_WORKER_THREADS").is_none() {
		runtime.worker_threads(worker_threads());
	}
	runtime.build()?.block_on(run())
}

#[allow(clippy::too_many_lines, reason = "start-up reads best straight down")]
async fn run() -> AppResult<()> {
	if let Some(code) = templates::catalog::check_cli() {
		std::process::exit(code);
	}
	#[cfg(debug_assertions)]
	dotenvy::dotenv().ok(); // I wasn’t really sure whether we should use dotenv_override() or not

	better_tracing::fmt().init();
	if !outbound::install_ring_provider() {
		warn!("a rustls crypto provider was already installed");
	}

	#[cfg(feature = "config_file")]
	ServerConfig::create_if_missing()?;

	let config = ServerConfig::load()?;
	info!(version = env!("CARGO_PKG_VERSION"), "podkit starting");
	podkit_core::stacks::compose::contain::install(
		podkit_core::stacks::compose::contain::own_executable(),
		podkit_core::stacks::compose::contain::Limits::default(),
	);

	let secrets = Arc::new(
		SecretBox::from_identity_str(&config.age_secret_key)
			.map_err(|e| ServerError::InvalidSecretKey(e.to_string()))?,
	);

	if let Some(code) = podkit_core::secret_rotation::cli(&config.database_url, &secrets).await {
		std::process::exit(code);
	}

	let runtime_config = resolve_config(&config)?;
	let log_dir = runtime_config.data_dir.join("logs").join("jobs");
	std::fs::DirBuilder::new()
		.recursive(true)
		.mode(0o700)
		.create(&log_dir)?;

	templates::catalog::open(&runtime_config.data_dir);
	let addr = format!("{}:{}", config.host, config.port);
	let db = db::connect(&config.database_url).await?;
	db::migrate(&db)
		.await
		.map_err(|e| ServerError::Sqlx(e.into()))?;

	let setup = arm_setup_token(&db, &runtime_config, &config).await?;

	let shutdown = CancellationToken::new();
	let state = AppState {
		outbound: outbound_policy(&db, &runtime_config, &config).await?,
		db,
		secrets,
		agents: Arc::new(AgentPool::new(runtime_config.local_agent_socket.clone())),
		jobs: Arc::new(Jobs::new()),
		logs: Arc::new(LogHub::new(log_dir)),
		http: state::Http::default(),
		setup: Arc::new(setup),
		shutdown: shutdown.clone(),
		access_recheck: podkit_core::auth::access::RECHECK,
		config: Arc::new(runtime_config),
		#[cfg(feature = "cloud")]
		billing: podkit_core::billing::Billing::cloud(),
	};

	// Keys the 0041 migration moved into the vault have no public key yet; only this process
	// can decrypt them to derive it.
	match ssh_keys::service::derive_missing(&state).await {
		Ok(0) => {}
		Ok(n) => info!("derived the public key of {n} vault key(s)"),
		Err(e) => warn!("failed to derive vault public keys: {e}"),
	}

	worker::recover(&state).await?;
	// Pushes that were waiting for their checks or a freeze when podkit stopped.
	autodeploy::engine::wake(&state);
	match registries::service::backfill(&state).await {
		Ok(0) => {}
		Ok(moved) => info!(
			moved,
			"moved applications' registry logins to saved registries"
		),
		Err(e) => warn!("failed to move registry logins to saved registries: {e}"),
	}
	if let Err(e) = servers::bootstrap::enqueue_outdated(&state).await {
		warn!("failed to enqueue agent upgrades: {e}");
	}

	let dispatcher = tokio::spawn(worker::run_dispatcher(state.clone(), shutdown.clone()));
	tokio::spawn(worker::run_keeper(state.clone()));
	tokio::spawn(servers::sync::run(state.clone(), shutdown.clone()));
	tokio::spawn(sandboxes::sweeper::run(state.clone(), shutdown.clone()));
	tokio::spawn(metrics::sampler::run(
		state.clone(),
		std::time::Duration::from_secs(
			u64::try_from(config.metrics_interval_secs.max(5)).unwrap_or(30),
		),
		shutdown.clone(),
	));
	tokio::spawn(backups::schedule::run(state.clone(), shutdown.clone()));
	tokio::spawn(auto_update::engine::run(state.clone(), shutdown.clone()));
	tokio::spawn(volume_backups::schedule::run(
		state.clone(),
		shutdown.clone(),
	));
	maintenance::spawn(state.clone());
	podkit_core::secret_providers::drift::spawn(state.clone());
	tokio::spawn(signal_shutdown(shutdown.clone()));

	mcp_servers::seal_legacy(&state.db, &state.secrets).await?;
	client_ip::set_trusted(
		client_ip::TrustedProxies::parse(config.trusted_proxies.as_deref().unwrap_or(""))
			.map_err(|e| ServerError::Validation(format!("TRUSTED_PROXIES: {e}")))?,
	);
	let app = routes(state.clone()).await?;
	let listener = TcpListener::bind(&addr).await?;

	info!("started http server on http://{addr}");
	axum::serve(
		listener,
		app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
	)
	.with_graceful_shutdown(shutdown.clone().cancelled_owned())
	.await?;

	if let Err(e) = dispatcher.await {
		warn!("job dispatcher panicked: {e}");
	}
	state.jobs.tracker.close();
	if tokio::time::timeout(Duration::from_secs(30), state.jobs.tracker.wait())
		.await
		.is_err()
	{
		warn!("jobs still running after 30s; exiting anyway");
	}

	Ok(())
}

/// The first-run setup token (`auth::setup`): armed while no account exists, on any policy
/// that lets somebody sign up. A generated token is printed here, once, and nowhere else.
async fn arm_setup_token(
	db: &sqlx::PgPool,
	runtime: &state::Config,
	config: &ServerConfig,
) -> AppResult<auth::setup::SetupToken> {
	let configured = config.setup_token.as_deref();
	if runtime.registration == state::Registration::Closed || auth::users::any(db).await? {
		if configured.is_some_and(|t| !t.trim().is_empty()) {
			info!(
				"SETUP_TOKEN is ignored: the first-run setup is over (or registration is closed)"
			);
		}
		return Ok(auth::setup::SetupToken::spent());
	}
	let (setup, armed) = auth::setup::SetupToken::arm(configured)?;
	if config
		.trusted_proxies
		.as_deref()
		.is_none_or(|p| p.trim().is_empty())
	{
		warn!(
			"TRUSTED_PROXIES is empty: wrong setup tokens are throttled per client address, and behind a reverse proxy every client is the proxy's address, so a stranger's guesses can make you wait too. Set TRUSTED_PROXIES to the proxy's address if there is one"
		);
	}
	let url = auth::setup::register_url(runtime.public_url.as_deref(), &config.host, config.port);
	match armed {
		auth::setup::Armed::Generated(token) => warn!(
			"no account exists yet. Create the administrator account at {url} with this one-time setup token: {token}  (a new one is made at every start until then)"
		),
		auth::setup::Armed::Configured => warn!(
			"no account exists yet. Create the administrator account at {url} with the setup token from SETUP_TOKEN"
		),
	}
	Ok(setup)
}

/// The policy for requests to addresses people type, from the setting and the listen address.
async fn outbound_policy(
	db: &sqlx::PgPool,
	runtime: &state::Config,
	config: &ServerConfig,
) -> AppResult<outbound::Outbound> {
	let policy = net::outbound::resolve(db, runtime.registration, runtime.outbound_private).await?;
	info!(
		allow_private = policy.allow_private,
		source = ?policy.source,
		"outbound requests to private addresses"
	);
	net::outbound::build(
		policy.allow_private,
		&config.host,
		u16::try_from(config.port).unwrap_or(8080),
		&[],
	)
	.map_err(|_| ServerError::Internal)
}

/// `DEPLOY_DEADLINE_MINUTES`, checked against the accepted range.
fn deploy_deadline(minutes: i32) -> AppResult<Duration> {
	u32::try_from(minutes)
		.ok()
		.filter(|m| worker::DEPLOY_DEADLINE_MINUTES.contains(m))
		.map(|m| Duration::from_mins(u64::from(m)))
		.ok_or_else(|| {
			ServerError::Validation(format!(
				"invalid DEPLOY_DEADLINE_MINUTES {minutes}; use {} to {}",
				worker::DEPLOY_DEADLINE_MINUTES.start(),
				worker::DEPLOY_DEADLINE_MINUTES.end()
			))
		})
}

fn resolve_config(config: &ServerConfig) -> AppResult<Config> {
	let home = || dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"));
	let data_dir = config.data_dir.as_ref().map_or_else(
		|| {
			dirs::data_dir()
				.unwrap_or_else(|| home().join(".local/share"))
				.join("podkit")
		},
		PathBuf::from,
	);
	let local_agent_socket = config
		.local_agent_socket
		.as_ref()
		.map_or_else(|| home().join(".podkit").join("agent.sock"), PathBuf::from);
	let agent_binaries_dir = match &config.agent_binaries_dir {
		Some(dir) => PathBuf::from(dir),
		None => std::env::current_exe()?
			.parent()
			.map(PathBuf::from)
			.unwrap_or_default(),
	};
	let registration = config
		.registration
		.parse()
		.map_err(ServerError::Validation)?;
	let team_creation = config
		.team_creation
		.parse()
		.map_err(ServerError::Validation)?;
	let ingress_proxy = config
		.ingress_proxy
		.parse()
		.map_err(ServerError::Validation)?;
	check_acme_overrides(
		config.acme_email.as_deref(),
		config.acme_directory_url.as_deref(),
		config.acme_ca_file.as_deref(),
	)
	.map_err(ServerError::Validation)?;
	let public_url = config
		.public_url
		.as_deref()
		.map(|u| u.trim().trim_end_matches('/').to_owned())
		.filter(|u| !u.is_empty());
	Ok(Config {
		registration,
		team_creation,
		ingress_proxy,
		acme_directory: config.acme_directory_url.clone(),
		acme_ca_file: config.acme_ca_file.clone(),
		outbound_private: config
			.outbound_private
			.as_deref()
			.filter(|v| !v.trim().is_empty())
			.map(net::outbound::parse)
			.transpose()
			.map_err(ServerError::Validation)?,
		deploy_deadline: deploy_deadline(config.deploy_deadline_minutes)?,
		ingress_port: u16::try_from(config.ingress_port).unwrap_or(80),
		https_port: u16::try_from(config.https_port).unwrap_or(443),
		acme_email: config.acme_email.clone(),
		data_dir,
		local_agent_socket,
		agent_binaries_dir,
		hf_endpoint: config
			.hf_endpoint
			.as_deref()
			.map_or("https://huggingface.co", |e| e.trim_end_matches('/'))
			.to_owned(),
		cloudflare_api: "https://api.cloudflare.com/client/v4".to_owned(),
		template_catalog_url: config
			.template_catalog_url
			.clone()
			.unwrap_or_else(|| "https://podoes.github.io/podkit-templates".to_owned()),
		model_ready_timeout: None,
		model_ready_interval: Duration::from_secs(3),
		smtp: Smtp::resolve(
			config.smtp_host.as_deref(),
			config.smtp_port,
			&config.smtp_security,
			config.smtp_username.as_deref(),
			config.smtp_password.as_deref(),
			config.smtp_from.as_deref(),
			public_url.as_deref(),
		)
		.map_err(ServerError::Validation)?,
		public_url,
	})
}

async fn signal_shutdown(token: CancellationToken) {
	let ctrl_c = tokio::signal::ctrl_c();
	let mut term = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
		Ok(s) => s,
		Err(e) => {
			warn!("cannot listen for SIGTERM: {e}");
			let _ = ctrl_c.await;
			token.cancel();
			return;
		}
	};
	tokio::select! {
		_ = ctrl_c => {}
		_ = term.recv() => {}
	}
	info!("shutting down");
	token.cancel();
}
