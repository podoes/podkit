use super::*;
use proto::names;

fn host_rule(hosts: &[String]) -> String {
	hosts
		.iter()
		.map(|h| format!("Host(`{h}`)"))
		.collect::<Vec<_>>()
		.join(" || ")
}

/// Docker-provider labels that route `http_hosts` on the `web` entrypoint to
/// `container_port`. Router and service names are keyed by `service`, so
/// containers of one service (during a rolling swap) share a load balancer.
#[must_use]
pub fn routing_labels(
	service: &str,
	http_hosts: &[String],
	container_port: u16,
) -> Vec<(String, String)> {
	let mut labels = vec![
		("traefik.enable".to_string(), "true".to_string()),
		(
			format!("traefik.http.services.{service}.loadbalancer.server.port"),
			container_port.to_string(),
		),
	];
	if !http_hosts.is_empty() {
		labels.push((
			format!("traefik.http.routers.{service}.rule"),
			host_rule(http_hosts),
		));
		labels.push((
			format!("traefik.http.routers.{service}.entrypoints"),
			"web".to_string(),
		));
		labels.push((
			format!("traefik.http.routers.{service}.service"),
			service.to_string(),
		));
	}
	labels
}

/// Labels that make Traefik try the next replica when one does not answer: a killed or
/// restarting container refuses the connection until Traefik's provider notices it is gone,
/// and the retry middleware sends such a request to another server of the service instead of
/// failing it (<https://doc.traefik.io/traefik/middlewares/http/retry/>: the request is
/// retried when no response came back, on the next server). `routers` are the routers of the
/// service it covers: the plain one, the HTTPS ones ([`secure_routers`]), the private ones
/// ([`edge_routers`]).
#[must_use]
pub fn retry_labels(service: &str, routers: &[String]) -> Vec<(String, String)> {
	let middleware = format!("{service}-retry");
	let mut labels = vec![(
		format!("traefik.http.middlewares.{middleware}.retry.attempts"),
		REPLICA_RETRIES.to_string(),
	)];
	for router in routers {
		labels.push((
			format!("traefik.http.routers.{router}.middlewares"),
			middleware.clone(),
		));
	}
	labels
}

/// The routers of `edge_hosts` on the private entrypoint: `{service}-edge` for the exact hosts
/// and `{service}-edge-wild` for the wildcards.
#[must_use]
pub fn edge_routers(service: &str, edge_hosts: &[String]) -> Vec<String> {
	let (wild, exact): (Vec<_>, Vec<_>) = edge_hosts.iter().partition(|h| h.starts_with("*."));
	let mut routers = Vec::new();
	if !exact.is_empty() {
		routers.push(format!("{service}-edge"));
	}
	if !wild.is_empty() {
		routers.push(format!("{service}-edge-wild"));
	}
	routers
}

/// The router of `tunnel_hosts` on the tunnel entrypoint: `{service}-tunnel`.
#[must_use]
pub fn tunnel_routers(service: &str, tunnel_hosts: &[String]) -> Vec<String> {
	if tunnel_hosts.is_empty() {
		Vec::new()
	} else {
		vec![format!("{service}-tunnel")]
	}
}

/// Labels for the router [`tunnel_routers`] names: the hosts Cloudflare forwards through the
/// tunnel, on the tunnel entrypoint, with no TLS and no certificate resolver (Cloudflare serves
/// https) and no redirect to it. They share the service of [`routing_labels`], and the access
/// middlewares of the service attach to the router like the HTTPS ones.
#[must_use]
pub fn tunnel_labels(service: &str, tunnel_hosts: &[String]) -> Vec<(String, String)> {
	let Some(router) = tunnel_routers(service, tunnel_hosts).pop() else {
		return Vec::new();
	};
	[
		("rule", host_rule(tunnel_hosts)),
		("entrypoints", TUNNEL_ENTRYPOINT.to_string()),
		("service", service.to_string()),
	]
	.into_iter()
	.map(|(key, value)| (format!("traefik.http.routers.{router}.{key}"), value))
	.collect()
}

