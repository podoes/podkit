//! Servers: podman hosts a team can deploy to. The local one is created with the team.

pub mod bootstrap;
pub mod hardware;
pub mod health;
pub mod host;
mod host_routes;
#[cfg(test)]
mod host_tests;
mod routes;
pub mod service;
pub mod sync;

pub use host_routes::router as host_router;
pub use routes::router;

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use sha2::{Digest, Sha256};

use crate::ids::{ServerId, SshKeyId, TeamId};

/// Connectivity state of a registered server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[sqlx(type_name = "varchar", rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
pub enum ServerStatus {
	/// Remote server registered, agent not yet installed.
	Pending,
	/// Agent reachable and ready to run containers.
	Active,
	/// Was active, most recent health check or bootstrap failed.
	Unreachable,
}

impl ServerStatus {
	/// Returns the lowercase string form used for storage and display.
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Pending => "pending",
			Self::Active => "active",
			Self::Unreachable => "unreachable",
		}
	}
}

/// A podman host a team can deploy containers to.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Server {
	pub id: ServerId,
	pub team_id: TeamId,
	pub name: String,
	/// Hostname or IP podkit connects to.
	pub hostname: String,
	/// SSH port, unused for the local server.
	pub ssh_port: i32,
	/// SSH username. `None` iff `is_local`.
	pub ssh_user: Option<String>,
	/// The vault key podkit logs in with. `None` iff `is_local`.
	pub ssh_key_id: Option<SshKeyId>,
	/// Path to the podman socket on the target host.
	pub podman_socket_path: String,
	/// True for the podkit host itself; false for SSH-reached hosts.
	pub is_local: bool,
	pub status: ServerStatus,
	/// Pinned `known_hosts` line(s), scanned by the first bootstrap.
	pub host_key: Option<String>,
	/// The agent's unix socket on the remote host. `None` until bootstrapped.
	pub agent_socket_path: Option<String>,
	/// Version the installed agent reported at the last bootstrap.
	pub agent_version: Option<String>,
	/// `uname -m` of the remote host, as found at the last bootstrap.
	pub arch: Option<String>,
	/// Why the server is not `active`, when known.
	pub status_message: Option<String>,
	/// The reverse proxy chosen for this server (`traefik` or `podgate`); `None` follows the
	/// instance default.
	pub ingress_proxy: Option<String>,
	/// Latest hardware snapshot from the agent.
	pub hardware: Option<sqlx::types::Json<proto::Hardware>>,
	/// When `hardware` was taken.
	pub hardware_at: Option<time::OffsetDateTime>,
}

impl Server {
	/// The proxy chosen for this server, if any; the column's check constraint keeps it valid.
	#[must_use]
	pub fn proxy_choice(&self) -> Option<proto::Proxy> {
		self.ingress_proxy.as_deref().and_then(|p| p.parse().ok())
	}
}

/// AMD GPUs below this are integrated parts that cannot run an engine.
const MIN_AMD_GPU_VRAM_MB: u64 = 2048;

/// The GPU vendors a container on this server can use, NVIDIA first: NVIDIA
/// needs a GPU and a `nvidia.com/gpu` CDI spec (`docs/spikes/gpu-cdi.md`), AMD
/// a discrete card. Empty before the first snapshot.
#[must_use]
pub fn gpu_vendors(server: &Server) -> Vec<proto::GpuVendor> {
	let Some(hardware) = server.hardware.as_ref().map(|h| &h.0) else {
		return Vec::new();
	};
	let mut vendors = Vec::new();
	if hardware.gpus.iter().any(|g| g.vendor == "nvidia")
		&& hardware.cdi.devices.iter().any(|k| k == "nvidia.com/gpu")
	{
		vendors.push(proto::GpuVendor::Nvidia);
	}
	if hardware
		.gpus
		.iter()
		.any(|g| g.vendor == "amd" && g.vram_mb >= MIN_AMD_GPU_VRAM_MB)
	{
		vendors.push(proto::GpuVendor::Amd);
	}
	vendors
}

/// Total VRAM, in MB, of the usable GPUs of `vendor`.
#[must_use]
pub fn vram_mb(server: &Server, vendor: proto::GpuVendor) -> u64 {
	let name = match vendor {
		proto::GpuVendor::Nvidia => "nvidia",
		proto::GpuVendor::Amd => "amd",
	};
	server.hardware.as_ref().map_or(0, |h| {
		h.gpus
			.iter()
			.filter(|g| {
				g.vendor == name
					&& (vendor == proto::GpuVendor::Nvidia || g.vram_mb >= MIN_AMD_GPU_VRAM_MB)
			})
			.map(|g| g.vram_mb)
			.sum()
	})
}

