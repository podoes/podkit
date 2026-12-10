//! DNS providers: how an ACME challenge gets answered by DNS, for the wildcard and internal-only
//! certificates HTTP-01 cannot get. A provider belongs to a team, like the servers whose proxies
//! use it. Routes are in [`routes`], the use cases in [`service`].
//!
//! The secret (a TSIG secret, or a webhook's password) is sealed in the database and travels exactly
//! once per change, in its own agent call (`PUT /v1/dns-providers/{id}`), to the servers that
//! serve it ([`for_server`]). `proto::Ingress`, which goes out with every deploy and is logged
//! and fixtured, has a place for providers (`dns`: ids and versions only), and an agent that is
//! given some refuses an ingress whose providers it does not hold.
//!
//! An ingress names only the providers a custom domain on its agent uses ([`in_use`]): saving or
//! rotating a provider nobody uses touches the files on the servers and nothing else, and a
//! deploy never depends on a provider its apps do not use.

pub mod routes;
pub mod service;

use axum::http::Method;
use proto::{DnsConfig, DnsCredentials, DnsResolver, DnsSecret};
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
	/// The sealed TSIG secret or webhook password.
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

/// The teams whose providers the agent behind `$1` (a server id; `$2`: whether it is the local one)
/// serves: the team that owns a server of that agent, the teams it is lent to, and the teams with
/// an application, database, model or stack placed there. A grant counts before the first
/// resource, so a provider saved after the grant is already on the agent when the first
/// application with a domain deploys; revoking it ends it once nothing of the team is left there.
/// The one place this is decided: [`for_server`] and [`serving`] both read it.
macro_rules! agent_teams {
	() => {
		"SELECT s.team_id FROM servers s WHERE s.id = $1 OR (s.is_local AND $2)
		UNION
		SELECT g.team_id FROM server_grants g JOIN servers s ON s.id = g.server_id
			WHERE s.id = $1 OR (s.is_local AND $2)
		UNION
		SELECT p.team_id FROM projects p JOIN (
			SELECT project_id, server_id FROM applications
			UNION ALL SELECT project_id, server_id FROM databases
			UNION ALL SELECT project_id, server_id FROM models
			UNION ALL SELECT project_id, server_id FROM stacks
		) r ON r.project_id = p.id JOIN servers s ON s.id = r.server_id
			WHERE s.id = $1 OR (s.is_local AND $2)"
	};
}

/// The providers the agent behind `server` serves, ordered by id so that renaming one never
/// reorders what the proxy configuration hashes.
///
/// Every local server row reaches the one agent and proxy of the podkit host, and every team
/// that owns, is lent, or has something on a server of that agent has its providers there: or two
/// teams deploying in turn would send different lists and replace the proxy each time. A provider
/// goes to no agent where its team has neither a server, a grant nor a resource. Each provider is
/// a file of its own on the agent (see `agent::dns`), so a team's secret is never in another's.
pub async fn for_server(db: &PgPool, server: &Server) -> Result<Vec<DnsProvider>, sqlx::Error> {
	sqlx::query_as(concat!(
		"SELECT ",
		columns!(),
		" FROM dns_providers WHERE team_id IN (",
		agent_teams!(),
		") ORDER BY id"
	))
	.bind(server.id)
	.bind(server.is_local)
	.fetch_all(db)
	.await
}

/// The servers an agent call can reach now whose agent serves the providers of `team`: the local
/// one and the bootstrapped ones. A server still being installed gets its providers when its
/// bootstrap ends.
async fn serving(db: &PgPool, team: TeamId) -> Result<Vec<Server>, sqlx::Error> {
	let mut out = Vec::new();
	for server in servers::list_for_sync(db).await? {
		if !(server.is_local || server.status == ServerStatus::Active) {
			continue;
		}
		let teams: Vec<i64> = sqlx::query_scalar(agent_teams!())
			.bind(server.id)
			.bind(server.is_local)
			.fetch_all(db)
			.await?;
		if teams.contains(&team.0) {
			out.push(server);
		}
	}
	Ok(out)
}

/// The providers some custom domain on the agent behind `server` is proven by, or that an
/// application there with previews on will prove its previews' wildcard with: the only ones an
/// ingress names, so that a provider nobody uses never changes (or restarts) a proxy. Previews
/// count before the first one exists, or the proxy would restart for every application each
/// time previews go from none to one and back. Applications of the whole agent count, whoever
/// deploys, so the proxy gets the same list from every sender. Ordered by id.
pub async fn in_use(db: &PgPool, server: &Server) -> Result<Vec<DnsProvider>, sqlx::Error> {
	sqlx::query_as(concat!(
		"SELECT ",
		columns!(),
		" FROM dns_providers WHERE id IN (
			SELECT d.dns_provider_id FROM custom_domains d
			JOIN applications a ON a.id = d.application_id
			JOIN servers s ON s.id = a.server_id
			WHERE d.dns_provider_id IS NOT NULL AND (s.id = $1 OR (s.is_local AND $2))
			UNION
			SELECT p.dns_provider_id FROM preview_settings p
			JOIN applications a ON a.id = p.application_id
			JOIN servers s ON s.id = a.server_id
			WHERE p.enabled AND p.dns_provider_id IS NOT NULL
				AND (s.id = $1 OR (s.is_local AND $2))
		) ORDER BY id"
	))
	.bind(server.id)
	.bind(server.is_local)
	.fetch_all(db)
	.await
}

