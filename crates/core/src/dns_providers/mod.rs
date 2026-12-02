//! DNS providers: how an ACME challenge gets answered by DNS, for the wildcard and internal-only
//! certificates HTTP-01 cannot get. A provider belongs to a team, like the servers whose proxies
//! use it. Routes are in [`routes`], the use cases in [`service`].
//!
//! The secret (a TSIG secret or a bearer token) is sealed in the database and travels exactly
//! once per change, in its own agent call (`PUT /v1/dns-providers/{id}`), to the servers of the
//! team. `proto::Ingress`, which goes out with every deploy and is logged and fixtured, carries
//! only ids and versions. A deploy to a server that does not hold a provider the ingress names
//! fails with a message that says to send it again (`resend`).

pub mod routes;
pub mod service;

use axum::http::Method;
use proto::{DnsConfig, DnsCredentials, DnsResolver, DnsSecret, Ingress};
use sqlx::PgPool;
use sqlx::types::Json;
use time::OffsetDateTime;
use tracing::warn;

use crate::error::ServerError;
use crate::ids::{DnsProviderId, TeamId};
use crate::servers::{self, Server, ServerStatus};
use crate::state::AppState;

pub use routes::router;

/// A provider as stored.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct DnsProvider {
	pub id: DnsProviderId,
	pub team_id: TeamId,
	pub name: String,
	pub config: Json<DnsConfig>,
	pub zones: Vec<String>,
	/// The sealed TSIG secret or bearer token.
	pub secret: Option<Vec<u8>>,
	pub version: i64,
	pub created_at: OffsetDateTime,
	pub updated_at: OffsetDateTime,
}

/// The columns of a [`DnsProvider`], as a literal so that `concat!` can build the statements:
/// sqlx takes only static strings.
macro_rules! columns {
	() => {
		"id, team_id, name, config, zones, secret, version, created_at, updated_at"
	};
}
pub(crate) use columns;

pub async fn find(
	db: &PgPool,
	team: TeamId,
	id: DnsProviderId,
) -> Result<Option<DnsProvider>, sqlx::Error> {
	sqlx::query_as(concat!(
		"SELECT ",
		columns!(),
		" FROM dns_providers WHERE id = $1 AND team_id = $2"
	))
	.bind(id)
	.bind(team)
	.fetch_optional(db)
	.await
}

pub async fn list(db: &PgPool, team: TeamId) -> Result<Vec<DnsProvider>, sqlx::Error> {
	sqlx::query_as(concat!(
		"SELECT ",
		columns!(),
		" FROM dns_providers WHERE team_id = $1 ORDER BY name"
	))
	.bind(team)
	.fetch_all(db)
	.await
}

impl DnsProvider {
	/// What an ingress says about it: no secret.
	#[must_use]
	pub fn resolver(&self) -> DnsResolver {
		DnsResolver {
			id: self.id.0,
			kind: self.config.0.kind(),
			zones: self.zones.clone(),
			version: self.version,
		}
	}

	/// The settings and the unsealed secret, for the one call that carries them to a server.
	///
	/// # Errors
	/// `Internal` when the sealed secret does not open with the instance's key.
	pub fn credentials(&self, state: &AppState) -> Result<DnsCredentials, ServerError> {
		let secret = match &self.secret {
			Some(sealed) => Some(DnsSecret::new(state.secrets.decrypt(sealed).map_err(
				|e| {
					tracing::error!(
						dns_provider = self.id.0,
						"cannot decrypt DNS provider secret: {e}"
					);
					ServerError::Internal
				},
			)?)),
			None => None,
		};
		Ok(DnsCredentials {
			id: self.id.0,
			version: self.version,
			zones: self.zones.clone(),
			config: self.config.0.clone(),
			secret,
		})
	}
}

/// The providers the agent behind `server` serves, ordered by id so that renaming one never
/// reorders what the proxy configuration hashes.
///
/// Every team has a local server row, and all of them reach the one agent and proxy of the
/// podkit host: there the providers of every team are served, or two teams deploying in turn
/// would send different lists and replace the proxy each time. A remote server has its own
/// agent, for its team's providers.
pub async fn for_server(db: &PgPool, server: &Server) -> Result<Vec<DnsProvider>, sqlx::Error> {
	if server.is_local {
		sqlx::query_as(concat!(
			"SELECT ",
			columns!(),
			" FROM dns_providers
			WHERE team_id IN (SELECT team_id FROM servers WHERE is_local) ORDER BY id"
		))
		.fetch_all(db)
		.await
	} else {
		sqlx::query_as(concat!(
			"SELECT ",
			columns!(),
			" FROM dns_providers WHERE team_id = $1 ORDER BY id"
		))
		.bind(server.team_id)
		.fetch_all(db)
		.await
	}
}