/// Why `vendor` cannot be used on this server, for an error message.
#[must_use]
pub fn gpu_problem(server: &Server, vendor: proto::GpuVendor) -> String {
	let Some(hardware) = server.hardware.as_ref().map(|h| &h.0) else {
		return format!("{} has not reported its hardware yet", server.name);
	};
	match vendor {
		proto::GpuVendor::Nvidia if hardware.gpus.iter().any(|g| g.vendor == "nvidia") => format!(
			"{} has an NVIDIA GPU but no CDI spec for it (install nvidia-container-toolkit and \
			generate one, see docs/spikes/gpu-cdi.md)",
			server.name
		),
		proto::GpuVendor::Nvidia => format!("{} has no NVIDIA GPU", server.name),
		proto::GpuVendor::Amd => format!("{} has no discrete AMD GPU", server.name),
	}
}

/// Whether the server's latest inventory shows a GPU a container can use.
/// `false` before the first snapshot.
#[must_use]
pub fn gpu_capable(server: &Server) -> bool {
	!gpu_vendors(server).is_empty()
}

impl Server {
	/// Builds a remote server pending its first bootstrap.
	#[allow(clippy::too_many_arguments)]
	pub fn new_remote(
		team_id: TeamId,
		name: String,
		hostname: String,
		ssh_port: i32,
		ssh_user: String,
		ssh_key_id: SshKeyId,
		podman_socket_path: String,
	) -> Self {
		Self {
			id: ServerId::generate(),
			team_id,
			name,
			hostname,
			ssh_port,
			ssh_user: Some(ssh_user),
			ssh_key_id: Some(ssh_key_id),
			podman_socket_path,
			is_local: false,
			status: ServerStatus::Pending,
			host_key: None,
			agent_socket_path: None,
			agent_version: None,
			arch: None,
			status_message: None,
			ingress_proxy: None,
			hardware: None,
			hardware_at: None,
		}
	}
}

/// Resolves the current user's default rootless podman socket path
/// (`$XDG_RUNTIME_DIR/podman/podman.sock`, falling back to
/// `/run/user/<uid>/podman/podman.sock`). Does not verify the socket exists.
pub fn local_podman_socket() -> String {
	match std::env::var("XDG_RUNTIME_DIR").ok() {
		Some(dir) => format!("{dir}/podman/podman.sock"),
		None => format!("/run/user/{}/podman/podman.sock", getuid()),
	}
}

fn getuid() -> u32 {
	unsafe extern "C" {
		fn getuid() -> u32;
	}
	unsafe { getuid() }
}

/// `SHA256:<unpadded base64>` of the pinned key blob, as `ssh-keygen -lf` prints
/// it. Prefers the `ssh-ed25519` line, else the first key line. `None` when no
/// line holds a decodable key.
pub fn host_key_fingerprint(host_key: &str) -> Option<String> {
	let lines = || {
		host_key
			.lines()
			.map(str::trim)
			.filter(|l| !l.is_empty() && !l.starts_with('#'))
	};
	let line = lines()
		.find(|l| l.split_whitespace().any(|t| t == "ssh-ed25519"))
		.or_else(|| lines().next())?;
	let mut tokens = line.split_whitespace();
	tokens.find(|t| t.starts_with("ssh-") || t.starts_with("ecdsa-") || t.starts_with("sk-"))?;
	let blob = STANDARD.decode(tokens.next()?).ok()?;
	Some(format!(
		"SHA256:{}",
		STANDARD_NO_PAD.encode(Sha256::digest(blob))
	))
}

pub async fn insert(db: impl sqlx::PgExecutor<'_>, server: &Server) -> Result<(), sqlx::Error> {
	sqlx::query!(
		r#"
			INSERT INTO servers
				(id, team_id, name, hostname, ssh_port, ssh_user, ssh_key_id, podman_socket_path, is_local, status)
			VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
		"#,
		server.id as ServerId,
		server.team_id as TeamId,
		server.name,
		server.hostname,
		server.ssh_port,
		server.ssh_user,
		server.ssh_key_id as Option<SshKeyId>,
		server.podman_socket_path,
		server.is_local,
		server.status.as_str()
	)
	.execute(db)
	.await?;
	Ok(())
}

