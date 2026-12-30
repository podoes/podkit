//! Server use cases shared by the JSON API and the web UI: authorize, then
//! scope, then validate, then touch the database or the job queue.

use sqlx::PgPool;

use super::Server;
use crate::agents::FleetError;
use crate::agents::{AgentClient, Claim};
use crate::audit::{self, Diff, Target};
use crate::auth::permission::{Action, Resource, authorize};
use crate::error::{AppResult, ServerError};
use crate::ids::{ServerId, TeamId, UserId};
use crate::jobs::{self, Job, JobKind, LockKey};
use crate::ssh_keys::{self, service::KeyChoice};
use crate::state::AppState;
use crate::{scope, validate};

// `%t` is a systemd specifier: `/run` in system units (root), `$XDG_RUNTIME_DIR` in user
// units. One default so the rendered unit points at the right podman socket in both modes.
pub const DEFAULT_PODMAN_SOCKET_PATH: &str = "%t/podman/podman.sock";

pub const DEFAULT_SSH_PORT: i32 = 22;

const MAX_NAME_LEN: usize = 60;

/// What it takes to register a remote server. A pasted key is plaintext here and
/// goes into the vault encrypted; nothing reads it back out.
pub struct NewServer {
	pub name: String,
	pub hostname: String,
	pub ssh_port: i32,
	pub ssh_user: String,
	/// The vault key to log in with, or a new one.
	pub key: KeyChoice,
	pub podman_socket_path: String,
}

/// A server and its newest bootstrap job, for the detail page.
#[derive(Debug, Clone)]
pub struct ServerDetail {
	pub server: Server,
	pub bootstrap: Option<Job>,
}

/// Queues the job that installs (or refreshes) the agent on `server`.
async fn enqueue_bootstrap(s: &AppState, server: &Server) -> AppResult<()> {
	jobs::enqueue(
		s,
		JobKind::ServerBootstrap,
		server.id,
		server.id.0,
		LockKey::Server(server.id),
	)
	.await?;
	Ok(())
}

/// Registers a remote server and queues its bootstrap; needs `create server`.
/// The team's local server is provisioned with the team and cannot be created
/// here. The server is stored `pending` until the bootstrap job finishes.
pub async fn create(s: &AppState, user: UserId, team: TeamId, new: NewServer) -> AppResult<Server> {
	authorize(&s.db, user, team, Action::Create, Resource::Server).await?;

	let name = new.name.trim().to_owned();
	validate::text("Name", &name, MAX_NAME_LEN)?;
	if !validate::server_host(&new.hostname) {
		return Err(ServerError::Validation("invalid hostname".to_string()));
	}
	if !(1..=65535).contains(&new.ssh_port) {
		return Err(ServerError::Validation(
			"SSH port must be between 1 and 65535.".to_string(),
		));
	}
	// The control plane connects to this address over ssh: the same policy as every address a
	// person types (docs/outbound.md).
	s.outbound
		.resolve(&new.hostname, u16::try_from(new.ssh_port).unwrap_or(22))
		.await
		.map_err(|_| crate::net::outbound::refused())?;
	if !validate::ssh_user(&new.ssh_user) {
		return Err(ServerError::Validation("invalid ssh_user".to_string()));
	}
	if !(validate::abs_path(&new.podman_socket_path)
		|| new.podman_socket_path == DEFAULT_PODMAN_SOCKET_PATH)
	{
		return Err(ServerError::Validation(
			"invalid podman_socket_path".to_string(),
		));
	}
	if matches!(&new.key, KeyChoice::Import(text) if text.trim().is_empty()) {
		return Err(ServerError::Validation(
			"Pick an SSH key, or paste one to import.".to_string(),
		));
	}

	let key = ssh_keys::service::resolve(s, user, team, new.key, &format!("Server {name}")).await?;
	let server = Server::new_remote(
		team,
		name,
		new.hostname,
		new.ssh_port,
		new.ssh_user,
		key.id,
		new.podman_socket_path,
	);

	if let Err(e) = super::insert(&s.db, &server).await {
		ssh_keys::service::discard(s, team, key).await;
		return Err(e.into());
	}
	enqueue_bootstrap(s, &server).await?;
	audit::log(
		&s.db,
		user,
		team,
		"server.create",
		Target::new("server", server.id).named(&server.name),
		Diff::new()
			.set("name", server.name.clone())
			.set("hostname", server.hostname.clone())
			.set("ssh_port", server.ssh_port)
			.set("ssh_user", server.ssh_user.clone())
			.set("ssh_key_id", key.id.0)
			.set("ssh_key_created", key.created),
	)
	.await;
	Ok(server)
}

