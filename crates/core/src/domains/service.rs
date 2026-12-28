//! Domain use cases shared by the JSON API and the web UI: authorize, then
//! scope, then validate, then touch the database.

use sqlx::PgPool;

use super::{Domain, HOSTNAME_CONSTRAINT, in_zones, normalize_prefix};
use crate::applications::Application;
use crate::audit::{self, Diff, Target};
use crate::auth::permission::{Action, Resource, authorize};
use crate::cloudflare;
use crate::db::is_unique_violation;
use crate::dns_providers::{self, DnsProvider};
use crate::error::{AppResult, ServerError};
use crate::ids::{ApplicationId, DnsProviderId, DomainId, ProjectId, ServerId, TeamId, UserId};
use crate::state::AppState;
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
	/// The application's server has a Cloudflare Tunnel a domain can be served through.
	pub tunnel: bool,
}

/// What a user asks to route to an application.
#[derive(Debug, Clone, Copy, Default)]
pub struct NewDomain<'a> {
	/// `*.example.com` is a wildcard, which needs `dns_provider`.
	pub hostname: &'a str,
	/// The DNS provider that proves the certificate over DNS-01; `None` is HTTP-01.
	pub dns_provider: Option<DnsProviderId>,
	/// The path the application serves, as typed (`api`, `/api/`); empty is the whole host.
	pub path_prefix: &'a str,
	/// Whether the application sees the path without the prefix.
	pub strip_prefix: bool,
	/// Serve the host through the Cloudflare Tunnel of the application's server: a whole host
	/// with no DNS provider, in a zone of the tunnel's account. Cloudflare serves its HTTPS.
	pub via_tunnel: bool,
}

/// The tunnel a domain of `app` may be served through: the server has one, the domain is a whole
/// host with no DNS provider, the application is not served from another server's edge, and no
/// access rule is keyed on the caller's address, which is `cloudflared`'s from where Traefik sits.
async fn tunnel_route(
	s: &AppState,
	app: &Application,
	whole_host: bool,
) -> AppResult<cloudflare::service::Route> {
	if !whole_host {
		return Err(ServerError::Validation(
			"A domain served through the tunnel is a whole host with no DNS provider and no path: Cloudflare serves its certificate."
				.to_string(),
		));
	}
	if crate::edge::edge_server(&s.db, app).await?.is_some() {
		return Err(ServerError::Validation(
			"An application served from another server's edge cannot use the tunnel of its own server."
				.to_string(),
		));
	}
	let route = cloudflare::service::route(s, &s.db, app.server_id)
		.await?
		.ok_or_else(|| {
			ServerError::Validation(
				"The application's server has no Cloudflare Tunnel; turn it on in the server's settings."
					.to_string(),
			)
		})?;
	if crate::access_rules::rules(&s.db, app.id)
		.await?
		.is_some_and(|r| r.keyed_on_address())
	{
		return Err(ServerError::Validation(
			cloudflare::ADDRESS_RULES_REFUSED.to_string(),
		));
	}
	Ok(route)
}

/// Refuses what is no hostname, and a wildcard that no DNS provider proves.
fn check_name(hostname: &str, dns_provider: Option<DnsProviderId>) -> AppResult<()> {
	let base = hostname.strip_prefix("*.");
	if !validate::hostname(base.unwrap_or(hostname)) {
		return Err(ServerError::Validation("invalid hostname".to_string()));
	}
	if base.is_some() && dns_provider.is_none() {
		return Err(ServerError::Validation(
			"a wildcard hostname is only proven over DNS: choose a DNS provider".to_string(),
		));
	}
	Ok(())
}