/// The ingress settings for a deploy to server `id`: its own proxy, else the instance's.
pub async fn ingress_of(
	state: &crate::state::AppState,
	id: ServerId,
) -> Result<proto::Ingress, sqlx::Error> {
	Ok(match find(&state.db, id).await? {
		Some(server) => crate::dns_providers::ingress_for(state, &server).await?,
		None => state.config.ingress(),
	})
}

pub async fn find(
	db: impl sqlx::PgExecutor<'_>,
	id: ServerId,
) -> Result<Option<Server>, sqlx::Error> {
	sqlx::query_as!(
		Server,
		r#"
			SELECT id AS "id: ServerId", team_id AS "team_id: TeamId", name, hostname, ssh_port,
				ssh_user, ssh_key_id AS "ssh_key_id: SshKeyId", podman_socket_path, is_local,
				status AS "status: ServerStatus", host_key, agent_socket_path, agent_version,
				arch, status_message, ingress_proxy,
				hardware AS "hardware?: sqlx::types::Json<proto::Hardware>", hardware_at
			FROM servers
			WHERE id = $1
		"#,
		id as ServerId
	)
	.fetch_optional(db)
	.await
}

pub async fn list_by_team(
	db: impl sqlx::PgExecutor<'_>,
	team: TeamId,
) -> Result<Vec<Server>, sqlx::Error> {
	sqlx::query_as!(
		Server,
		r#"
			SELECT id AS "id: ServerId", team_id AS "team_id: TeamId", name, hostname, ssh_port,
				ssh_user, ssh_key_id AS "ssh_key_id: SshKeyId", podman_socket_path, is_local,
				status AS "status: ServerStatus", host_key, agent_socket_path, agent_version,
				arch, status_message, ingress_proxy,
				hardware AS "hardware?: sqlx::types::Json<proto::Hardware>", hardware_at
			FROM servers
			WHERE team_id = $1
		"#,
		team as TeamId
	)
	.fetch_all(db)
	.await
}

/// The servers the team may place new resources on: its own and the ones lent to it.
pub async fn list_placeable(
	db: impl sqlx::PgExecutor<'_>,
	team: TeamId,
) -> Result<Vec<Server>, sqlx::Error> {
	sqlx::query_as::<_, Server>(
		"SELECT id, team_id, name, hostname, ssh_port, ssh_user, ssh_key_id, podman_socket_path,
			is_local, status, host_key, agent_socket_path, agent_version, arch, status_message,
			ingress_proxy, hardware, hardware_at
		FROM servers
		WHERE team_id = $1
			OR EXISTS (SELECT 1 FROM server_grants g WHERE g.server_id = servers.id AND g.team_id = $1)
		ORDER BY team_id <> $1, name, id",
	)
	.bind(team)
	.fetch_all(db)
	.await
}

/// Servers the status sync checks: every active one plus all local ones.
pub async fn list_for_sync(db: impl sqlx::PgExecutor<'_>) -> Result<Vec<Server>, sqlx::Error> {
	sqlx::query_as!(
		Server,
		r#"
			SELECT id AS "id: ServerId", team_id AS "team_id: TeamId", name, hostname, ssh_port,
				ssh_user, ssh_key_id AS "ssh_key_id: SshKeyId", podman_socket_path, is_local,
				status AS "status: ServerStatus", host_key, agent_socket_path, agent_version,
				arch, status_message, ingress_proxy,
				hardware AS "hardware?: sqlx::types::Json<proto::Hardware>", hardware_at
			FROM servers
			WHERE status = 'active' OR is_local OR (status = 'unreachable' AND agent_version IS NOT NULL)
		"#
	)
	.fetch_all(db)
	.await
}

pub async fn set_host_key(
	db: impl sqlx::PgExecutor<'_>,
	id: ServerId,
	host_key: Option<&str>,
) -> Result<(), sqlx::Error> {
	sqlx::query!(
		"UPDATE servers SET host_key = $2 WHERE id = $1",
		id as ServerId,
		host_key
	)
	.execute(db)
	.await?;
	Ok(())
}