/// Labels for the routers [`edge_routers`] names: the hosts the proxy of another server forwards
/// here, on the private entrypoint, with no TLS and no certificate resolver (that proxy holds
/// them) and none of the access rules (it applies them). They share the service of
/// [`routing_labels`]. A wildcard router has the lowest priority, so it never outranks the exact
/// host of another application under the same zone, whose rule is shorter.
#[must_use]
pub fn edge_labels(service: &str, edge_hosts: &[String]) -> Vec<(String, String)> {
	let mut labels = Vec::new();
	for (router, wild) in [
		(format!("{service}-edge"), false),
		(format!("{service}-edge-wild"), true),
	] {
		let hosts: Vec<&str> = edge_hosts
			.iter()
			.map(String::as_str)
			.filter(|h| h.starts_with("*.") == wild)
			.collect();
		if hosts.is_empty() {
			continue;
		}
		let rule = hosts
			.iter()
			.map(|h| host_matcher(h))
			.collect::<Vec<_>>()
			.join(" || ");
		for (key, value) in [
			("rule", rule),
			("entrypoints", PRIVATE_ENTRYPOINT.to_string()),
			("service", service.to_string()),
		] {
			labels.push((format!("traefik.http.routers.{router}.{key}"), value));
		}
		if wild {
			labels.push((
				format!("traefik.http.routers.{router}.priority"),
				"1".to_string(),
			));
		}
	}
	labels
}

/// Whether `host` is a DNS name a router rule may name: dot-separated labels of letters, digits
/// and hyphens, and with `wildcard` a leading `*.`.
#[must_use]
pub(crate) fn valid_host(host: &str, wildcard: bool) -> bool {
	let name = if wildcard {
		host.strip_prefix("*.").unwrap_or(host)
	} else {
		host
	};
	host.len() <= 253
		&& name.split('.').all(|label| {
			!label.is_empty()
				&& label.len() <= 63
				&& !label.starts_with('-')
				&& !label.ends_with('-')
				&& label
					.bytes()
					.all(|b| b.is_ascii_alphanumeric() || b == b'-')
		})
}

/// Attempts per request over the replicas of a service (the first try included).
const REPLICA_RETRIES: u32 = 3;

/// How long Traefik waits for a connection to a server before it counts as failed.
pub(super) const DIAL_TIMEOUT_MS: u64 = 500;

/// The `podgate.dial_timeout_secs` of a routed container: how long podgate waits for a connection
/// to a stopped container, whose network is gone, before `retry` sends the request elsewhere.
pub(crate) const PODGATE_DIAL_TIMEOUT_SECS: u64 = 1;

/// What the retries of one request wait between attempts, added up (Traefik's retry middleware
/// backs off from 100 ms), with room for the requests that start late.
const RETRY_BACKOFF_MS: u64 = 500;

/// The longest a request with every attempt hitting a dead server can take to fail, and so how
/// long a replica must have been gone from Traefik's servers before the next one stops.
#[must_use]
pub(crate) fn retry_span() -> Duration {
	Duration::from_millis(DIAL_TIMEOUT_MS * u64::from(REPLICA_RETRIES) + RETRY_BACKOFF_MS)
}

/// Labels that pin a client to one replica: Traefik sets a cookie on the first response
/// and routes by it afterwards. The label names follow the docker provider's flattening of
/// `http.services.<name>.loadBalancer.sticky.cookie.{name,httpOnly,sameSite}`
/// (<https://doc.traefik.io/traefik/routing/services/#sticky-sessions>). The cookie is
/// not `secure`: podkit works over plain HTTP, and a secure cookie would never come back.
#[must_use]
pub fn sticky_labels(service: &str) -> Vec<(String, String)> {
	let base = format!("traefik.http.services.{service}.loadbalancer.sticky.cookie");
	vec![
		(format!("{base}.name"), names::service(service)),
		(format!("{base}.httponly"), "true".to_string()),
		(format!("{base}.samesite"), "lax".to_string()),
	]
}