/// The ingress to send `server`: the configured one, naming the providers in use.
///
/// # Errors
/// The database cannot be read.
pub async fn ingress_for(state: &AppState, server: &Server) -> Result<proto::Ingress, sqlx::Error> {
	let mut ingress = state.config.ingress_for(server);
	ingress.dns = in_use(&state.db, server)
		.await?
		.iter()
		.map(DnsProvider::resolver)
		.collect();
	ingress.private = crate::edge::private_entry(&state.db, server).await?;
	Ok(ingress)
}

/// A server that did not take a call, and why.
#[derive(Debug, Clone)]
pub struct PushFailure {
	pub server: String,
	pub error: String,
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
	put_all(state, &client, providers).await
}

async fn put_all(
	state: &AppState,
	client: &crate::agents::AgentClient,
	providers: &[DnsProvider],
) -> Result<(), String> {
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

/// Sends a server the providers it should hold and does not hold at the version it should: after
/// it was offline when one was saved, after its data directory was wiped, and for the local
/// server, whose bootstrap never runs. It also drops what the server holds and no provider is:
/// one deleted while it was offline. Part of the status sync, so it costs one `GET` per server per
/// sweep, and nothing for an agent that predates the feature.
pub async fn reconcile(
	state: &AppState,
	server: &Server,
	client: &crate::agents::AgentClient,
	health: &proto::Health,
) {
	if !health
		.features
		.iter()
		.any(|f| f == proto::FEATURE_DNS_PROVIDERS)
	{
		return;
	}
	let wanted = match for_server(&state.db, server).await {
		Ok(wanted) => wanted,
		Err(e) => {
			warn!(server = %server.id, "cannot list DNS providers to reconcile: {e}");
			return;
		}
	};
	let held: Vec<proto::DnsHeld> = match client
		.json(Method::GET, "/v1/dns-providers", None::<&()>)
		.await
	{
		Ok(held) => held,
		Err(e) => {
			warn!(server = %server.id, "cannot list the DNS providers the server holds: {e}");
			return;
		}
	};
	for gone in held
		.iter()
		.filter(|h| !wanted.iter().any(|p| p.id.0 == h.id))
	{
		match client
			.send(Method::DELETE, &format!("/v1/dns-providers/{}", gone.id))
			.await
		{
			Ok(()) => tracing::info!(
				server = %server.id,
				provider = gone.id,
				"dropped credentials of a DNS provider that no longer exists"
			),
			Err(e) => warn!(server = %server.id, "cannot drop a deleted DNS provider: {e}"),
		}
	}
	let missing: Vec<DnsProvider> = wanted
		.into_iter()
		.filter(|p| {
			!held
				.iter()
				.any(|h| h.id == p.id.0 && h.version == p.version)
		})
		.collect();
	if missing.is_empty() {
		return;
	}
	match put_all(state, client, &missing).await {
		Ok(()) => tracing::info!(
			server = %server.id,
			providers = missing.len(),
			"sent DNS provider credentials the server did not hold"
		),
		Err(e) => warn!(server = %server.id, "cannot send DNS provider credentials: {e}"),
	}
}

/// Sends `providers` to every server whose agent serves `team`'s providers; a server that does not take them is
/// reported, not an error: the provider is saved either way, and `resend` repeats the call.
pub async fn push(state: &AppState, team: TeamId, providers: &[DnsProvider]) -> Vec<PushFailure> {
	let servers = match serving(&state.db, team).await {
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

/// Tells every server whose agent serves `team`'s providers to drop provider `id`.
pub async fn push_delete(state: &AppState, team: TeamId, id: DnsProviderId) -> Vec<PushFailure> {
	let Ok(servers) = serving(&state.db, team).await else {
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

/// Sends a server every provider its agent serves; for a server that was just installed or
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

/// Sends every server whose agent serves `team`'s providers what that agent serves, as [`for_server`] says:
/// for a server whose files are gone, or that was not reachable when a provider was saved.
pub async fn resend_team(state: &AppState, team: TeamId) -> Vec<PushFailure> {
	let Ok(servers) = serving(&state.db, team).await else {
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