/// The ids of every server row of the host `id` is on, `id` included. The proxy, the wildcard
/// certificates and the applications' host names all belong to the host, not to a row: every
/// team has its own `local` row and they are all this machine; remote rows are one host when
/// they reach the same agent (same hostname, ssh port and agent socket, as [`AgentKey`]
/// decides). This is the one definition of that.
///
/// [`AgentKey`]: crate::agents::AgentKey
pub async fn host_ids(
	db: impl sqlx::PgExecutor<'_>,
	id: ServerId,
) -> Result<Vec<ServerId>, sqlx::Error> {
	let ids: Vec<i64> = sqlx::query_scalar(
		"SELECT t.id FROM servers t JOIN servers s ON s.id = $1
		WHERE t.id = s.id
			OR (s.is_local AND t.is_local)
			OR (NOT s.is_local AND NOT t.is_local AND lower(t.hostname) = lower(s.hostname)
				AND t.ssh_port = s.ssh_port
				AND t.agent_socket_path IS NOT DISTINCT FROM s.agent_socket_path)
		ORDER BY t.id",
	)
	.bind(id)
	.fetch_all(db)
	.await?;
	Ok(ids.into_iter().map(ServerId).collect())
}

/// Stores the proxy choice on every row of the host. `pending` marks a switch the agent has yet
/// to finish: see [`service::reconcile_proxy`].
pub async fn set_ingress_proxy(
	db: &sqlx::PgPool,
	id: ServerId,
	proxy: Option<proto::Proxy>,
	pending: bool,
) -> Result<(), sqlx::Error> {
	let hosts: Vec<i64> = host_ids(db, id).await?.into_iter().map(|h| h.0).collect();
	sqlx::query(
		"UPDATE servers SET ingress_proxy = $2, ingress_proxy_pending = $3,
			ingress_proxy_error = NULL, ingress_proxy_failed_at = NULL, ingress_proxy_failures = 0
		WHERE id = ANY($1)",
	)
	.bind(&hosts)
	.bind(proxy.map(proto::Proxy::as_str))
	.bind(pending)
	.execute(db)
	.await?;
	Ok(())
}

/// Attempts in a row to finish a proxy switch after which the status sync stops trying: the call
/// itself and then a check every 30 seconds, about five minutes, which an agent that restarts or
/// is being upgraded gets back within. A new choice, or a switch from the dashboard or the API,
/// starts the count again.
pub const MAX_PROXY_FAILURES: i32 = 10;

/// A proxy switch that has not ended, and why the last attempt to end it failed.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ProxySwitchState {
	/// What the agent or the control plane said; `None` before any attempt failed.
	pub error: Option<String>,
	pub failed_at: Option<time::OffsetDateTime>,
	/// Failed attempts since the choice was made.
	pub failures: i32,
}

impl ProxySwitchState {
	/// Whether the status sync has given up: only a new choice tries again.
	#[must_use]
	pub fn gave_up(&self) -> bool {
		self.failures >= MAX_PROXY_FAILURES
	}
}

/// The unfinished switch of a server, `None` when none is pending.
pub async fn proxy_switch(
	db: impl sqlx::PgExecutor<'_>,
	id: ServerId,
) -> Result<Option<ProxySwitchState>, sqlx::Error> {
	sqlx::query_as(
		"SELECT ingress_proxy_error AS error, ingress_proxy_failed_at AS failed_at,
			ingress_proxy_failures AS failures
		FROM servers WHERE id = $1 AND ingress_proxy_pending",
	)
	.bind(id)
	.fetch_optional(db)
	.await
}

/// The unfinished proxy switches of a team's servers, by server.
pub async fn proxy_switches(
	db: impl sqlx::PgExecutor<'_>,
	team: TeamId,
) -> Result<std::collections::HashMap<ServerId, ProxySwitchState>, sqlx::Error> {
	let rows: Vec<(ServerId, Option<String>, Option<time::OffsetDateTime>, i32)> = sqlx::query_as(
		"SELECT id, ingress_proxy_error, ingress_proxy_failed_at, ingress_proxy_failures
		FROM servers WHERE team_id = $1 AND ingress_proxy_pending",
	)
	.bind(team)
	.fetch_all(db)
	.await?;
	Ok(rows
		.into_iter()
		.map(|(id, error, failed_at, failures)| {
			(
				id,
				ProxySwitchState {
					error,
					failed_at,
					failures,
				},
			)
		})
		.collect())
}

