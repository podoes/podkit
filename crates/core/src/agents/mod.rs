//! Reaching each server's agent: a unix socket, directly for the local server
//! and through one cached `ssh -L` tunnel per remote server.

mod launch;

pub use launch::Launch;
pub use podkit_fleet::{
	AgentClient, AgentTerminal, EventStream, FleetError, IngressCall, MalformedEvent,
	PodgateEventsAnswer,
};

/// Reaching another machine's agent over ssh.
pub mod tunnel {
	pub use podkit_fleet::tunnel::*;
}

/// Installing the agent on a server.
pub mod install {
	pub use podkit_fleet::install::*;
}

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crypto::age::SecretBox;
use tunnel::{SshTarget, SshTunnel};
use zeroize::Zeroizing;

use crate::error::ServerError;
use crate::ids::ServerId;
use crate::servers::Server;
use crate::state::AppState;

impl From<FleetError> for ServerError {
	fn from(e: FleetError) -> Self {
		match e {
			FleetError::Unavailable => Self::AgentUnavailable,
			FleetError::Failed(m) => Self::AgentFailed(m),
			FleetError::Conflict(m) => Self::Conflict(m),
			FleetError::Invalid(m) => Self::Validation(m),
			FleetError::TooLarge(m) => Self::PayloadTooLarge(m),
			FleetError::Unenforced(m) => Self::QuotaExceeded(m),
			FleetError::Internal => Self::Internal,
		}
	}
}

/// Why the ssh target of a server row cannot be built. Messages are safe to store in a
/// server's `status_message`.
#[derive(Debug, thiserror::Error)]
pub enum TargetError {
	#[error("server is missing ssh credentials or a pinned host key")]
	MissingCredentials,
	#[error("could not decrypt the server's ssh key")]
	Decrypt,
}

/// `sealed_key` is the server's vault key, as stored (age-encrypted).
///
/// # Errors
/// Fails if the server lacks an ssh user or pinned host key, or the key cannot be
/// decrypted.
pub fn ssh_target(
	server: &Server,
	sealed_key: &[u8],
	secrets: &SecretBox,
) -> Result<SshTarget, TargetError> {
	let (Some(user), Some(host_key)) = (server.ssh_user.as_ref(), server.host_key.as_ref()) else {
		return Err(TargetError::MissingCredentials);
	};
	let private_key = secrets.decrypt(sealed_key).map_err(|e| {
		tracing::warn!(server_id = %server.id, error = %e, "ssh key decryption failed");
		TargetError::Decrypt
	})?;
	let port = u16::try_from(server.ssh_port).map_err(|_| TargetError::MissingCredentials)?;
	Ok(SshTarget {
		host: server.hostname.clone(),
		port,
		user: user.clone(),
		private_key: Zeroizing::new(private_key),
		host_key: host_key.clone(),
	})
}

/// Which agent a server row talks to. Every team has its own `local` row and they are all this
/// host's agent; a remote row is its host's agent, whichever row reaches it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum AgentKey {
	Local,
	Remote {
		host: String,
		ssh_port: i32,
		socket: Option<String>,
	},
}

impl AgentKey {
	pub(crate) fn of(server: &Server) -> Self {
		if server.is_local {
			return Self::Local;
		}
		Self::Remote {
			host: server.hostname.to_ascii_lowercase(),
			ssh_port: server.ssh_port,
			socket: server.agent_socket_path.clone(),
		}
	}
}

pub struct AgentPool {
	local_socket: PathBuf,
	// Never held across an await.
	tunnels: Mutex<HashMap<ServerId, Arc<SshTunnel>>>,
	/// Agents with an orphan-network pass running ([`crate::networks::cleanup`]).
	pub(crate) cleaning: Mutex<HashSet<AgentKey>>,
	/// Agents whose reverse proxy is being switched or set up again ([`crate::servers::service`]).
	pub(crate) switching: Mutex<HashSet<AgentKey>>,
	/// Servers a test points at an agent's socket, so no tunnel is opened.
	#[cfg(test)]
	sockets: Mutex<HashMap<ServerId, PathBuf>>,
}

/// The right to do one kind of work on one agent; dropped when the work ends, however it ends.
pub(crate) struct Claim {
	agents: Arc<AgentPool>,
	set: fn(&AgentPool) -> &Mutex<HashSet<AgentKey>>,
	agent: AgentKey,
}