/// How a DNS-01 host gets its certificate.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DnsCert {
	/// A certificate of its own, named by the host.
	Exact,
	/// A wildcard certificate that exists apart from it (`DnsHost::cert`).
	Covered,
	/// The host is the wildcard.
	Wildcard,
}

/// One router of DNS-01 hosts.
struct DnsRouter<'a> {
	name: String,
	provider: i64,
	kind: DnsCert,
	hosts: Vec<&'a str>,
	/// The certificates the router names in `tls.domains`: the wildcards themselves, or the ones
	/// that cover its hosts. None for an exact host, whose rule names its certificate.
	certs: Vec<&'a str>,
}

impl DnsRouter<'_> {
	/// The Traefik rule: `Host` per exact host, or per wildcard `*.base` the `HostRegexp` of
	/// every single label under it. Traefik infers a certificate from `Host` only, so the other
	/// routers name theirs in `tls.domains`.
	fn rule(&self) -> String {
		self.hosts
			.iter()
			.map(|host| host_matcher(host))
			.collect::<Vec<_>>()
			.join(" || ")
	}
}

/// The routers of `dns_hosts`: per provider, one for the exact hosts, one for those a wildcard
/// certificate covers, and one for wildcards. They are apart because Traefik ranks routers by the
/// length of their rule, and a wildcard's `HostRegexp` is longer than another application's
/// `Host`: the wildcards get the lowest priority, so an exact host under the same zone always
/// wins; and because a router's `tls.domains` apply to all its hosts.
fn dns_routers<'a>(service: &str, dns_hosts: &'a [DnsHost]) -> Vec<DnsRouter<'a>> {
	let mut providers: Vec<i64> = dns_hosts.iter().map(|d| d.provider).collect();
	providers.sort_unstable();
	providers.dedup();
	let kind_of = |d: &DnsHost| {
		if d.host.starts_with("*.") {
			DnsCert::Wildcard
		} else if d.cert.is_some() {
			DnsCert::Covered
		} else {
			DnsCert::Exact
		}
	};
	let mut routers = Vec::new();
	for provider in providers {
		for (kind, suffix) in [
			(DnsCert::Exact, ""),
			(DnsCert::Covered, "-cert"),
			(DnsCert::Wildcard, "-wild"),
		] {
			let members: Vec<&DnsHost> = dns_hosts
				.iter()
				.filter(|d| d.provider == provider && kind_of(d) == kind)
				.collect();
			if members.is_empty() {
				continue;
			}
			let mut certs: Vec<&str> = members
				.iter()
				.filter_map(|d| match kind {
					DnsCert::Exact => None,
					DnsCert::Covered => d.cert.as_deref(),
					DnsCert::Wildcard => Some(d.host.as_str()),
				})
				.collect();
			certs.sort_unstable();
			certs.dedup();
			routers.push(DnsRouter {
				name: format!("{service}-secure-dns{provider}{suffix}"),
				provider,
				kind,
				hosts: members.iter().map(|d| d.host.as_str()).collect(),
				certs,
			});
		}
	}
	routers
}

/// The HTTPS routers of `service`: `{service}-secure` for hosts proven over HTTP-01, and per DNS
/// provider `{service}-secure-dns{id}` (exact hosts), `-cert` (hosts a wildcard certificate
/// covers) and `-wild` (wildcards). Middlewares attach to each.
#[must_use]
pub fn secure_routers(service: &str, https_hosts: &[String], dns_hosts: &[DnsHost]) -> Vec<String> {
	let mut routers = Vec::new();
	if !https_hosts.is_empty() {
		routers.push(format!("{service}-secure"));
	}
	routers.extend(dns_routers(service, dns_hosts).into_iter().map(|r| r.name));
	routers
}

