//! What an application's custom domains ask of the proxy that serves them: the hosts with their
//! certificates, the redirects and the access rules. The proxy is the application's own
//! server's, or its edge's (`crate::edge`).

use tracing::warn;

use proto::{AccessRules, DnsHost, PathRoute, WwwRedirect};

use super::run::failed;
use crate::applications::Application;
use crate::jobs::JobFailure;
use crate::servers::Server;
use crate::{domains, state::AppState};

/// The custom-domain half of a [`proto::Routing`].
#[derive(Debug, Clone)]
pub(crate) struct CustomRouting {
	pub https_hosts: Vec<String>,
	pub dns_hosts: Vec<DnsHost>,
	pub paths: Vec<PathRoute>,
	/// Hosts served through the server's Cloudflare Tunnel; Cloudflare holds their certificates.
	pub tunnel_hosts: Vec<String>,
	pub www: Vec<WwwRedirect>,
	pub access: Option<AccessRules>,
	/// The application is reachable only from inside: nothing is routed.
	pub internal_only: bool,
}

impl CustomRouting {
	/// Every custom host, once, in the order they are served: what the server that runs an
	/// edge-served application answers to.
	pub(crate) fn hosts(&self) -> Vec<String> {
		let mut hosts: Vec<String> = Vec::new();
		let all = self
			.https_hosts
			.iter()
			.cloned()
			.chain(self.dns_hosts.iter().map(|d| d.host.clone()))
			.chain(self.paths.iter().map(|p| p.host.clone()));
		for host in all {
			if !hosts.contains(&host) {
				hosts.push(host);
			}
		}
		hosts
	}
}

/// The hosts served through the Cloudflare Tunnel, and the domains left to the certificates. Only
/// the application's own server has the tunnel (an edge serves the hosts over HTTPS), and
/// podgate has no tunnel entrypoint yet.
fn split_tunneled(
	domains: Vec<domains::Domain>,
	application: &Application,
	proxy: &Server,
	podgate: bool,
) -> (Vec<String>, Vec<domains::Domain>) {
	let (tunneled, rest): (Vec<_>, Vec<_>) = domains.into_iter().partition(|d| d.via_tunnel);
	if proxy.id != application.server_id || tunneled.is_empty() {
		return (Vec::new(), rest);
	}
	if podgate {
		warn!(
			application = application.id.0,
			"the server runs podgate, which has no tunnel entrypoint yet: the tunneled domains are not routed"
		);
		return (Vec::new(), rest);
	}
	(tunneled.into_iter().map(|d| d.hostname).collect(), rest)
}

/// Loads the custom routing of `application` as the proxy of `proxy` serves it.
pub(crate) async fn custom_routing(
	state: &AppState,
	application: &Application,
	proxy: &Server,
) -> Result<CustomRouting, JobFailure> {
	let custom_domains = domains::list(&state.db, application.id)
		.await
		.map_err(|e| {
			tracing::error!("failed to load custom domains: {e}");
			failed("failed to load custom domains")
		})?;
	let podgate = state.config.ingress_for(proxy).proxy == proto::Proxy::Podgate;
	let (tunnel_hosts, custom_domains) =
		split_tunneled(custom_domains, application, proxy, podgate);
	let (https_hosts, dns_hosts, paths) = if state.config.acme_email.is_some() {
		let (under_path, whole): (Vec<_>, Vec<_>) = custom_domains
			.into_iter()
			.partition(|d| !d.path_prefix.is_empty());
		let (dns, http): (Vec<_>, Vec<_>) =
			whole.into_iter().partition(|d| d.dns_provider_id.is_some());
		(
			http.into_iter().map(|d| d.hostname).collect(),
			dns.into_iter()
				.filter_map(|d| {
					Some(DnsHost {
						host: d.hostname,
						provider: d.dns_provider_id?.0,
						cert: d.wildcard,
					})
				})
				.collect(),
			under_path
				.into_iter()
				.map(|d| PathRoute {
					host: d.hostname,
					prefix: d.path_prefix,
					strip: d.strip_prefix,
					provider: d.dns_provider_id.map(|p| p.0),
				})
				.collect::<Vec<_>>(),
		)
	} else {
		if !custom_domains.is_empty() {
			warn!(
				application = application.id.0,
				"application has custom domains but no ACME_EMAIL configured, serving HTTP only"
			);
		}
		(Vec::new(), Vec::new(), Vec::new())
	};
	// podgate's Docker labels cannot ask for the DNS-01 challenge yet (podoes/podgate#44): such a
	// host would be ordered over HTTP-01 and fail. The solvers are in place (#214).
	let (dns_hosts, paths) = if podgate
		&& (!dns_hosts.is_empty() || paths.iter().any(|p| p.provider.is_some()))
	{
		warn!(
			application = application.id.0,
			"the server runs podgate, whose labels cannot ask for DNS-01 yet (podgate#44): the domains are not routed"
		);
		(
			Vec::new(),
			paths.into_iter().filter(|p| p.provider.is_none()).collect(),
		)
	} else {
		(dns_hosts, paths)
	};
	// Internal-only takes the application off the ingress, the way an MCP server is.
	let access = crate::access_rules::for_deploy(&state.db, application.id)
		.await
		.map_err(|e| {
			tracing::error!("failed to load access rules: {e}");
			failed("failed to load the access rules")
		})?;
	// Hand-written labels are Traefik's. podgate translates its own, and leaves out a router
	// whose label it cannot, so they are not sent to it.
	let mut access = access;
	let www = if access.rules.as_ref().is_some_and(|r| r.redirect_www) {
		domains::free_counterparts(&state.db, &https_hosts)
			.await
			.map_err(|e| {
				tracing::error!("failed to check the www names: {e}");
				failed("failed to check the www names")
			})?
	} else {
		Vec::new()
	};
	if podgate
		&& let Some(rules) = access.rules.as_mut()
		&& !rules.raw_labels.is_empty()
	{
		warn!(
			application = application.id.0,
			"the server runs podgate: the hand-written Traefik labels of the application are not applied"
		);
		rules.raw_labels.clear();
		if rules.is_empty() {
			access.rules = None;
		}
	}
	Ok(CustomRouting {
		https_hosts,
		dns_hosts,
		paths,
		tunnel_hosts,
		www,
		access: access.rules,
		internal_only: access.internal_only,
	})
}