/// The ingress settings for a deploy to `server`: its own proxy, else the instance's, and the DNS
/// providers its agent serves. Every sender of an ingress to an agent goes through this, so the
/// configuration hash of the proxy is the same whoever deploys.
///
/// # Errors
/// The database cannot be read.
pub async fn ingress_for(state: &AppState, server: &Server) -> Result<Ingress, sqlx::Error> {
	let mut ingress = state.config.ingress_for(server);
	ingress.dns = for_server(&state.db, server)
		.await?
		.iter()
		.map(DnsProvider::resolver)
		.collect();
	Ok(ingress)
}

/// A server that did not take a call, and why.
#[derive(Debug, Clone)]
pub struct PushFailure {
	pub server: String,
	pub error: String,
}

/// The servers of `team` an agent call can reach now: the local one and the bootstrapped ones. A
/// server still being installed gets its providers when its bootstrap ends.
async fn reachable(db: &PgPool, team: TeamId) -> Result<Vec<Server>, sqlx::Error> {
	Ok(servers::list_by_team(db, team)
		.await?
		.into_iter()
		.filter(|s| s.is_local || s.status == ServerStatus::Active)
		.collect())
}

/// An agent older than the feature answers 404, which says nothing a person can act on.
async fn client(state: &AppState, server: &Server) -> Result<crate::agents::AgentClient, String> {
	let client = state
		.agents
		.client(state, server)
		.await
		.map_err(|e| e.to_string())?;
	let health = client.health().await.map_err(|e| e.to_string())?;
	if health
		.features
		.iter()
		.any(|f| f == proto::FEATURE_DNS_PROVIDERS)
	{
		Ok(client)
	} else {
		Err(format!(
			"the agent (version {}) cannot keep DNS provider credentials; update podkit-agent",
			health.version
		))
	}
}

/// Sends `providers` to one server.
async fn send(state: &AppState, server: &Server, providers: &[DnsProvider]) -> Result<(), String> {
	let client = client(state, server).await?;
	for provider in providers {
		let credentials = provider.credentials(state).map_err(|e| e.to_string())?;
		client
			.send_json(
				Method::PUT,
				&format!("/v1/dns-providers/{}", provider.id),
				&credentials,
			)
			.await
			.map_err(|e| e.to_string())?;
	}
	Ok(())
}

/// Sends `providers` to every reachable server of `team`; a server that does not take them is
/// reported, not an error: the provider is saved either way, and `resend` repeats the call.
pub async fn push(state: &AppState, team: TeamId, providers: &[DnsProvider]) -> Vec<PushFailure> {
	let servers = match reachable(&state.db, team).await {
		Ok(servers) => servers,
		Err(e) => {
			warn!(
				team = team.0,
				"cannot list servers for a DNS provider push: {e}"
			);
			return vec![PushFailure {
				server: "all servers".to_owned(),
				error: "the servers could not be listed".to_owned(),
			}];
		}
	};
	let mut failed = Vec::new();
	for server in servers {
		if let Err(error) = send(state, &server, providers).await {
			warn!(server = server.id.0, "DNS providers not sent: {error}");
			failed.push(PushFailure {
				server: server.name,
				error,
			});
		}
	}
	failed
}

/// Tells every reachable server of `team` to drop provider `id`.
pub async fn push_delete(state: &AppState, team: TeamId, id: DnsProviderId) -> Vec<PushFailure> {
	let Ok(servers) = reachable(&state.db, team).await else {
		return vec![PushFailure {
			server: "all servers".to_owned(),
			error: "the servers could not be listed".to_owned(),
		}];
	};
	let mut failed = Vec::new();
	for server in servers {
		let result = async {
			let client = client(state, &server).await?;
			client
				.send(Method::DELETE, &format!("/v1/dns-providers/{id}"))
				.await
				.map_err(|e| e.to_string())
		}
		.await;
		if let Err(error) = result {
			warn!(server = server.id.0, "DNS provider not removed: {error}");
			failed.push(PushFailure {
				server: server.name,
				error,
			});
		}
	}
	failed
}

/// Sends every provider of the server's team to it; for a server that was just installed or
/// reinstalled and holds none. Returns how many were sent.
///
/// # Errors
/// What went wrong, in words for the bootstrap log.
pub async fn sync_server(state: &AppState, server: &Server) -> Result<usize, String> {
	let providers = for_server(&state.db, server)
		.await
		.map_err(|e| format!("cannot read the DNS providers: {e}"))?;
	if providers.is_empty() {
		return Ok(0);
	}
	send(state, server, &providers).await?;
	Ok(providers.len())
}

/// Sends every reachable server of `team` the providers its agent serves, as [`for_server`] says:
/// for a server whose files are gone, or that was not reachable when a provider was saved.
pub async fn resend_team(state: &AppState, team: TeamId) -> Vec<PushFailure> {
	let Ok(servers) = reachable(&state.db, team).await else {
		return vec![PushFailure {
			server: "all servers".to_owned(),
			error: "the servers could not be listed".to_owned(),
		}];
	};
	let mut failed = Vec::new();
	for server in servers {
		if let Err(error) = sync_server(state, &server).await {
			warn!(server = server.id.0, "DNS providers not sent: {error}");
			failed.push(PushFailure {
				server: server.name,
				error,
			});
		}
	}
	failed
}

#[cfg(test)]
mod tests;