/// Refuses a route beside the ones `hostname` has, all of applications of one team: one route per
/// path, all to one server, with the certificate proven one way.
async fn check_routes(
	conn: &mut sqlx::PgConnection,
	server: ServerId,
	hostname: &str,
	prefix: &str,
	dns_provider: Option<DnsProviderId>,
	via_tunnel: bool,
) -> AppResult<()> {
	let others: Vec<(i64, Option<i64>, String, bool)> = sqlx::query_as(
		"SELECT a.server_id, d.dns_provider_id, d.path_prefix, d.via_tunnel
		FROM custom_domains d
		JOIN applications a ON a.id = d.application_id
		WHERE d.hostname = $1",
	)
	.bind(hostname)
	.fetch_all(conn)
	.await?;
	if others.iter().any(|o| o.2 == prefix) {
		return Err(ServerError::DomainTaken);
	}
	if others
		.iter()
		.any(|o| o.0 != server.0 || o.1 != dns_provider.map(|p| p.0))
		|| others.iter().any(|o| o.3 != via_tunnel)
		|| (via_tunnel && !others.is_empty())
	{
		return Err(ServerError::Conflict(
			"the host has other routes: all of them must go to the same server and prove the \
			certificate the same way"
				.to_string(),
		));
	}
	Ok(())
}

/// Whether `claimant` may be given the whole of `hostname`, with a certificate over HTTP-01, on
/// `server`. Nothing is claimed, so the change itself checks again.
///
/// # Errors
/// What [`create`] and a stack's `set_domain` refuse a hostname with.
pub(crate) async fn check_new(
	db: &PgPool,
	team: TeamId,
	server: ServerId,
	hostname: &str,
	claimant: super::Claimant,
) -> AppResult<()> {
	check_name(hostname, None)?;
	let mut conn = db.acquire().await?;
	super::check_host(db, &mut conn, team, server, hostname, claimant).await?;
	if matches!(claimant, super::Claimant::Application(_)) {
		check_routes(&mut conn, server, hostname, "", None, false).await?;
	}
	Ok(())
}

/// Routes a custom hostname, or a path under it, to an application; needs `create domain`. The
/// hostname is lower-cased. A hostname (and prefix) already routed anywhere on this install is
/// `DomainTaken`.
///
/// With `dns_provider` the certificate is proven over DNS-01 by that provider of the team, whose
/// zones must hold the host; a wildcard (`*.example.com`) can only be proven that way. Only one
/// provider of each kind can serve a server's proxy, because the solvers read their credentials
/// from the proxy's environment.
///
/// With a path prefix several applications can share one host (`example.com/api` and
/// `example.com/`), when they are the same team's, on the same server, and the host's
/// certificate is proven the same way for all of them: another team's route on the host would
/// otherwise let it take over a path of yours. The longest matching prefix serves a request, so
/// `/api/v1` beside `/api` is not a conflict; the same host and prefix is.
#[allow(
	clippy::too_many_lines,
	reason = "one block per step of the transaction"
)]
pub async fn create(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
	input: &NewDomain<'_>,
) -> AppResult<Domain> {
	let db = &s.db;
	authorize(db, user, team, Action::Create, Resource::Domain).await?;
	let app = scope::application(db, team, project, app).await?;
	let publishes = crate::policies::service::Exposure {
		publishes: true,
		..crate::policies::service::Exposure::default()
	};
	crate::policies::service::check_exposure(&mut *db.acquire().await?, team, app.id, publishes)
		.await?;

	let dns_provider = input.dns_provider;
	let hostname = input.hostname.to_ascii_lowercase();
	let prefix =
		normalize_prefix(input.path_prefix).map_err(|e| ServerError::Validation(e.to_string()))?;
	let wildcard = hostname.starts_with("*.");
	if wildcard && !prefix.is_empty() {
		return Err(ServerError::Validation(
			"a wildcard hostname serves the whole host: a path prefix needs an exact host"
				.to_string(),
		));
	}
	if input.strip_prefix && prefix.is_empty() {
		return Err(ServerError::Validation(
			"strip prefix needs a path prefix".to_string(),
		));
	}
	check_name(&hostname, dns_provider)?;
	if let Some(id) = dns_provider {
		let server = scope::resource_server(db, team, app.server_id).await?;
		check_provider(db, team, &server, &hostname, id).await?;
	}
	let tunnel = if input.via_tunnel {
		Some(
			tunnel_route(
				s,
				&app,
				!wildcard && dns_provider.is_none() && prefix.is_empty(),
			)
			.await?,
		)
	} else {
		None
	};
	let mut tx = db.begin().await?;
	// Routes of one host are checked against each other: one at a time.
	super::claim_host(
		db,
		&mut tx,
		team,
		app.server_id,
		&hostname,
		super::Claimant::Application(app.id),
	)
	.await?;
	check_routes(
		&mut tx,
		app.server_id,
		&hostname,
		&prefix,
		dns_provider,
		input.via_tunnel,
	)
	.await?;
	// Before the row, so a Cloudflare failure stores nothing.
	if let Some(route) = &tunnel {
		let mut hosts = cloudflare::tunnel_hosts(&mut *tx, app.server_id).await?;
		hosts.push(hostname.clone());
		hosts.sort();
		hosts.dedup();
		route.add(s, &hostname, &hosts).await?;
	}
	let domain = super::insert_routed(
		&mut *tx,
		app.id,
		&hostname,
		dns_provider,
		None,
		(&prefix, input.strip_prefix),
		input.via_tunnel,
	)
	.await
	.map_err(|e| {
		if is_unique_violation(&e, HOSTNAME_CONSTRAINT) {
			ServerError::DomainTaken
		} else {
			e.into()
		}
	})?;
	tx.commit().await?;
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
			.set("path_prefix", prefix)
			.set("strip_prefix", input.strip_prefix)
			.set("dns_provider_id", dns_provider.map(|p| p.0))
			.set("via_tunnel", input.via_tunnel),
	)
	.await;
	Ok(domain)
}