/// Labels for the HTTPS routers over `https_hosts` (resolver `le`, HTTP-01) and `dns_hosts` (the
/// resolver of each host's provider, `le-dns-<id>`), sharing the backend service of
/// [`routing_labels`]. No hosts, no labels. Needs Traefik started with an ACME email, which
/// defines the resolvers.
#[must_use]
pub fn secure_routing_labels(
	service: &str,
	https_hosts: &[String],
	dns_hosts: &[DnsHost],
) -> Vec<(String, String)> {
	let router_labels = |router: &str, rule: String, resolver: String| {
		vec![
			(format!("traefik.http.routers.{router}.rule"), rule),
			(
				format!("traefik.http.routers.{router}.entrypoints"),
				"websecure".to_string(),
			),
			(
				format!("traefik.http.routers.{router}.tls"),
				"true".to_string(),
			),
			(
				format!("traefik.http.routers.{router}.tls.certresolver"),
				resolver,
			),
			(
				format!("traefik.http.routers.{router}.service"),
				service.to_string(),
			),
		]
	};
	let mut labels = Vec::new();
	if !https_hosts.is_empty() {
		labels.extend(router_labels(
			&format!("{service}-secure"),
			host_rule(https_hosts),
			"le".to_string(),
		));
	}
	for router in dns_routers(service, dns_hosts) {
		labels.extend(router_labels(
			&router.name,
			router.rule(),
			format!("le-dns-{}", router.provider),
		));
		if router.kind == DnsCert::Wildcard {
			labels.push((
				format!("traefik.http.routers.{}.priority", router.name),
				"1".to_string(),
			));
		}
		for (i, cert) in router.certs.iter().enumerate() {
			labels.push((
				format!("traefik.http.routers.{}.tls.domains[{i}].main", router.name),
				(*cert).to_string(),
			));
		}
	}
	labels
}

/// Whether `routing` has a host whose certificate a DNS provider proves. podgate's challenge is
/// one setting per application, so one such host makes it DNS-01 for the whole application.
fn needs_dns01(routing: &proto::Routing) -> bool {
	!routing.dns_hosts.is_empty() || routing.paths.iter().any(|p| p.provider.is_some())
}

/// Turns the Traefik labels of `routing` into ones podgate takes: it reads no `tls.domains`
/// (it orders the hosts of the application it routes), and it needs `podgate.tls.challenge` to
/// order over DNS-01, which one host proven by a DNS provider asks for the whole application.
pub fn adapt_labels_for_podgate(labels: &mut Vec<(String, String)>, routing: &proto::Routing) {
	labels.retain(|(key, _)| !key.contains(".tls.domains["));
	for (key, value) in labels.iter_mut() {
		if key.rsplit('.').next() == Some("rule") {
			*value = wildcards_as_hosts(value);
		}
	}
	if needs_dns01(routing) {
		labels.push(("podgate.tls".to_string(), "acme".to_string()));
		labels.push(("podgate.tls.challenge".to_string(), "dns-01".to_string()));
	}
}

/// The labels that make podgate hold requests for an application that sleeps when idle, and
/// tell the agent which containers it may stop (`podgate_events`).
#[must_use]
pub fn sleep_labels(sleep: proto::Sleep) -> Vec<(String, String)> {
	vec![
		(
			crate::podgate_events::IDLE_LABEL.to_string(),
			sleep.idle_secs.to_string(),
		),
		(
			"podgate.scale_to_zero.wake_timeout_secs".to_string(),
			sleep.wake_timeout_secs.to_string(),
		),
	]
}

/// Refuses sleeping where it cannot work: only podgate holds a request while the container
/// starts, a service with no route has no request to wake it, and the copies of a replicated
/// service are woken together or not at all.
///
/// # Errors
/// The spec asks for sleep and something above is not so.
pub fn validate_sleep(spec: &proto::DeploySpec) -> Result<(), String> {
	let Some(sleep) = spec.sleep else {
		return Ok(());
	};
	if spec.ingress.proxy != Proxy::Podgate {
		return Err("Sleeping when idle needs podgate on this server.".to_string());
	}
	if spec.routing.is_none() {
		return Err("Sleeping when idle needs a routed service.".to_string());
	}
	if spec.replicas.is_some_and(|r| r.count > 1) {
		return Err("Sleeping when idle needs one replica.".to_string());
	}
	if sleep.idle_secs == 0 || !(1..=3600).contains(&sleep.wake_timeout_secs) {
		return Err(
			"The idle time is at least 1 second and the wake timeout 1 to 3600 seconds."
				.to_string(),
		);
	}
	Ok(())
}

