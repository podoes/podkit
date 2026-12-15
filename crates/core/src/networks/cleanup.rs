//! Removing the Podman networks of environments that no longer exist.
//!
//! Deleting an environment, a project or a team deletes database rows; the Podman network
//! `podkit-env-<id>` on the server stays, and the proxy stays attached to it. A network is an
//! orphan when its name is `podkit-env-` and digits and no `environments` row has that id. Ids
//! are never reused, and the `networks` row of a deploy is inserted before the Podman network is
//! made, so a live deploy never looks like an orphan.
//!
//! [`pass`] removes the orphans of one server. The delete paths start it with [`kick`], and the
//! hourly maintenance runs it on every server with [`sweep`], which also cleans what older
//! versions left and what an unreachable agent missed. Removing a network the proxy is on resets
//! every open connection through a rootless proxy, so a pass waits for a quiet proxy first.
//!
//! A host has one agent but can have several server rows: every team has its own `local` row,
//! and all of them are the same agent. A pass runs once per agent ([`AgentKey`]), and the delete
//! paths hand [`kick`] the server rows themselves, read before the delete: a team's own `local`
//! row is deleted with the team, so it could not be looked up afterwards.

use std::collections::HashSet;
use std::sync::PoisonError;
use std::time::{Duration, Instant};

use axum::http::Method;
use futures_util::StreamExt;
use proto::{ENV_NETWORK_PREFIX, IngressConnections, NetworkInfo};

use crate::agents::{AgentClient, AgentKey};
use crate::error::ServerError;
use crate::ids::{EnvironmentId, ServerId};
use crate::servers::{self, Server};
use crate::state::AppState;

const CONCURRENT_SERVERS: usize = 8;

/// Failures in a row after which a pass gives up on the agent.
const MAX_FAILURES: u32 = 3;

/// How often the sweep tries again when no agent could be reached.
#[derive(Debug, Clone, Copy)]
pub struct Retry {
	pub attempts: u32,
	pub delay: Duration,
}

/// The server's first sweep runs when the control plane starts, which can be before the agent
/// has made its socket when both units restart together.
pub const START: Retry = Retry {
	attempts: 3,
	delay: Duration::from_secs(20),
};

/// How a pass waits for the proxy to have no open connections.
#[derive(Debug, Clone, Copy)]
pub struct Quiet {
	/// Time between two questions to the agent.
	pub poll: Duration,
	/// The longest the pass waits; it goes on whatever the answer.
	pub cap: Duration,
}

/// The wait of a real pass.
pub const QUIET: Quiet = Quiet {
	poll: Duration::from_secs(15),
	cap: Duration::from_mins(5),
};

/// The servers that hold a network of one of `environments`. Read before the environment is
/// deleted: the `networks` rows go with it.
///
/// # Errors
/// The database fails.
pub async fn servers_of_environments(
	db: &sqlx::PgPool,
	environments: &[EnvironmentId],
) -> Result<Vec<Server>, sqlx::Error> {
	let ids: Vec<i64> = environments.iter().map(|e| e.0).collect();
	let held: Vec<ServerId> = sqlx::query_scalar(
		"SELECT DISTINCT server_id FROM networks
		WHERE environment_id = ANY($1) AND kind = 'environment' AND NOT imported
		ORDER BY server_id",
	)
	.bind(ids)
	.fetch_all(db)
	.await?;
	let mut servers = Vec::with_capacity(held.len());
	for id in held {
		servers.extend(servers::find(db, id).await?);
	}
	Ok(servers)
}

/// The right to run a pass on one agent; dropped when the pass ends, however it ends.
struct Claim {
	agents: std::sync::Arc<crate::agents::AgentPool>,
	agent: AgentKey,
}

impl Claim {
	/// `None` when a pass already runs on the agent of `server`: a pass lists again after its
	/// wait, so it picks up a delete made meanwhile.
	fn new(state: &AppState, server: &Server) -> Option<Self> {
		let agent = AgentKey::of(server);
		let first = state
			.agents
			.cleaning
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.insert(agent.clone());
		first.then(|| Self {
			agents: state.agents.clone(),
			agent,
		})
	}
}

impl Drop for Claim {
	fn drop(&mut self) {
		self.agents
			.cleaning
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.remove(&self.agent);
	}
}

/// `servers` with one row per agent: the first of each.
fn one_per_agent(servers: Vec<Server>) -> Vec<Server> {
	let mut seen = HashSet::new();
	servers
		.into_iter()
		.filter(|s| seen.insert(AgentKey::of(s)))
		.collect()
}

/// Starts a pass in the background on the agent of each of `servers` that has none running. The
/// rows are taken as they were: the server of a deleted team may not exist any more.
pub fn kick(state: &AppState, servers: Vec<Server>) {
	if servers.is_empty() {
		tracing::info!("network cleanup: the delete left no Podman network behind");
	}
	for server in one_per_agent(servers) {
		let Some(claim) = Claim::new(state, &server) else {
			tracing::info!(server = %server.id, "network cleanup: a pass is already running there");
			continue;
		};
		let state = state.clone();
		tokio::spawn(async move {
			pass(&state, &server, QUIET).await;
			drop(claim);
		});
	}
}

/// One pass on the agent of every server the status sync looks at, except those with a pass
/// running. When no agent can be reached it tries again as [`START`] says, then leaves it to the
/// next hourly round.
pub async fn sweep(state: &AppState) {
	sweep_with(state, QUIET, START).await;
}