/// Lists a team's servers; needs `read server`.
pub async fn list(db: &PgPool, user: UserId, team: TeamId) -> AppResult<Vec<Server>> {
	authorize(db, user, team, Action::Read, Resource::Server).await?;
	Ok(super::list_by_team(db, team).await?)
}

/// One server and its newest bootstrap job; needs `read server`. A server of
/// another team is `ServerNotFound`.
pub async fn get(db: &PgPool, user: UserId, team: TeamId, id: ServerId) -> AppResult<ServerDetail> {
	authorize(db, user, team, Action::Read, Resource::Server).await?;
	let server = scope::server(db, team, id).await?;
	let bootstrap = jobs::latest_for(db, JobKind::ServerBootstrap, server.id.0).await?;
	Ok(ServerDetail { server, bootstrap })
}

/// Re-runs the bootstrap job: reinstalls the agent and refreshes the unit
/// file. With `reset_host_key` the pinned host key is forgotten first and
/// scanned again. Needs `update server`; the local server's agent is run by
/// the operator, never by podkit.
pub async fn bootstrap(
	s: &AppState,
	user: UserId,
	team: TeamId,
	id: ServerId,
	reset_host_key: bool,
) -> AppResult<Server> {
	authorize(&s.db, user, team, Action::Update, Resource::Server).await?;
	let mut server = scope::server(&s.db, team, id).await?;

	if server.is_local {
		return Err(ServerError::Validation(
			"local server agent is managed by the operator".to_string(),
		));
	}

	if reset_host_key {
		super::set_host_key(&s.db, server.id, None).await?;
		server.host_key = None;
	}
	enqueue_bootstrap(s, &server).await?;
	audit::log(
		&s.db,
		user,
		team,
		"server.bootstrap",
		Target::new("server", server.id).named(&server.name),
		Diff::new().set("reset_host_key", reset_host_key),
	)
	.await;
	Ok(server)
}

/// What a proxy choice did to the running server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxySwitch {
	/// No proxy runs there now (or the server is not active): the next routed deploy starts the choice.
	NextDeploy,
	/// The running proxy was replaced.
	Switched,
	/// The agent did not finish; the choice is stored and the status sync finishes the switch.
	Switching,
}