/// `rule` with each [`host_matcher`] wildcard (`HostRegexp(`^[^.]+\.example\.com$`)`) written as
/// podgate's `Host(`*.example.com`)`: it takes a regular expression for a rule that matches every
/// host nobody claims, and refuses it.
fn wildcards_as_hosts(rule: &str) -> String {
	const OPEN: &str = "HostRegexp(`^[^.]+\\.";
	const CLOSE: &str = "$`)";
	let mut out = String::new();
	let mut rest = rule;
	while let Some(start) = rest.find(OPEN) {
		let after = &rest[start + OPEN.len()..];
		let Some(end) = after.find(CLOSE) else { break };
		out.push_str(&rest[..start]);
		let base = after[..end].replace("\\.", ".");
		let _ = write!(out, "Host(`*.{base}`)");
		rest = &after[end + CLOSE.len()..];
	}
	out.push_str(rest);
	out
}

/// How many hosts podgate lets a DNS-01 application order in one certificate (one pending
/// challenge each).
const PODGATE_DNS01_MAX_HOSTS: usize = 4;

/// podgate quarantines a DNS-01 application whose hosts lie outside the zones of the DNS
/// providers, or are more than four: it would route nothing. Refuse such a deployment here instead,
/// naming the host. The application orders every host it routes over DNS-01 (the generated
/// address is only claimed, over HTTP: `podgate::acme_dns_zones` lists its zone).
///
/// # Errors
/// `ingress` runs podgate and `routing` asks for DNS-01 with a host outside every zone, or with
/// too many hosts.
pub fn validate_podgate_dns01(ingress: &Ingress, routing: &proto::Routing) -> Result<(), String> {
	if ingress.proxy != Proxy::Podgate || !needs_dns01(routing) {
		return Ok(());
	}
	let ordered: Vec<&str> = routing
		.https_hosts
		.iter()
		.chain(routing.dns_hosts.iter().map(|d| &d.host))
		.chain(routing.paths.iter().map(|p| &p.host))
		.chain(routing.www.iter().map(|w| &w.from))
		.map(String::as_str)
		.collect();
	let in_zone = |host: &str| {
		let name = host.strip_prefix("*.").unwrap_or(host).to_ascii_lowercase();
		ingress
			.dns
			.iter()
			.flat_map(|r| &r.zones)
			.any(|z| name == *z || name.ends_with(&format!(".{z}")))
	};
	if let Some(host) = ordered.iter().find(|h| !in_zone(h)) {
		return Err(format!(
			"podgate orders every host of an application over DNS-01 once one host needs it, and {host} is outside the zones of the DNS providers"
		));
	}
	let mut hosts: Vec<&str> = ordered
		.into_iter()
		.chain(routing.http_hosts.iter().map(String::as_str))
		.collect();
	hosts.sort_unstable();
	hosts.dedup();
	if hosts.len() > PODGATE_DNS01_MAX_HOSTS {
		return Err(format!(
			"podgate orders at most {PODGATE_DNS01_MAX_HOSTS} hosts of an application over DNS-01, and this one routes {}",
			hosts.len()
		));
	}
	Ok(())
}

/// Added to the length of a path router's rule for its priority. Traefik ranks routers by rule
/// length, so a host's own router (`Host(a) || Host(b)`) could outrank a path under one of its
/// hosts; a path router always wins over the routers that serve the whole host, and a longer
/// prefix over a shorter one. shortcut: a host-only router with a rule over 10000 characters
/// (about 300 hosts) would outrank a path router; no one has that many hosts on one application.
pub(super) const PATH_PRIORITY: usize = 10_000;