/// Records that an attempt to finish the switch failed, and why (cut to 500 characters), on
/// every row of the host.
pub async fn record_proxy_failure(
	db: &sqlx::PgPool,
	id: ServerId,
	error: &str,
) -> Result<(), sqlx::Error> {
	let hosts: Vec<i64> = host_ids(db, id).await?.into_iter().map(|h| h.0).collect();
	sqlx::query(
		"UPDATE servers SET ingress_proxy_error = $2, ingress_proxy_failed_at = NOW(),
			ingress_proxy_failures = ingress_proxy_failures + 1
		WHERE id = ANY($1) AND ingress_proxy_pending",
	)
	.bind(&hosts)
	.bind(error.chars().take(500).collect::<String>())
	.execute(db)
	.await?;
	Ok(())
}

/// Whether a proxy switch on this server has not ended.
pub async fn proxy_pending(
	db: impl sqlx::PgExecutor<'_>,
	id: ServerId,
) -> Result<bool, sqlx::Error> {
	sqlx::query_scalar!(
		"SELECT ingress_proxy_pending FROM servers WHERE id = $1",
		id as ServerId
	)
	.fetch_one(db)
	.await
}

/// Lifts the mark of an unfinished switch from every row of the host, and forgets why it failed.
pub async fn clear_proxy_pending(db: &sqlx::PgPool, id: ServerId) -> Result<(), sqlx::Error> {
	let hosts: Vec<i64> = host_ids(db, id).await?.into_iter().map(|h| h.0).collect();
	sqlx::query(
		"UPDATE servers SET ingress_proxy_pending = FALSE,
			ingress_proxy_error = NULL, ingress_proxy_failed_at = NULL, ingress_proxy_failures = 0
		WHERE id = ANY($1)",
	)
	.bind(&hosts)
	.execute(db)
	.await?;
	Ok(())
}

pub async fn set_agent_socket_path(
	db: impl sqlx::PgExecutor<'_>,
	id: ServerId,
	path: &str,
) -> Result<(), sqlx::Error> {
	sqlx::query!(
		"UPDATE servers SET agent_socket_path = $2 WHERE id = $1",
		id as ServerId,
		path
	)
	.execute(db)
	.await?;
	Ok(())
}

/// Records a finished bootstrap: the agent answered with the expected version.
pub async fn mark_bootstrapped(
	db: impl sqlx::PgExecutor<'_>,
	id: ServerId,
	agent_version: &str,
	arch: &str,
) -> Result<(), sqlx::Error> {
	sqlx::query!(
		"UPDATE servers SET status = 'active', agent_version = $2, arch = $3, status_message = NULL WHERE id = $1",
		id as ServerId,
		agent_version,
		arch
	)
	.execute(db)
	.await?;
	Ok(())
}

/// Writes only when something changes, so the 30 s sync does not churn rows.
pub async fn mark_unreachable(
	db: impl sqlx::PgExecutor<'_>,
	id: ServerId,
	message: &str,
) -> Result<(), sqlx::Error> {
	sqlx::query!(
		r#"
			UPDATE servers SET status = 'unreachable', status_message = $2
			WHERE id = $1 AND (status <> 'unreachable' OR status_message IS DISTINCT FROM $2)
		"#,
		id as ServerId,
		message
	)
	.execute(db)
	.await?;
	Ok(())
}

pub async fn mark_active(
	db: impl sqlx::PgExecutor<'_>,
	id: ServerId,
	warning: Option<&str>,
) -> Result<(), sqlx::Error> {
	sqlx::query(
		"UPDATE servers SET status = 'active', status_message = $2
		WHERE id = $1 AND (status <> 'active' OR status_message IS DISTINCT FROM $2)",
	)
	.bind(id)
	.bind(warning)
	.execute(db)
	.await?;
	Ok(())
}

/// Longest version or name an agent reports that is kept (the columns' width); a longer one is
/// cut.
const REPORTED_MAX: usize = 40;
/// Most features or runtime classes kept of one answer.
const REPORTED_LIST_MAX: usize = 64;

fn reported(value: &str) -> String {
	value.chars().take(REPORTED_MAX).collect()
}

fn reported_list(values: &[String]) -> Vec<String> {
	values
		.iter()
		.take(REPORTED_LIST_MAX)
		.map(|v| reported(v))
		.collect()
}