/// Chooses the reverse proxy a server runs; `None` follows the instance default
/// (`INGRESS_PROXY`). An active server that already runs a proxy switches at once, replacing
/// it (routing comes from container labels both proxies read); any other server picks it up
/// when its first routed deploy starts one. Needs `update server`.
///
/// The switch runs on its own task and ends even when the caller goes away: the caller may be
/// a dashboard served by the proxy being replaced, and its connection resets when the old proxy
/// is removed. A switch that does not end (the control plane stops, the agent fails) leaves the
/// server marked, and the status sync finishes it ([`reconcile_proxy`]). One switch runs per
/// agent at a time; another one meanwhile is a `Conflict`.
pub async fn set_ingress_proxy(
	s: &AppState,
	user: UserId,
	team: TeamId,
	id: ServerId,
	proxy: Option<proto::Proxy>,
) -> AppResult<ProxySwitch> {
	authorize(&s.db, user, team, Action::Update, Resource::Server).await?;
	let server = scope::server(&s.db, team, id).await?;
	if proxy.unwrap_or(s.config.ingress_proxy) == proto::Proxy::Podgate
		&& crate::cloudflare::tunnel_of(&s.db, server.id)
			.await?
			.is_some()
	{
		return Err(ServerError::Validation(
			"Turn off the Cloudflare Tunnel before switching this server to podgate.".to_owned(),
		));
	}
	if proxy.unwrap_or(s.config.ingress_proxy) == proto::Proxy::Traefik
		&& crate::sleep::any_on_server(&s.db, server.id).await?
	{
		return Err(ServerError::Validation(
			"Turn off sleeping when idle on this server's applications before switching it to Traefik."
				.to_owned(),
		));
	}
	if proxy.unwrap_or(s.config.ingress_proxy) == proto::Proxy::Traefik
		&& crate::canary::any_on_server(&s.db, server.id).await?
	{
		return Err(ServerError::Validation(
			"Turn off canary rollouts on this server's applications before switching it to Traefik."
				.to_owned(),
		));
	}
	let claim = Claim::new(s, |a| &a.switching, &server).ok_or_else(|| {
		ServerError::Conflict(
			"A proxy switch is already running on this host. Servers that share a host share its proxy."
				.to_owned(),
		)
	})?;
	let s = s.clone();
	// Awaited here, but not owned here: dropping this future leaves the task running.
	tokio::spawn(async move { switch(&s, user, team, server, proxy, claim).await })
		.await
		.map_err(|e| {
			tracing::error!("the proxy switch task failed: {e}");
			ServerError::Internal
		})?
}

/// The body of [`set_ingress_proxy`]; `_claim` keeps the sync from finishing the same work.
async fn switch(
	s: &AppState,
	user: UserId,
	team: TeamId,
	mut server: Server,
	proxy: Option<proto::Proxy>,
	_claim: Claim,
) -> AppResult<ProxySwitch> {
	// An earlier switch that did not end still has to.
	let unfinished = super::proxy_pending(&s.db, server.id).await?;
	let mut no_agent = None;
	let client = if server.status == super::ServerStatus::Active {
		match s.agents.client(s, &server).await {
			Ok(client) => Some(client),
			Err(e) => {
				tracing::warn!(server = %server.id, "switching the reverse proxy: no agent: {e}");
				no_agent = Some(format!("the agent cannot be reached: {e}"));
				None
			}
		}
	} else {
		None
	};
	let running = match &client {
		Some(client) => proxy_present(client).await.unwrap_or_else(|e| {
			tracing::warn!(server = %server.id, "switching the reverse proxy: cannot list containers: {e}");
			false
		}),
		None => false,
	};
	let pending = unfinished || running;
	super::set_ingress_proxy(&s.db, server.id, proxy, pending).await?;
	server.ingress_proxy = proxy.map(|p| p.as_str().to_owned());
	audit::log(
		&s.db,
		user,
		team,
		"server.ingress_proxy",
		Target::new("server", server.id).named(&server.name),
		Diff::new().set(
			"ingress_proxy",
			proxy.map_or("default", proto::Proxy::as_str),
		),
	)
	.await;
	if !pending {
		return Ok(ProxySwitch::NextDeploy);
	}
	let Some(client) = client else {
		if let Some(why) = no_agent {
			note_proxy_failure(s, &server, &why).await;
		}
		return Ok(ProxySwitch::Switching);
	};
	if attached_switch(&client.health().await) {
		tracing::warn!(
			server = %server.id, agent = ?server.agent_version,
			"this agent stops a proxy switch when the control plane's connection to it drops; \
			 the status sync finishes an interrupted one. Upgrade the agent to get detached switches"
		);
	}
	Ok(if converge(s, &server, &client, false).await {
		ProxySwitch::Switched
	} else {
		ProxySwitch::Switching
	})
}

/// Whether `health` is from an agent that stops a proxy switch when its caller goes away. A
/// health call that failed says nothing about the agent's features.
pub(super) fn attached_switch(health: &Result<proto::Health, FleetError>) -> bool {
	health.as_ref().is_ok_and(|h| {
		!h.features
			.iter()
			.any(|f| f == proto::FEATURE_DETACHED_PROXY_SWITCH)
	})
}

