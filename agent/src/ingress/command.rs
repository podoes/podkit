use super::{
	ACCESS_LOG_DIR, ACCESS_LOG_FIELDS, API_PORT, ContainerInspectResponse, DIAL_TIMEOUT_MS,
	DYNAMIC_DIR_IN_CONTAINER, DnsKind, DnsResolver, Ingress, LATENCY_BUCKETS, METRICS_ADDRESS,
	METRICS_PORT, PRIVATE_ENTRYPOINT, Podman, PodmanError, PublishedPort, TRAEFIK_CONTAINER_NAME,
	TUNNEL_ENTRYPOINT,
};
use proto::names;

/// The access log, off on every entrypoint so that only a router that asks for it is logged
/// (`traefik.http.routers.<name>.observability.accesslogs`).
fn access_log_command(entrypoints: &[&str]) -> Vec<String> {
	let mut command = vec![
		"--accesslog=true".to_string(),
		format!("--accesslog.filepath={ACCESS_LOG_DIR}/access.log"),
		"--accesslog.format=json".to_string(),
		"--accesslog.fields.defaultmode=drop".to_string(),
		"--accesslog.fields.headers.defaultmode=drop".to_string(),
	];
	command.extend(
		ACCESS_LOG_FIELDS
			.iter()
			.map(|f| format!("--accesslog.fields.names.{f}=keep")),
	);
	command.extend(
		entrypoints
			.iter()
			.map(|e| format!("--entrypoints.{e}.observability.accesslogs=false")),
	);
	command
}

/// Limits Traefik to the containers podkit labels. `traefik.enable` alone is any container on the
/// host: one podkit did not make could join an application's load balancer, take its host or,
/// reusing a router name, switch it off.
pub(super) const PODKIT_ONLY: &str =
	"--providers.docker.constraints=LabelRegex(`podkit.service`,`.+`)";

pub(super) fn is_filtered(traefik: &ContainerInspectResponse) -> bool {
	traefik
		.config
		.as_ref()
		.and_then(|c| c.cmd.as_ref())
		.is_some_and(|cmd| cmd.iter().any(|a| a == PODKIT_ONLY))
}

/// The running containers that ask to be routed without podkit having made them, by name: a
/// proxy limited to podkit's would take them off the air (the dashboard's own relay is one).
pub(super) async fn unlabelled_routed(podman: &Podman) -> Result<Vec<String>, PodmanError> {
	let mut names: Vec<String> = podman
		.labeled_containers("traefik.enable=true")
		.await?
		.into_iter()
		.filter(|c| {
			c.labels
				.as_ref()
				.and_then(|l| l.get(names::SERVICE_LABEL))
				.is_none_or(String::is_empty)
		})
		.filter_map(|c| {
			let name = c.names?.into_iter().next()?;
			Some(name.trim_start_matches('/').to_owned())
		})
		.collect();
	names.sort();
	Ok(names)
}

/// What the running Traefik routes that podkit did not make; empty once it is limited to
/// podkit's containers, and without a Traefik.
///
/// # Errors
/// Podman is unreachable.
pub(crate) async fn unfiltered_routes(podman: &Podman) -> Result<Vec<String>, PodmanError> {
	match podman.inspect(TRAEFIK_CONTAINER_NAME).await? {
		Some(traefik) if !is_filtered(&traefik) => unlabelled_routed(podman).await,
		_ => Ok(Vec::new()),
	}
}

