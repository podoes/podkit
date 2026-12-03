//! Domain use cases shared by the JSON API and the web UI: authorize, then
//! scope, then validate, then touch the database.

use sqlx::PgPool;

use super::{Domain, HOSTNAME_CONSTRAINT, in_zones};
use crate::audit::{self, Diff, Target};
use crate::auth::permission::{Action, Resource, authorize};
use crate::db::is_unique_violation;
use crate::dns_providers::{self, DnsProvider};
use crate::error::{AppResult, ServerError};
use crate::ids::{ApplicationId, DnsProviderId, DomainId, ProjectId, TeamId, UserId};
use crate::{scope, validate};

/// Whether DNS provider `id` of `team` can prove `hostname` (a wildcard's `*.base` included) on
/// `server`: its zones hold the host, and no other provider of its kind already serves that
/// server's proxy, because the solvers read their credentials from the proxy's environment.
///
/// # Errors
/// `Validation` for an unknown provider or zones that do not hold the host, `Conflict` for a
/// second provider of one kind.
pub(crate) async fn check_provider(
	db: &PgPool,
	team: TeamId,
	server: &crate::servers::Server,
	hostname: &str,
	id: DnsProviderId,
) -> AppResult<DnsProvider> {
	let provider = dns_providers::find(db, team, id)
		.await?
		.ok_or_else(|| ServerError::Validation("unknown DNS provider".to_string()))?;
	if !in_zones(hostname, &provider.zones) {
		return Err(ServerError::Validation(format!(
			"the zones of DNS provider {} ({}) do not hold {hostname}",
			provider.name,
			provider.zones.join(", ")
		)));
	}
	let kind = provider.config.0.kind();
	// Not named: on the local server the other provider may be another team's.
	if dns_providers::in_use(db, server)
		.await?
		.iter()
		.any(|p| p.id != provider.id && p.config.0.kind() == kind)
	{
		return Err(ServerError::Conflict(format!(
			"another {} DNS provider already answers challenges on this server, and only one \
			of each kind can; use that one, or move its domains first",
			kind.as_str()
		)));
	}
	Ok(provider)
}

/// An application's custom domains and what a user needs to point DNS at it.
#[derive(Debug, Clone)]
pub struct DomainList {
	pub domains: Vec<Domain>,
	/// The team's DNS providers: the ones a domain can name, and what to call the ones it does.
	pub providers: Vec<DnsProvider>,
	/// Where a record for the hostname must point: the application's server.
	pub server_host: String,
}

/// Routes a custom hostname to an application; needs `create domain`. The
/// hostname is lower-cased. A hostname already routed anywhere on this
/// install is `DomainTaken`.
///
/// With `dns_provider` the certificate is proven over DNS-01 by that provider of the team, whose
/// zones must hold the host; a wildcard (`*.example.com`) can only be proven that way. Only one
/// provider of each kind can serve a server's proxy, because the solvers read their credentials
/// from the proxy's environment.
pub async fn create(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
	hostname: &str,
	dns_provider: Option<DnsProviderId>,
) -> AppResult<Domain> {
	authorize(db, user, team, Action::Create, Resource::Domain).await?;
	let app = scope::application(db, team, project, app).await?;

	let hostname = hostname.to_ascii_lowercase();
	let wildcard = hostname.starts_with("*.");
	if !validate::hostname(hostname.strip_prefix("*.").unwrap_or(&hostname)) {
		return Err(ServerError::Validation("invalid hostname".to_string()));
	}
	if wildcard && dns_provider.is_none() {
		return Err(ServerError::Validation(
			"a wildcard hostname is only proven over DNS: choose a DNS provider".to_string(),
		));
	}
	if let Some(id) = dns_provider {
		let server = scope::server(db, team, app.server_id).await?;
		check_provider(db, team, &server, &hostname, id).await?;
	}
	let domain = super::insert(db, app.id, &hostname, dns_provider, None)
		.await
		.map_err(|e| {
			if is_unique_violation(&e, HOSTNAME_CONSTRAINT) {
				ServerError::DomainTaken
			} else {
				e.into()
			}
		})?;
	audit::log(
		db,
		user,
		team,
		"domain.create",
		Target::new("domain", domain.id)
			.named(&hostname)
			.in_project(project),
		Diff::new()
			.set("application_id", app.id.0)
			.set("hostname", hostname.clone())
			.set("dns_provider_id", dns_provider.map(|p| p.0)),
	)
	.await;
	Ok(domain)
}

/// An application's custom domains, ordered by hostname, with the server's
/// address for the DNS instructions; needs `read domain`.
pub async fn list(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
) -> AppResult<DomainList> {
	authorize(db, user, team, Action::Read, Resource::Domain).await?;
	let app = scope::application(db, team, project, app).await?;
	let server = scope::server(db, team, app.server_id).await?;
	Ok(DomainList {
		domains: super::list(db, app.id).await?,
		providers: dns_providers::list(db, team).await?,
		server_host: server.hostname,
	})
}

/// Unroutes a custom domain of the application; needs `delete domain`.
pub async fn remove(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
	id: DomainId,
) -> AppResult<DomainId> {
	authorize(db, user, team, Action::Delete, Resource::Domain).await?;
	let app = scope::application(db, team, project, app).await?;
	if !super::delete(db, app.id, id).await? {
		return Err(ServerError::DomainNotFound);
	}
	audit::log(
		db,
		user,
		team,
		"domain.delete",
		Target::new("domain", id).in_project(project),
		Diff::new().set("application_id", app.id.0),
	)
	.await;
	Ok(id)
}
