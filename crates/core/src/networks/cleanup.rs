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

use std::collections::HashSet;
use std::sync::PoisonError;
use std::time::{Duration, Instant};

use axum::http::Method;
use futures_util::StreamExt;
use proto::{ENV_NETWORK_PREFIX, IngressConnections, NetworkInfo};

use crate::agents::AgentClient;
use crate::error::ServerError;
use crate::ids::{EnvironmentId, ServerId};
use crate::servers::{self, Server};
use crate::state::AppState;

const CONCURRENT_SERVERS: usize = 8;

/// Failures in a row after which a pass gives up on the agent.
const MAX_FAILURES: u32 = 3;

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
	db: impl sqlx::PgExecutor<'_>,
	environments: &[EnvironmentId],
) -> Result<Vec<ServerId>, sqlx::Error> {
	let ids: Vec<i64> = environments.iter().map(|e| e.0).collect();
	sqlx::query_scalar(
		"SELECT DISTINCT server_id FROM networks
		WHERE environment_id = ANY($1) AND kind = 'environment' AND NOT imported
		ORDER BY server_id",
	)
	.bind(ids)
	.fetch_all(db)
	.await
}

/// The right to run a pass on one server; dropped when the pass ends, however it ends.
struct Claim {
	agents: std::sync::Arc<crate::agents::AgentPool>,
	server: ServerId,
}

impl Claim {
	/// `None` when a pass already runs on `server`: a pass lists again after its wait, so it picks
	/// up a delete made meanwhile.
	fn new(state: &AppState, server: ServerId) -> Option<Self> {
		let first = state
			.agents
			.cleaning
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.insert(server);
		first.then(|| Self {
			agents: state.agents.clone(),
			server,
		})
	}
}

impl Drop for Claim {
	fn drop(&mut self) {
		self.agents
			.cleaning
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.remove(&self.server);
	}
}

/// Starts a pass in the background for each of `servers` that has none running.
pub fn kick(state: &AppState, servers: Vec<ServerId>) {
	for id in servers {
		let Some(claim) = Claim::new(state, id) else {
			continue;
		};
		let state = state.clone();
		tokio::spawn(async move {
			match servers::find(&state.db, id).await {
				Ok(Some(server)) => pass(&state, &server, QUIET).await,
				Ok(None) => {}
				Err(e) => tracing::warn!(server = %id, "cannot load the server: {e}"),
			}
			drop(claim);
		});
	}
}

/// One pass on every server the status sync looks at, except those with a pass running.
pub async fn sweep(state: &AppState) {
	sweep_with(state, QUIET).await;
}

async fn sweep_with(state: &AppState, quiet: Quiet) {
	let servers = match servers::list_for_sync(&state.db).await {
		Ok(servers) => servers,
		Err(e) => {
			tracing::warn!("network cleanup could not list servers: {e}");
			return;
		}
	};
	futures_util::stream::iter(servers)
		.for_each_concurrent(CONCURRENT_SERVERS, |server| async move {
			if let Some(_claim) = Claim::new(state, server.id) {
				pass(state, &server, quiet).await;
			}
		})
		.await;
}

/// Removes the orphan environment networks of `server`, all after one wait for a quiet proxy.
/// Best effort: what cannot be removed now is left for the next pass.
pub async fn pass(state: &AppState, server: &Server, quiet: Quiet) {
	let client = match state.agents.client(state, server).await {
		Ok(client) => client,
		Err(e) => {
			tracing::warn!(server = %server.id, "network cleanup cannot reach the agent: {e}");
			return;
		}
	};
	match orphans(state, &client).await {
		Ok(found) if found.is_empty() => return,
		Ok(_) => {}
		Err(e) => {
			tracing::warn!(server = %server.id, "network cleanup cannot list networks: {e}");
			return;
		}
	}
	wait_quiet(&client, quiet).await;
	// Listed again: environments deleted during the wait are in this batch, and one that was
	// made meanwhile is not.
	let found = match orphans(state, &client).await {
		Ok(found) => found,
		Err(e) => {
			tracing::warn!(server = %server.id, "network cleanup cannot list networks: {e}");
			return;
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
					return;
				}
			}
		}
	}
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