/// The Traefik command line for `ingress`; `file_provider` adds the one that reads the routes
/// other servers' applications are served by ([`crate::remote_routes`]), and `tunnel`, the address
/// of the server's `cloudflared`, the `tunnel` entrypoint it forwards to.
pub(crate) fn traefik_command(
	ingress: &Ingress,
	file_provider: bool,
	tunnel: Option<std::net::Ipv4Addr>,
) -> Vec<String> {
	let mut command = vec![
		"--providers.docker=true".to_string(),
		"--providers.docker.endpoint=unix:///var/run/docker.sock".to_string(),
		"--providers.docker.exposedbydefault=false".to_string(),
		PODKIT_ONLY.to_string(),
		"--entrypoints.web.address=:80".to_string(),
		// Prometheus metrics on a loopback-only entrypoint, per service (not per router).
		format!("--entrypoints.metrics.address={METRICS_ADDRESS}:{METRICS_PORT}"),
		"--metrics.prometheus=true".to_string(),
		"--metrics.prometheus.entrypoint=metrics".to_string(),
		"--metrics.prometheus.addentrypointslabels=false".to_string(),
		"--metrics.prometheus.addserviceslabels=true".to_string(),
		format!("--metrics.prometheus.buckets={LATENCY_BUCKETS}"),
		// A killed replica takes its network with it, so a connection to it hangs until it
		// times out. Notice the container going away at once, and give up on a dial quickly,
		// so the retry of a request lands on a replica that is still there. Both flags are
		// in `traefik --help` (`--providers.providersthrottleduration`,
		// `--serverstransport.forwardingtimeouts.dialtimeout`).
		"--providers.providersthrottleduration=200ms".to_string(),
		format!("--serverstransport.forwardingtimeouts.dialtimeout={DIAL_TIMEOUT_MS}ms"),
		// The API on the entrypoint named `traefik`, loopback only (`--api.insecure` serves it
		// on that entrypoint; `--help`: "Activate API directly on the entryPoint named traefik").
		"--api.insecure=true".to_string(),
		format!("--entrypoints.traefik.address={METRICS_ADDRESS}:{API_PORT}"),
	];
	if let Some(private) = &ingress.private {
		command.push(format!(
			"--entrypoints.{PRIVATE_ENTRYPOINT}.address=:{}",
			private.port
		));
		// Everything that arrives here is an edge's request: the entrypoint is bound to the
		// private address only (and meant to be firewalled to the edges). Rootless port
		// forwarding hides the edge's address, so there is no list to trust; trust all of it, so
		// the application sees the client and `https` the edge saw, and do not append the edge's
		// own address to `X-Forwarded-For`, so it is the single address it is without an edge.
		// Flags: `--entrypoints.<name>.forwardedheaders.{insecure,notappendxforwardedfor}` in
		// `traefik --help` (v3.8.0).
		command.push(format!(
			"--entrypoints.{PRIVATE_ENTRYPOINT}.forwardedheaders.insecure=true"
		));
		command.push(format!(
			"--entrypoints.{PRIVATE_ENTRYPOINT}.forwardedheaders.notappendxforwardedfor=true"
		));
	}
	if let Some(cloudflared) = tunnel {
		command.push(format!(
			"--entrypoints.{TUNNEL_ENTRYPOINT}.address=:{}",
			proto::TUNNEL_PORT
		));
		// Only `cloudflared`, at its fixed address, is believed about who the client is and that
		// it came over https; anyone else on the network gets its headers overwritten. The
		// entrypoint is not published. Flag: `--entrypoints.<name>.forwardedheaders.trustedips`
		// in `traefik --help` (v3.8.0).
		command.push(format!(
			"--entrypoints.{TUNNEL_ENTRYPOINT}.forwardedheaders.trustedips={cloudflared}/32"
		));
	}
	if file_provider {
		command.push(format!(
			"--providers.file.directory={DYNAMIC_DIR_IN_CONTAINER}"
		));
		command.push("--providers.file.watch=true".to_string());
	}
	if let Some(email) = &ingress.acme_email {
		command.push("--entrypoints.websecure.address=:443".to_string());
		command.push(format!("--certificatesresolvers.le.acme.email={email}"));
		command.push("--certificatesresolvers.le.acme.storage=/letsencrypt/acme.json".to_string());
		command.push("--certificatesresolvers.le.acme.httpchallenge=true".to_string());
		command.push("--certificatesresolvers.le.acme.httpchallenge.entrypoint=web".to_string());
		if let Some(directory) = &ingress.acme_directory {
			command.push(format!(
				"--certificatesresolvers.le.acme.caserver={directory}"
			));
		}
		for resolver in &ingress.dns {
			command.extend(dns_resolver_command(ingress, email, resolver));
		}
	}
	let mut entrypoints = vec!["web", "metrics", "traefik"];
	if ingress.private.is_some() {
		entrypoints.push(PRIVATE_ENTRYPOINT);
	}
	if tunnel.is_some() {
		entrypoints.push(TUNNEL_ENTRYPOINT);
	}
	if ingress.acme_email.is_some() {
		entrypoints.push("websecure");
	}
	command.extend(access_log_command(&entrypoints));
	command
}

/// The flags of the certificate resolver `resolver` is: its own storage (resolvers must not share
/// one), the lego solver its kind maps to, and the CA of `ingress.acme_directory` when there is
/// one. A private root (`acme_ca_file`) means a private CA with its own DNS, which lego cannot
/// ask, so the propagation check is off with it; a public directory such as Let's Encrypt
/// staging keeps the check.
fn dns_resolver_command(ingress: &Ingress, email: &str, resolver: &DnsResolver) -> Vec<String> {
	let name = resolver.name();
	let provider = match resolver.kind {
		DnsKind::Rfc2136 => "rfc2136",
		DnsKind::Webhook => "httpreq",
	};
	let mut flags = vec![
		format!("--certificatesresolvers.{name}.acme.email={email}"),
		format!(
			"--certificatesresolvers.{name}.acme.storage=/letsencrypt/acme-dns-{}.json",
			resolver.id
		),
		format!("--certificatesresolvers.{name}.acme.dnschallenge.provider={provider}"),
	];
	if let Some(directory) = &ingress.acme_directory {
		flags.push(format!(
			"--certificatesresolvers.{name}.acme.caserver={directory}"
		));
	}
	if ingress.acme_ca_file.is_some() {
		flags.push(format!(
			"--certificatesresolvers.{name}.acme.dnschallenge.propagation.disablechecks=true"
		));
	}
	flags
}

/// The host ports Traefik publishes: HTTP, HTTPS with an ACME email, and the private
/// entrypoint on its address alone. Never the metrics entrypoint.
pub(super) fn published_ports(ingress: &Ingress) -> Vec<PublishedPort> {
	let mut ports = vec![PublishedPort::tcp(ingress.http_port, 80)];
	if ingress.acme_email.is_some() {
		ports.push(PublishedPort::tcp(ingress.https_port, 443));
	}
	if let Some(private) = &ingress.private {
		ports.push(PublishedPort {
			host_ip: Some(private.host_ip.clone()),
			..PublishedPort::tcp(private.port, private.port)
		});
	}
	ports
}