/// The HTTPS routers of `paths`, one each: `{service}-secure-path{i}`.
#[must_use]
pub fn path_routers(service: &str, paths: &[PathRoute]) -> Vec<String> {
	(0..paths.len())
		.map(|i| format!("{service}-secure-path{i}"))
		.collect()
}

/// The rule and priority of the router of `path`, on `websecure` and for its redirect on `web`
/// alike: the same on both, so they are disjoint from the routers of other applications on the
/// host exactly when the HTTPS ones are.
pub(super) fn path_rule(path: &PathRoute) -> (String, String) {
	let rule = format!(
		"Host(`{}`) && (Path(`{prefix}`) || PathPrefix(`{prefix}/`))",
		path.host,
		prefix = path.prefix
	);
	let priority = (PATH_PRIORITY + rule.len()).to_string();
	(rule, priority)
}

/// Labels for the HTTPS router of each of `paths`: the host and the path (`/api` itself or
/// anything below `/api/`, not `/apix`), at a priority above the host's own routers, with a
/// strip-prefix middleware when the service should not see the prefix. The certificate comes
/// from the resolver of its provider, or HTTP-01 (`le`).
///
/// The strip middleware is the last of a router's chain: [`merge_router_middlewares`] appends it
/// after the retry and access middlewares, which then see the original path.
#[must_use]
pub fn path_labels(service: &str, paths: &[PathRoute]) -> Vec<(String, String)> {
	let mut labels = Vec::new();
	for (router, path) in path_routers(service, paths).iter().zip(paths) {
		let (rule, priority) = path_rule(path);
		let resolver = path
			.provider
			.map_or_else(|| "le".to_string(), |id| format!("le-dns-{id}"));
		for (key, value) in [
			("rule", rule),
			("entrypoints", "websecure".to_string()),
			("tls", "true".to_string()),
			("tls.certresolver", resolver),
			("service", service.to_string()),
			("priority", priority),
		] {
			labels.push((format!("traefik.http.routers.{router}.{key}"), value));
		}
		if path.strip {
			let middleware = format!("{router}-strip");
			labels.push((
				format!("traefik.http.middlewares.{middleware}.stripprefix.prefixes"),
				path.prefix.clone(),
			));
			labels.push((
				format!("traefik.http.routers.{router}.middlewares"),
				middleware,
			));
		}
		if let Some(host) = &path.upstream_host {
			let middleware = format!("{router}-host");
			labels.push((
				format!("traefik.http.middlewares.{middleware}.headers.customrequestheaders.Host"),
				host.clone(),
			));
			labels.push((
				format!("traefik.http.routers.{router}.middlewares"),
				middleware,
			));
		}
	}
	labels
}

/// The matcher of one host: `Host`, or for a wildcard `*.base` the `HostRegexp` of every single
/// label under it.
fn host_matcher(host: &str) -> String {
	match host.strip_prefix("*.") {
		Some(base) => format!("HostRegexp(`^[^.]+\\.{}$`)", base.replace('.', "\\.")),
		None => format!("Host(`{host}`)"),
	}
}