/// The hostname of route `id` of `from`, once it may be pointed at `to`.
async fn movable(
	s: &AppState,
	from: &Application,
	to: &Application,
	id: DomainId,
) -> AppResult<String> {
	let row: Option<(String, bool, bool)> = sqlx::query_as(
		"SELECT hostname::TEXT, via_tunnel, wildcard IS NOT NULL FROM custom_domains
		WHERE id = $1 AND application_id = $2",
	)
	.bind(id)
	.bind(from.id)
	.fetch_optional(&s.db)
	.await?;
	let (hostname, via_tunnel, preview) = row.ok_or(ServerError::DomainNotFound)?;
	let refused = |why: &str| Err(ServerError::Validation(why.to_string()));
	if preview {
		return refused("A preview's hostname belongs to its preview.");
	}
	if from.id == to.id {
		return refused("The domain already points at that application.");
	}
	if from.environment_id != to.environment_id {
		return refused("A domain stays inside one environment.");
	}
	if from.server_id != to.server_id {
		return refused(
			"That application runs on another server, and the domain's DNS record points at this one.",
		);
	}
	// The edge holds certificates and access rules by application, and would send requests to
	// the new one before it answers.
	if crate::edge::edge_server(&s.db, from).await?.is_some()
		|| crate::edge::edge_server(&s.db, to).await?.is_some()
	{
		return refused(
			"An application served from another server's edge keeps its domains: add and remove them on its page.",
		);
	}
	if via_tunnel {
		tunnel_route(s, to, true).await?;
	}
	Ok(hostname)
}