/// Stores what the agent's health check said about itself and Podman. Writes only on a change,
/// so a sweep of steady servers costs no row versions.
///
/// The stored copy is for pages; a refusal is decided from a live answer.
///
/// # Errors
/// The database rejects the write.
pub async fn record_podman(
	db: impl sqlx::PgExecutor<'_>,
	id: ServerId,
	health: &proto::Health,
) -> Result<(), sqlx::Error> {
	let non_empty = |v: &str| Some(reported(v)).filter(|v| !v.is_empty());
	sqlx::query!(
		r#"
			UPDATE servers SET podman_version = $2, podman_rootless = $3,
				reported_version = $4, features = $5, runtimes = $6, default_runtime = $7
			WHERE id = $1
				AND (podman_version, podman_rootless, reported_version, features, runtimes, default_runtime)
					IS DISTINCT FROM ($2, $3, $4, $5, $6, $7)
		"#,
		id as ServerId,
		non_empty(&health.podman_version),
		health.rootless,
		non_empty(&health.version),
		&reported_list(&health.features),
		&reported_list(&health.runtimes),
		health.default_runtime.as_deref().and_then(non_empty),
	)
	.execute(db)
	.await?;
	Ok(())
}

/// What the agent last said about the server's Podman.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PodmanFacts {
	pub version: Option<String>,
	/// `None` until an agent that reports it has answered.
	pub rootless: Option<bool>,
	/// The OCI runtime classes the agent could start a container with; empty from an older one.
	pub runtimes: Vec<String>,
	/// Podman's default class.
	pub default_runtime: Option<String>,
}

/// The Podman facts of a server, as `record_podman` stored them.
///
/// # Errors
/// The database rejects the read.
pub async fn podman_facts(
	db: impl sqlx::PgExecutor<'_>,
	id: ServerId,
) -> Result<PodmanFacts, sqlx::Error> {
	let (version, rootless, runtimes, default_runtime) =
		sqlx::query_as::<_, (Option<String>, Option<bool>, Vec<String>, Option<String>)>(
			"SELECT podman_version, podman_rootless, runtimes, default_runtime
			FROM servers WHERE id = $1",
		)
		.bind(id)
		.fetch_one(db)
		.await?;
	Ok(PodmanFacts {
		version,
		rootless,
		runtimes,
		default_runtime,
	})
}

/// What an OCI runtime class keeps a container apart with, for the classes podkit can describe.
/// It changes with podkit releases, not per host, so it is not part of the wire.
#[must_use]
pub fn runtime_isolation(class: &str) -> Option<&'static str> {
	Some(match class {
		"crun" | "runc" => "Namespaces and cgroups. The host kernel is shared.",
		"runsc" => "A user-space kernel (gVisor) answers the container's system calls.",
		_ => return None,
	})
}

/// What the sidebar's agent card says about a team's servers: how many there are, how many
/// answer, and what the answering ones run. Read from the columns the status sync keeps, so
/// it never reaches an agent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentSummary {
	/// Every server of the team.
	pub total: i64,
	/// Those whose agent answered the last health check.
	pub connected: i64,
	/// Distinct Podman versions the connected servers reported, sorted.
	pub podman_versions: Vec<String>,
	/// Connected servers whose Podman said it runs rootless.
	pub rootless: i64,
	/// Connected servers whose Podman said it runs as root.
	pub rootful: i64,
}

impl AgentSummary {
	/// `rootless`, `rootful` or `mixed`; `None` while no agent said (an older agent does not).
	#[must_use]
	pub fn mode(&self) -> Option<&'static str> {
		match (self.rootless > 0, self.rootful > 0) {
			(true, false) => Some("rootless"),
			(false, true) => Some("rootful"),
			(true, true) => Some("mixed"),
			(false, false) => None,
		}
	}

	/// `Podman 5.4.0`, or the range when the servers differ; `None` before any report.
	#[must_use]
	pub fn podman_label(&self) -> Option<String> {
		match self.podman_versions.as_slice() {
			[] => None,
			[one] => Some(format!("Podman {one}")),
			[first, .., last] => Some(format!("Podman {first} to {last}")),
		}
	}
}

/// Orders `5.10.0` after `5.4.0`: the numeric parts compare as numbers, the rest as text.
fn version_key(version: &str) -> Vec<(u64, String)> {
	version
		.split(['.', '-', '+'])
		.map(|part| (part.parse().unwrap_or(u64::MAX), part.to_owned()))
		.collect()
}