/// Labels for the redirects that need routers of their own, when `routing.access` asks for them:
/// - `redirect_https`: a router on `web` for every custom host (and the `www` counterparts when
///   those are redirected too) whose middleware sends the request to `https`. A host served
///   under path prefixes gets a router per prefix instead, with the rule and priority of the
///   HTTPS one: applications that share the host by path then have disjoint redirect routers too,
///   which podgate needs (two path-less routers on one host are a `host_conflict`);
/// - `redirect_www`: for each of `routing.www`, an HTTPS router on the name whose middleware
///   sends the request to the custom domain, keeping the path and query.
///
/// The names in `routing.www` are chosen by the control plane among those nobody else holds
/// ([`proto::access::counterpart`]); the agent refuses any other, since a router on a name another
/// application serves would take its traffic. A certificate is ordered for each, so its DNS
/// record has to exist.
#[must_use]
pub fn redirect_labels(service: &str, routing: &proto::Routing) -> Vec<(String, String)> {
	let Some(access) = &routing.access else {
		return Vec::new();
	};
	let permanent = access.redirect_permanent.to_string();
	let port = routing
		.https_port
		.filter(|p| *p != 443)
		.map_or_else(String::new, |p| format!(":{p}"));
	let mut labels = Vec::new();
	let mut hosts: Vec<String> = routing
		.https_hosts
		.iter()
		.cloned()
		.chain(routing.dns_hosts.iter().map(|d| d.host.clone()))
		.collect();
	if access.redirect_www {
		for (i, WwwRedirect { from, to }) in routing.www.iter().enumerate() {
			let router = format!("{service}-secure-alt{i}");
			let middleware = format!("{service}-alt{i}");
			for (key, value) in [
				("rule", host_matcher(from)),
				("entrypoints", "websecure".to_string()),
				("tls", "true".to_string()),
				("tls.certresolver", "le".to_string()),
				("service", service.to_string()),
				("middlewares", middleware.clone()),
			] {
				labels.push((format!("traefik.http.routers.{router}.{key}"), value));
			}
			for (key, value) in [
				("regex", "^https?://[^/]+(.*)$".to_string()),
				("replacement", format!("https://{to}{port}${{1}}")),
				("permanent", permanent.clone()),
			] {
				labels.push((
					format!("traefik.http.middlewares.{middleware}.redirectregex.{key}"),
					value,
				));
			}
		}
		hosts.extend(routing.www.iter().map(|w| w.from.clone()));
	}
	if access.redirect_https && !(hosts.is_empty() && routing.paths.is_empty()) {
		let middleware = format!("{service}-https");
		let mut routers = Vec::new();
		if !hosts.is_empty() {
			let mut seen = HashSet::new();
			let rule = hosts
				.iter()
				.filter(|h| seen.insert(*h))
				.map(|h| host_matcher(h))
				.collect::<Vec<_>>()
				.join(" || ");
			routers.push((format!("{service}-redirect-https"), rule, None));
		}
		for (i, path) in routing.paths.iter().enumerate() {
			let (rule, priority) = path_rule(path);
			routers.push((format!("{service}-redirect-path{i}"), rule, Some(priority)));
		}
		for (router, rule, priority) in routers {
			let mut keys = vec![
				("rule", rule),
				("entrypoints", "web".to_string()),
				("service", service.to_string()),
				("middlewares", middleware.clone()),
			];
			keys.extend(priority.map(|p| ("priority", p)));
			for (key, value) in keys {
				labels.push((format!("traefik.http.routers.{router}.{key}"), value));
			}
		}
		labels.push((
			format!("traefik.http.middlewares.{middleware}.redirectscheme.scheme"),
			"https".to_string(),
		));
		labels.push((
			format!("traefik.http.middlewares.{middleware}.redirectscheme.permanent"),
			permanent,
		));
		if let Some(p) = routing.https_port.filter(|p| *p != 443) {
			labels.push((
				format!("traefik.http.middlewares.{middleware}.redirectscheme.port"),
				p.to_string(),
			));
		}
	}
	labels
}

/// The hand-written labels of an administrator, checked by [`proto::access::check_raw_label`]
/// and with keys in lower case, so a `middlewares` label joins the chain of the router it is on.
///
/// # Errors
/// The first label that is not allowed.
pub fn raw_labels(service: &str, access: &AccessRules) -> Result<Vec<(String, String)>, String> {
	access
		.raw_labels
		.iter()
		.map(|label| proto::access::check_raw_label(service, label))
		.collect()
}

/// Sent when nobody may connect: a range no client address is in.
pub(super) const NOBODY: &str = "255.255.255.255/32";

/// Seconds of HSTS the security-headers preset sends (one year).
const HSTS_SECONDS: u32 = 31_536_000;