/// Points the route `id` of application `from` at application `to` of the same environment and
/// server, keeping the hostname and so its certificate; needs `update domain`. Nothing is
/// redeployed here: `to` answers from its next deploy, and `from` keeps answering until that
/// deployment runs ([`super::release_moved`]).
pub async fn repoint(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: DomainId,
	from: ApplicationId,
	to: ApplicationId,
) -> AppResult<()> {
	let db = &s.db;
	authorize(db, user, team, Action::Update, Resource::Domain).await?;
	let from = scope::application(db, team, project, from).await?;
	let to = scope::application(db, team, project, to).await?;
	let hostname = movable(s, &from, &to, id).await?;

	let mut tx = db.begin().await?;
	// The same locks as [`create`], then the application rows in id order.
	super::lock_host(&mut tx, &hostname).await?;
	let apps: Vec<bool> = sqlx::query_scalar(
		"SELECT COALESCE(deleting_since > NOW() - INTERVAL '10 minutes', FALSE)
		FROM applications WHERE id IN ($1, $2) ORDER BY id FOR UPDATE",
	)
	.bind(from.id)
	.bind(to.id)
	.fetch_all(&mut *tx)
	.await?;
	if apps.len() != 2 || apps.contains(&true) {
		return Err(ServerError::Conflict(
			"One of the applications is being deleted.".to_string(),
		));
	}
	for app in [from.id, to.id] {
		if crate::moves::moving(&mut *tx, app).await? {
			return Err(ServerError::Conflict(
				"One of the applications is being moved. Try again when the move is done."
					.to_string(),
			));
		}
	}
	if !hostname.starts_with("*.")
		&& super::is_taken_by_www_redirect(&mut *tx, to.id, &hostname).await?
	{
		return Err(ServerError::DomainTaken);
	}
	// `moved_from` is whoever still serves it: the first of a chain of moves that never ran,
	// nobody once it is back there or if that one has nothing running.
	let moved = sqlx::query(
		"UPDATE custom_domains SET application_id = $3, moved_from = CASE
			WHEN moved_from = $3 THEN NULL
			ELSE COALESCE(moved_from, (SELECT $2 WHERE EXISTS (
				SELECT 1 FROM deployments WHERE application_id = $2 AND status = 'running')))
			END
		WHERE id = $1 AND application_id = $2",
	)
	.bind(id)
	.bind(from.id)
	.bind(to.id)
	.execute(&mut *tx)
	.await?;
	if moved.rows_affected() == 0 {
		return Err(ServerError::DomainNotFound);
	}
	tx.commit().await?;
	audit::log(
		db,
		user,
		team,
		"domain.move",
		Target::new("domain", id)
			.named(&hostname)
			.in_project(project),
		Diff::new().changed("application_id", from.id.0, to.id.0),
	)
	.await;
	Ok(())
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
	let server = scope::resource_server(db, team, app.server_id).await?;
	// The domains point at the edge when another server answers for the application.
	let edge = crate::edge::edge_server(db, &app).await?;
	Ok(DomainList {
		domains: super::list(db, app.id).await?,
		providers: dns_providers::list(db, team).await?,
		tunnel: edge.is_none() && cloudflare::tunnel_of(db, server.id).await?.is_some(),
		server_host: edge.unwrap_or(server).hostname,
	})
}

/// One route of a hostname: the path it serves and the application that answers it.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct HostRoute {
	pub domain_id: DomainId,
	pub project_id: ProjectId,
	pub application_id: ApplicationId,
	pub application: String,
	pub path_prefix: String,
	pub strip_prefix: bool,
}

/// Every route of `hostname` among the team's applications, the whole host first; needs
/// `read domain`. Only one team can hold a hostname, but the filter is kept: a route of another
/// team must never be named here.
pub async fn routes_of_host(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	hostname: &str,
) -> AppResult<Vec<HostRoute>> {
	authorize(db, user, team, Action::Read, Resource::Domain).await?;
	Ok(sqlx::query_as(
		"SELECT d.id AS domain_id, p.id AS project_id, a.id AS application_id,
			a.name AS application, d.path_prefix, d.strip_prefix
		FROM custom_domains d
		JOIN applications a ON a.id = d.application_id
		JOIN projects p ON p.id = a.project_id
		WHERE d.hostname = $1 AND p.team_id = $2
		ORDER BY d.path_prefix",
	)
	.bind(hostname)
	.bind(team)
	.fetch_all(db)
	.await?)
}

/// Unroutes a custom domain of the application; needs `delete domain`.
pub async fn remove(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
	id: DomainId,
) -> AppResult<DomainId> {
	let db = &s.db;
	authorize(db, user, team, Action::Delete, Resource::Domain).await?;
	let app = scope::application(db, team, project, app).await?;
	let tunneled: Option<String> = sqlx::query_scalar(
		"SELECT hostname FROM custom_domains WHERE id = $1 AND application_id = $2 AND via_tunnel",
	)
	.bind(id)
	.bind(app.id)
	.fetch_optional(db)
	.await?;
	// Cloudflare first: when it refuses, the domain stays and can be removed again.
	if let Some(host) = tunneled
		&& let Some(route) = cloudflare::service::route(s, db, app.server_id).await?
	{
		let hosts: Vec<String> = cloudflare::tunnel_hosts(db, app.server_id)
			.await?
			.into_iter()
			.filter(|h| *h != host)
			.collect();
		route.remove(s, &host, &hosts).await?;
	}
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