/// The team's [`AgentSummary`] in one aggregate query over its servers.
///
/// # Errors
/// The database rejects the read.
pub async fn agent_summary(
	db: impl sqlx::PgExecutor<'_>,
	team: TeamId,
) -> Result<AgentSummary, sqlx::Error> {
	let row = sqlx::query!(
		r#"
			SELECT COUNT(*) AS "total!",
				COUNT(*) FILTER (WHERE status = 'active') AS "connected!",
				COUNT(*) FILTER (WHERE status = 'active' AND podman_rootless) AS "rootless!",
				COUNT(*) FILTER (WHERE status = 'active' AND NOT podman_rootless) AS "rootful!",
				COALESCE(
					ARRAY_AGG(DISTINCT podman_version ORDER BY podman_version)
						FILTER (WHERE status = 'active' AND podman_version IS NOT NULL),
					'{}'
				) AS "versions!: Vec<String>"
			FROM servers
			WHERE team_id = $1
		"#,
		team as TeamId
	)
	.fetch_one(db)
	.await?;
	let mut versions = row.versions;
	versions.sort_by_cached_key(|v| version_key(v));
	Ok(AgentSummary {
		total: row.total,
		connected: row.connected,
		podman_versions: versions,
		rootless: row.rootless,
		rootful: row.rootful,
	})
}

/// Memory in use and in total, in bytes, summed over the team's connected servers, from each
/// one's newest sample of the last five minutes; `None` while none has one. Read for the
/// sidebar, so it never reaches an agent.
///
/// # Errors
/// The database rejects the read.
pub async fn memory_in_use(
	db: impl sqlx::PgExecutor<'_>,
	team: TeamId,
) -> Result<Option<(i64, i64)>, sqlx::Error> {
	let (used, total): (i64, i64) = sqlx::query_as(
		"SELECT COALESCE(SUM(m.mem_used), 0)::BIGINT, COALESCE(SUM(m.mem_total), 0)::BIGINT
		FROM servers s
		CROSS JOIN LATERAL (
			SELECT mem_used, mem_total FROM server_metrics
			WHERE server_id = s.id AND NOT rollup AND at > now() - INTERVAL '5 minutes'
			ORDER BY at DESC LIMIT 1
		) m
		WHERE s.team_id = $1 AND s.status = 'active'",
	)
	.bind(team)
	.fetch_one(db)
	.await?;
	Ok((total > 0).then_some((used, total)))
}

/// Holds the server's row for the rest of the transaction, the way [`crate::teams::hold`] holds
/// a team: a server delete (which takes the row `FOR UPDATE` and then waits for every row that
/// still points at the server, see [`service::remove`]) waits for it, and one that got there
/// first is seen as the server being gone.
///
/// A transaction that locks a row that points at the server (an application a preview copies)
/// and only then inserts another one takes this first. Without it the delete holds the server
/// and waits for the first row, the transaction holds the first row and waits for the server
/// at its foreign key, and the database aborts one of them as a deadlock victim. The order is
/// team, project, quota, server, row. `FOR KEY SHARE` is what the foreign key takes, so no writer
/// conflicts that did not before.
///
/// # Errors
/// `ServerNotFound` when the server is gone.
pub(crate) async fn hold(tx: &mut sqlx::PgConnection, id: ServerId) -> crate::error::AppResult<()> {
	sqlx::query_scalar::<_, i64>("SELECT id FROM servers WHERE id = $1 FOR KEY SHARE")
		.bind(id.0)
		.fetch_optional(tx)
		.await?
		.map(|_| ())
		.ok_or(crate::error::ServerError::ServerNotFound)
}

pub async fn delete(
	db: impl sqlx::PgExecutor<'_>,
	team: TeamId,
	id: ServerId,
) -> Result<(), sqlx::Error> {
	sqlx::query!(
		"DELETE FROM servers WHERE id = $1 AND team_id = $2",
		id as ServerId,
		team as TeamId
	)
	.execute(db)
	.await?;
	Ok(())
}

#[cfg(test)]
mod address_tests;
#[cfg(test)]
mod health_tests;
#[cfg(test)]
mod proxy_switch_tests;
#[cfg(test)]
mod proxy_tests;

#[cfg(test)]
mod tests {
	use super::*;
	use crate::ids::TeamId;
	use proto::{Cdi, Cpu, Gpu, Hardware, Memory};

	fn server_with(gpus: &[(&str, u64)], cdi: &[&str]) -> Server {
		let mut server = Server::new_remote(
			TeamId(1),
			"s".to_string(),
			"h".to_string(),
			22,
			"root".to_string(),
			crate::ids::SshKeyId(1),
			"/run/podman.sock".to_string(),
		);
		server.hardware = Some(sqlx::types::Json(Hardware {
			cpu: Cpu {
				model: "c".to_string(),
				threads: 1,
			},
			memory: Memory {
				total_mb: 1,
				available_mb: 1,
			},
			disks: vec![],
			gpus: gpus
				.iter()
				.map(|(vendor, vram_mb)| Gpu {
					vendor: (*vendor).to_string(),
					name: "g".to_string(),
					vram_mb: *vram_mb,
					vram_used_mb: None,
				})
				.collect(),
			cdi: Cdi {
				available: !cdi.is_empty(),
				devices: cdi.iter().map(|k| (*k).to_string()).collect(),
			},
		}));
		server
	}