async fn proxy_present(client: &AgentClient) -> AppResult<bool> {
	let containers: Vec<proto::ContainerInfo> = client
		.json(axum::http::Method::GET, "/v1/containers", None::<&()>)
		.await?;
	Ok(containers
		.iter()
		.any(|c| c.name == proto::TRAEFIK_CONTAINER || c.name == proto::PODGATE_CONTAINER))
}

/// Has the agent set up the proxy the server's row names, then lifts the mark of an unfinished
/// switch. Safe to repeat: the agent leaves a proxy that already has the wanted configuration alone.
/// `sweep` is the status sync: it does not queue behind a setup the agent is still running (one
/// whose caller gave up), it asks again at the next check.
async fn converge(s: &AppState, server: &Server, client: &AgentClient, sweep: bool) -> bool {
	let call = if sweep {
		crate::agents::IngressCall::Sweep
	} else {
		crate::agents::IngressCall::Switch
	};
	let done: AppResult<()> = async {
		client
			.ensure_ingress(&crate::dns_providers::ingress_for(s, server).await?, call)
			.await?;
		super::clear_proxy_pending(&s.db, server.id).await?;
		Ok(())
	}
	.await;
	match &done {
		Err(ServerError::Conflict(busy)) if sweep && busy == proto::INGRESS_SETUP_BUSY => {
			tracing::debug!(server = %server.id, "the proxy setup is still running; asking again at the next check");
		}
		Err(e) => {
			tracing::warn!(server = %server.id, "switching the reverse proxy failed: {e}");
			note_proxy_failure(s, server, &e.to_string()).await;
		}
		Ok(()) => {}
	}
	done.is_ok()
}

/// Keeps why the switch did not end, for the server's page and the API, and in the audit log.
/// The status sync stops after [`super::MAX_PROXY_FAILURES`] of them.
async fn note_proxy_failure(s: &AppState, server: &Server, why: &str) {
	if let Err(e) = super::record_proxy_failure(&s.db, server.id, why).await {
		tracing::warn!(server = %server.id, "cannot record why the proxy switch failed: {e}");
		return;
	}
	audit::record(
		&s.db,
		&audit::system(server.team_id),
		"server.ingress_proxy_failed",
		Target::new("server", server.id).named(&server.name),
		Diff::new().set("error", why.chars().take(500).collect::<String>()),
	)
	.await;
}

/// Part of the status sync: sets the proxy up again on a server whose switch did not end, on its own
/// task, unless a switch is working on that agent now. Costs one query for every other server.
/// The handle is for tests.
pub(crate) async fn reconcile_proxy(
	s: &AppState,
	server: &Server,
	client: &AgentClient,
) -> Option<tokio::task::JoinHandle<bool>> {
	let claim = Claim::new(s, |a| &a.switching, server)?;
	let server = match super::proxy_switch(&s.db, server.id).await {
		Ok(None) => return None,
		// Shown on the server's page with the reason, until a new choice tries again.
		Ok(Some(state)) if state.gave_up() => return None,
		// The row the sync listed may predate the switch that is being finished.
		Ok(Some(_)) => match super::find(&s.db, server.id).await {
			Ok(Some(server)) => server,
			Ok(None) => return None,
			Err(e) => {
				tracing::warn!(server = %server.id, "cannot read a server with an unfinished proxy switch: {e}");
				return None;
			}
		},
		Err(e) => {
			tracing::warn!(server = %server.id, "cannot check for an unfinished proxy switch: {e}");
			return None;
		}
	};
	let (s, client) = (s.clone(), client.clone());
	Some(tokio::spawn(async move {
		let _claim = claim;
		converge(&s, &server, &client, true).await
	}))
}

/// The address the local server is reached at from outside, as a person typed it.
fn parse_local_address(raw: &str) -> Result<std::net::Ipv4Addr, String> {
	let ip: std::net::Ipv4Addr = raw.parse().map_err(|_| {
		"An address is an IPv4 address such as 203.0.113.7 (the generated names use sslip.io, which is IPv4)."
			.to_owned()
	})?;
	if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() || ip.is_broadcast() {
		return Err(format!(
			"{ip} is not an address anything outside this machine can reach it at."
		));
	}
	Ok(ip)
}