/// Docker-provider labels for the middlewares of `access`, and for attaching them to the
/// routers of `routing_labels` (`service`) and `secure_routing_labels` (`secure`, from
/// [`secure_routers`]). `http` says whether the first exists.
///
/// Order is the order they run: the IP list first (a refused client costs nothing more), then
/// the rate limit (so a password guesser is slowed before the login is checked), basic auth,
/// the body size, and the headers on the way out. The option names are Traefik's:
/// <https://doc.traefik.io/traefik/middlewares/http/ipallowlist/>, `ratelimit`,
/// `basicauth`, `buffering` and `headers` on the same site.
///
/// # Errors
/// A range of the rules does not parse.
#[allow(clippy::too_many_lines, reason = "one block per middleware")]
pub fn access_labels(
	service: &str,
	access: &AccessRules,
	http: bool,
	secure: &[String],
) -> Result<Vec<(String, String)>, String> {
	let mut labels = Vec::new();
	let mut chain: Vec<String> = Vec::new();
	let mut add = |name: &str, option: &str, value: String| {
		labels.push((
			format!("traefik.http.middlewares.{service}-{name}.{option}"),
			value,
		));
	};
	for (i, redirect) in access.redirect_rules.iter().enumerate() {
		let name = format!("redir{i}");
		add(&name, "redirectregex.regex", redirect.regex.clone());
		add(
			&name,
			"redirectregex.replacement",
			redirect.replacement.clone(),
		);
		add(
			&name,
			"redirectregex.permanent",
			access.redirect_permanent.to_string(),
		);
		chain.push(format!("{service}-{name}"));
	}
	if !access.allow.is_empty() || !access.deny.is_empty() {
		let ranges = cidr::effective_allow(&access.allow, &access.deny)?;
		let range = if ranges.is_empty() {
			NOBODY.to_string()
		} else {
			ranges
				.iter()
				.map(Cidr::to_string)
				.collect::<Vec<_>>()
				.join(",")
		};
		add("allow", "ipallowlist.sourcerange", range);
		chain.push(format!("{service}-allow"));
	}
	if let Some(average) = access.rate_average {
		add("rate", "ratelimit.average", average.to_string());
		add(
			"rate",
			"ratelimit.burst",
			access.rate_burst.unwrap_or(1).max(1).to_string(),
		);
		chain.push(format!("{service}-rate"));
	}
	if !access.basic_auth.is_empty() {
		add("auth", "basicauth.users", access.basic_auth.join(","));
		chain.push(format!("{service}-auth"));
	}
	if let Some(bytes) = access.max_body_bytes {
		add("body", "buffering.maxrequestbodybytes", bytes.to_string());
		chain.push(format!("{service}-body"));
	}
	if access.security_headers {
		add("headers", "headers.stsseconds", HSTS_SECONDS.to_string());
		add(
			"headers",
			"headers.stsincludesubdomains",
			"true".to_string(),
		);
		add("headers", "headers.framedeny", "true".to_string());
		add("headers", "headers.contenttypenosniff", "true".to_string());
		add(
			"headers",
			"headers.referrerpolicy",
			"strict-origin-when-cross-origin".to_string(),
		);
		chain.push(format!("{service}-headers"));
	}
	if !access.request_headers.is_empty() || !access.response_headers.is_empty() {
		for (name, value) in &access.request_headers {
			add(
				"custom",
				&format!("headers.customrequestheaders.{name}"),
				value.clone(),
			);
		}
		for (name, value) in &access.response_headers {
			add(
				"custom",
				&format!("headers.customresponseheaders.{name}"),
				value.clone(),
			);
		}
		chain.push(format!("{service}-custom"));
	}
	if chain.is_empty() {
		return Ok(labels);
	}
	let chain = chain.join(",");
	if http {
		labels.push((
			format!("traefik.http.routers.{service}.middlewares"),
			chain.clone(),
		));
	}
	for router in secure {
		labels.push((
			format!("traefik.http.routers.{router}.middlewares"),
			chain.clone(),
		));
	}
	Ok(labels)
}