	#[test]
	fn gpu_capable_follows_the_inventory() {
		let mut none = server_with(&[], &[]);
		none.hardware = None;
		assert!(!gpu_capable(&none));
		assert!(gpu_capable(&server_with(
			&[("nvidia", 12288)],
			&["nvidia.com/gpu"]
		)));
		// The GPU is there but the toolkit's CDI spec is not.
		assert!(!gpu_capable(&server_with(&[("nvidia", 12288)], &[])));
		// A spec without a GPU.
		assert!(!gpu_capable(&server_with(&[], &["nvidia.com/gpu"])));
		// Integrated AMD graphics do not count; a discrete card does.
		assert!(!gpu_capable(&server_with(&[("amd", 512)], &[])));
		assert!(gpu_capable(&server_with(&[("amd", 16384)], &[])));
	}

	const ED25519: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIJchJVs7z1tmicd4SpMN5UdQGOeEF7c+3zkUwGLv44BI";
	const ED25519_FP: &str = "SHA256:ywBw9jYLna1cd5Li260999IYfpxB/BrS/G6GhT1Xkwg";
	const ECDSA: &str = "AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBC0zD4CZuHNU8aoHB/3WyovTEJm6iAtrq5ekzPOGCImXBltH3T+gigNYNhKvdeuC4OKk0eY2ttw9/S86rp3vSbg=";
	const ECDSA_FP: &str = "SHA256:FqUVfbXpKVRSXQGtouPKGojmEQVz6t/VNKnlHfvejQ0";

	#[test]
	fn fingerprint_matches_ssh_keygen() {
		let line = format!("10.0.0.5 ssh-ed25519 {ED25519}");
		assert_eq!(host_key_fingerprint(&line).as_deref(), Some(ED25519_FP));
	}

	#[test]
	fn fingerprint_prefers_ed25519_over_earlier_lines() {
		let keys = format!(
			"# 10.0.0.5:22 SSH-2.0-OpenSSH_9.6\n10.0.0.5 ecdsa-sha2-nistp256 {ECDSA}\n10.0.0.5 ssh-ed25519 {ED25519}"
		);
		assert_eq!(host_key_fingerprint(&keys).as_deref(), Some(ED25519_FP));
	}

	#[test]
	fn fingerprint_falls_back_to_first_key_line() {
		let keys = format!("# banner\n[10.0.0.5]:2222 ecdsa-sha2-nistp256 {ECDSA}");
		assert_eq!(host_key_fingerprint(&keys).as_deref(), Some(ECDSA_FP));
	}

	#[test]
	fn fingerprint_rejects_garbage() {
		assert_eq!(host_key_fingerprint(""), None);
		assert_eq!(host_key_fingerprint("host ssh-ed25519 !!!notbase64"), None);
		assert_eq!(host_key_fingerprint("host"), None);
	}

	#[test]
	fn agent_summary_names_the_podman_versions_and_the_mode() {
		let mut summary = AgentSummary::default();
		assert_eq!((summary.podman_label(), summary.mode()), (None, None));
		summary.podman_versions = vec!["5.4.0".into()];
		summary.rootless = 2;
		assert_eq!(summary.podman_label().as_deref(), Some("Podman 5.4.0"));
		assert_eq!(summary.mode(), Some("rootless"));
		summary.podman_versions = vec!["4.9.3".into(), "5.0.1".into(), "5.4.0".into()];
		summary.rootful = 1;
		assert_eq!(
			summary.podman_label().as_deref(),
			Some("Podman 4.9.3 to 5.4.0")
		);
		assert_eq!(summary.mode(), Some("mixed"));
		summary.rootless = 0;
		assert_eq!(summary.mode(), Some("rootful"));
	}

	#[test]
	fn versions_sort_by_their_numbers() {
		let mut versions = vec!["5.10.0", "4.9.3", "5.4.0"];
		versions.sort_by_cached_key(|v| version_key(v));
		assert_eq!(versions, ["4.9.3", "5.4.0", "5.10.0"]);
	}
}