/// Sets the address the local server is reached at from outside, which the generated
/// `<app>.<address>.sslip.io` names, the DNS help and a database's public URL use. Empty puts
/// back `localhost`, and the generated names then point at loopback. Only the local server has
/// one to set: a remote server's address is its hostname. Needs `update server`.
///
/// # Errors
/// `Forbidden`; `Validation` for a server that is not local or an address that is not one.
pub async fn set_local_address(
	s: &AppState,
	user: UserId,
	team: TeamId,
	id: ServerId,
	raw: &str,
) -> AppResult<Server> {
	authorize(&s.db, user, team, Action::Update, Resource::Server).await?;
	let server = scope::server(&s.db, team, id).await?;
	if !server.is_local {
		return Err(ServerError::Validation(
			"Only the local server has an address to set here; a remote server's address is its hostname."
				.to_owned(),
		));
	}
	let raw = raw.trim();
	let hostname = if raw.is_empty() {
		"localhost".to_owned()
	} else {
		parse_local_address(raw)
			.map_err(ServerError::Validation)?
			.to_string()
	};
	sqlx::query("UPDATE servers SET hostname = $2 WHERE id = $1 AND is_local")
		.bind(server.id)
		.bind(&hostname)
		.execute(&s.db)
		.await?;
	if hostname != server.hostname {
		audit::log(
			&s.db,
			user,
			team,
			"server.address",
			Target::new("server", server.id).named(&server.name),
			Diff::new()
				.set("from", server.hostname.clone())
				.set("to", hostname.clone()),
		)
		.await;
	}
	Ok(Server { hostname, ..server })
}

/// Sets the address other servers reach this one at (`private_address`, empty clears it) and
/// how long it may stay silent before it counts as down (`grace_s`). A value left `None` is
/// kept. Needs `update server`. Two servers of a team cannot share an address.
pub async fn set_availability(
	s: &AppState,
	user: UserId,
	team: TeamId,
	id: ServerId,
	private_address: Option<&str>,
	grace_s: Option<i32>,
) -> AppResult<super::health::Availability> {
	use super::health;
	authorize(&s.db, user, team, Action::Update, Resource::Server).await?;
	let server = scope::server(&s.db, team, id).await?;
	let before = health::get(&s.db, server.id)
		.await?
		.ok_or(ServerError::ServerNotFound)?;
	let address = match private_address {
		Some(raw) => health::parse_private_address(raw).map_err(ServerError::Validation)?,
		None => before.private_address,
	};
	let grace = match grace_s {
		Some(seconds) => health::check_grace(seconds).map_err(ServerError::Validation)?,
		None => before.grace_s,
	};
	health::save_settings(&s.db, server.id, address, grace)
		.await
		.map_err(|e| {
			if crate::db::is_unique_violation(&e, "servers_team_private_address_key") {
				ServerError::Conflict(
					"Another server of this team already has that private address.".to_owned(),
				)
			} else {
				e.into()
			}
		})?;
	let text = |a: Option<std::net::IpAddr>| a.map_or_else(|| "none".to_owned(), |a| a.to_string());
	audit::log(
		&s.db,
		user,
		team,
		"server.availability",
		Target::new("server", server.id).named(&server.name),
		Diff::new()
			.changed(
				"private_address",
				text(before.private_address).as_str(),
				text(address).as_str(),
			)
			.changed("failover_grace_s", before.grace_s, grace),
	)
	.await;
	health::get(&s.db, server.id)
		.await?
		.ok_or(ServerError::ServerNotFound)
}