pub(crate) async fn sweep_with(state: &AppState, quiet: Quiet, retry: Retry) {
	for attempt in 1..=retry.attempts {
		if sweep_once(state, quiet).await {
			return;
		}
		if attempt < retry.attempts {
			tracing::info!("network cleanup reached no agent, trying again");
			tokio::time::sleep(retry.delay).await;
		}
	}
}

/// False when there were servers and not one agent could be reached.
async fn sweep_once(state: &AppState, quiet: Quiet) -> bool {
	let servers = match servers::list_for_sync(&state.db).await {
		Ok(servers) => one_per_agent(servers),
		Err(e) => {
			tracing::warn!("network cleanup could not list servers: {e}");
			return true;
		}
	};
	let empty = servers.is_empty();
	let reached: Vec<bool> = futures_util::stream::iter(servers)
		.map(|server| async move {
			match Claim::new(state, &server) {
				Some(_claim) => pass(state, &server, quiet).await,
				None => true,
			}
		})
		.buffer_unordered(CONCURRENT_SERVERS)
		.collect()
		.await;
	empty || reached.contains(&true)
}

/// Removes the orphan environment networks of `server`, all after one wait for a quiet proxy.
/// Best effort: what cannot be removed now is left for the next pass. False when the agent
/// could not be reached or listed its networks.
pub async fn pass(state: &AppState, server: &Server, quiet: Quiet) -> bool {
	let client = match state.agents.client(state, server).await {
		Ok(client) => client,
		Err(e) => {
			tracing::warn!(server = %server.id, "network cleanup cannot reach the agent: {e}");
			return false;
		}
	};
	match orphans(state, &client).await {
		Ok(found) if found.is_empty() => return true,
		Ok(_) => {}
		Err(e) => {
			tracing::warn!(server = %server.id, "network cleanup cannot list networks: {e}");
			return false;
		}
	}
	wait_quiet(&client, quiet).await;
	// Listed again: environments deleted during the wait are in this batch, and one that was
	// made meanwhile is not.
	let found = match orphans(state, &client).await {
		Ok(found) => found,
		Err(e) => {
			tracing::warn!(server = %server.id, "network cleanup cannot list networks: {e}");
			return false;
		}
	};
	let mut failures = 0;
	for network in found {
		match client
			.send(Method::DELETE, &format!("/v1/networks/{}", network.name))
			.await
		{
			Ok(()) | Err(ServerError::Validation(_)) => {
				failures = 0;
				tracing::info!("removed network {} on server {}", network.name, server.id);
			}
			Err(ServerError::Conflict(message)) => {
				failures = 0;
				tracing::warn!(
					server = %server.id,
					containers = ?network.containers,
					"network {} is left: {message}",
					network.name
				);
			}
			// A refusal and a lost agent look alike from here, so one network's failure does not
			// end the pass; a few in a row do.
			Err(e) => {
				failures += 1;
				tracing::warn!(server = %server.id, "network {} is left: {e}", network.name);
				if failures >= MAX_FAILURES {
					return true;
				}
			}
		}
	}
	true
}

/// The networks on the agent that no environment owns.
async fn orphans(state: &AppState, client: &AgentClient) -> Result<Vec<NetworkInfo>, ServerError> {
	let listed: Vec<NetworkInfo> = client
		.json(Method::GET, "/v1/networks", None::<&()>)
		.await?;
	let candidates: Vec<(i64, NetworkInfo)> = listed
		.into_iter()
		.filter_map(|n| Some((environment_id(&n.name)?, n)))
		.collect();
	if candidates.is_empty() {
		return Ok(Vec::new());
	}
	let alive: HashSet<i64> = sqlx::query_scalar("SELECT id FROM environments WHERE id = ANY($1)")
		.bind(candidates.iter().map(|(id, _)| *id).collect::<Vec<_>>())
		.fetch_all(&state.db)
		.await?
		.into_iter()
		.collect();
	Ok(candidates
		.into_iter()
		.filter(|(id, _)| !alive.contains(id))
		.map(|(_, n)| n)
		.collect())
}

/// The environment id in `podkit-env-<digits>`; nothing else matches.
fn environment_id(name: &str) -> Option<i64> {
	let digits = name.strip_prefix(ENV_NETWORK_PREFIX)?;
	if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
		return None;
	}
	digits.parse().ok()
}

/// Returns when the proxy has no open connection, when the agent cannot say, or at the cap.
async fn wait_quiet(client: &AgentClient, quiet: Quiet) {
	let deadline = Instant::now() + quiet.cap;
	loop {
		let open = client
			.json::<IngressConnections>(Method::GET, "/v1/ingress/connections", None::<&()>)
			.await
			.ok()
			.and_then(|c| c.open);
		let left = deadline.saturating_duration_since(Instant::now());
		if open.is_none_or(|n| n == 0) || left.is_zero() {
			return;
		}
		tokio::time::sleep(quiet.poll.min(left)).await;
	}
}

#[cfg(test)]
mod tests {
	use super::environment_id;

	#[test]
	fn only_podkit_env_and_digits_names_an_environment() {
		assert_eq!(environment_id("podkit-env-12"), Some(12));
		assert_eq!(environment_id("podkit-env-"), None);
		assert_eq!(environment_id("podkit-env-12x"), None);
		assert_eq!(environment_id("podkit-env--1"), None);
		assert_eq!(environment_id("podkit-net-1"), None);
		assert_eq!(environment_id("podkit-stack-9"), None);
		assert_eq!(environment_id("podkit-env-99999999999999999999"), None);
	}
}