impl Claim {
	/// `None` when `set` already holds the agent of `server`.
	pub(crate) fn new(
		state: &AppState,
		set: fn(&AgentPool) -> &Mutex<HashSet<AgentKey>>,
		server: &Server,
	) -> Option<Self> {
		let agent = AgentKey::of(server);
		let first = set(&state.agents)
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.insert(agent.clone());
		first.then(|| Self {
			agents: state.agents.clone(),
			set,
			agent,
		})
	}
}

impl Drop for Claim {
	fn drop(&mut self) {
		(self.set)(&self.agents)
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.remove(&self.agent);
	}
}

impl AgentPool {
	#[must_use]
	pub fn new(local_socket: PathBuf) -> Self {
		Self {
			local_socket,
			tunnels: Mutex::default(),
			cleaning: Mutex::default(),
			switching: Mutex::default(),
			#[cfg(test)]
			sockets: Mutex::default(),
		}
	}

	/// Makes `server` reachable at `socket`, as an agent on another machine would be.
	#[cfg(test)]
	pub(crate) fn route_to(&self, server: ServerId, socket: PathBuf) {
		self.sockets
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.insert(server, socket);
	}

	/// A client for the server's agent, only if it answers now: one bounded health call. The
	/// database's idea of a server (`unreachable` after one missed check) is not asked; this is
	/// how a caller that would leave something behind makes sure it has to.
	pub async fn answering(&self, state: &AppState, server: &Server) -> Option<AgentClient> {
		let client = self.client(state, server).await.ok()?;
		client.health().await.ok()?;
		Some(client)
	}

	/// A client for the server's agent, opening or reusing its tunnel.
	///
	/// # Errors
	/// `ServerNotReady` if a remote server has no pinned host key or agent
	/// socket yet; `AgentUnavailable` if the tunnel cannot be opened (the cause
	/// is logged).
	pub async fn client(
		&self,
		state: &AppState,
		server: &Server,
	) -> Result<AgentClient, ServerError> {
		if server.is_local {
			return Ok(AgentClient::local(self.local_socket.clone()));
		}
		#[cfg(test)]
		if let Some(socket) = self
			.sockets
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.get(&server.id)
		{
			return Ok(AgentClient::local(socket.clone()));
		}
		let (Some(_), Some(agent_socket)) = (&server.host_key, &server.agent_socket_path) else {
			return Err(ServerError::ServerNotReady);
		};

		if let Some(tunnel) = self.live_tunnel(server.id) {
			return Ok(tunnel.client());
		}

		let unavailable = |what: &str, e: &dyn std::fmt::Display| {
			tracing::warn!(server_id = %server.id, error = %e, "{what}");
			ServerError::AgentUnavailable
		};
		let Some(key) = server.ssh_key_id else {
			return Err(unavailable("cannot build ssh target", &"no ssh key"));
		};
		let sealed = crate::ssh_keys::sealed_private_key(&state.db, key)
			.await
			.map_err(|e| unavailable("cannot load the ssh key", &e))?
			.ok_or_else(|| unavailable("cannot load the ssh key", &"the key is gone"))?;
		let target = ssh_target(server, &sealed, &state.secrets)
			.map_err(|e| unavailable("cannot build ssh target", &e))?;
		let _ = crate::ssh_keys::touch(&state.db, key).await;
		let opened = SshTunnel::open(&target, agent_socket).await.map_err(|e| {
			tracing::warn!(server_id = %server.id, error = %e, "ssh tunnel failed");
			ServerError::AgentUnavailable
		})?;

		let mut tunnels = self.lock();
		// A concurrent caller may have opened one while we were connecting.
		if let Some(existing) = tunnels.get(&server.id).filter(|t| t.is_alive()) {
			return Ok(Arc::clone(existing).client());
		}
		let tunnel = Arc::new(opened);
		tunnels.insert(server.id, Arc::clone(&tunnel));
		Ok(tunnel.client())
	}

	/// Drops the cached tunnel, e.g. after a server is deleted or its agent
	/// socket changes. In-flight requests keep the old tunnel alive until they
	/// finish.
	pub fn forget(&self, id: ServerId) {
		self.lock().remove(&id);
	}

	fn live_tunnel(&self, id: ServerId) -> Option<Arc<SshTunnel>> {
		self.lock()
			.get(&id)
			.filter(|t| t.is_alive())
			.map(Arc::clone)
	}

	fn lock(&self) -> MutexGuard<'_, HashMap<ServerId, Arc<SshTunnel>>> {
		self.tunnels.lock().unwrap_or_else(PoisonError::into_inner)
	}
}