/// What a team keeps that names a server and would go with it: each is listed by what a
/// person called it, so that the refusal says what to remove first.
const ATTACHED: [(&str, &str); 8] = [
	(
		"sandboxes",
		"SELECT name::TEXT FROM sandboxes WHERE server_id = $1
		AND status IN ('creating', 'running') ORDER BY name",
	),
	(
		"volume sources",
		"SELECT name::TEXT FROM volume_sources WHERE server_id = $1 ORDER BY name",
	),
	(
		"standalone volumes",
		"SELECT label::TEXT FROM volumes WHERE server_id = $1 AND standalone ORDER BY label",
	),
	(
		"scheduled tasks",
		"SELECT name FROM cron_tasks WHERE server_id = $1 ORDER BY name",
	),
	(
		"metric alerts",
		"SELECT name FROM metric_alerts WHERE server_id = $1 ORDER BY name",
	),
	(
		"firewall rules",
		"SELECT proto || '/' || port::text || COALESCE(' from ' || source, '')
		FROM server_firewall_rules WHERE server_id = $1 ORDER BY port, proto",
	),
	(
		"Cloudflare tunnels",
		"SELECT tunnel_id FROM server_tunnels WHERE server_id = $1",
	),
	(
		"environment pools",
		"SELECT e.name FROM environment_servers es JOIN environments e ON e.id = es.environment_id
		WHERE es.server_id = $1 ORDER BY e.name",
	),
];

/// The team's own work and settings that still point at `server`, as a sentence per kind. The
/// foreign keys of these rows cascade, and a delete never takes a team's work with it.
async fn attached(
	conn: &mut sqlx::PgConnection,
	server: ServerId,
) -> Result<Vec<String>, sqlx::Error> {
	const SHOWN: usize = 5;
	let mut found = Vec::new();
	for (label, sql) in ATTACHED {
		let names: Vec<String> = sqlx::query_scalar(sql)
			.bind(server)
			.fetch_all(&mut *conn)
			.await?;
		if names.is_empty() {
			continue;
		}
		let more = names.len().saturating_sub(SHOWN);
		let mut list = names[..names.len() - more].join(", ");
		if more > 0 {
			list = format!("{list}, and {more} more");
		}
		found.push(format!("{label} ({list})"));
	}
	Ok(found)
}

/// Deletes a remote server; needs `delete server`. The team's local server
/// cannot be deleted, since that is the podkit host itself, and a server that
/// still runs applications or databases, or that scheduled tasks, metric alerts, firewall
/// rules or an environment's pool still name, is refused with what to remove first.
pub async fn remove(s: &AppState, user: UserId, team: TeamId, id: ServerId) -> AppResult<Server> {
	authorize(&s.db, user, team, Action::Delete, Resource::Server).await?;
	let server = scope::server(&s.db, team, id).await?;

	if server.is_local {
		return Err(ServerError::CannotDeleteLocalServer);
	}

	// Under the row's lock, so a task or alert made meanwhile waits and cannot be cascaded away.
	let mut tx = s.db.begin().await?;
	sqlx::query("SELECT id FROM servers WHERE id = $1 FOR UPDATE")
		.bind(server.id)
		.fetch_optional(&mut *tx)
		.await?;
	crate::firewall::hand_over(&mut tx, &[server.id]).await?;
	let named = attached(&mut tx, server.id).await?;
	if !named.is_empty() {
		return Err(ServerError::Conflict(format!(
			"This server is still named by {}. Remove or move them first.",
			named.join(", ")
		)));
	}
	// The scans in id order, before the cascade takes them in the order its plan scans them: a
	// scan that is merged into an earlier one holds the earlier one and then wants its own row.
	sqlx::query("SELECT id FROM image_scans WHERE server_id = $1 ORDER BY id FOR UPDATE")
		.bind(server.id)
		.fetch_all(&mut *tx)
		.await?;
	super::delete(&mut *tx, team, server.id)
		.await
		.map_err(|e| {
			if crate::db::is_reference_violation(&e) {
				ServerError::Conflict(
					"This server still runs applications, databases or storage buckets. Remove them first."
						.to_owned(),
				)
			} else {
				e.into()
			}
		})?;
	tx.commit().await?;
	s.agents.forget(server.id);
	audit::log(
		&s.db,
		user,
		team,
		"server.delete",
		Target::new("server", server.id).named(&server.name),
		Diff::new()
			.set("name", server.name.clone())
			.set("hostname", server.hostname.clone()),
	)
	.await;
	Ok(server)
}
