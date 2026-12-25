//! The per-server reverse proxy (Traefik, or podgate) that routes public traffic to containers.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::Path;
use std::time::Duration;

use bollard::models::ContainerInspectResponse;
use futures_util::StreamExt;
use proto::cidr::{self, Cidr};
use proto::{
	AccessRules, DnsHost, DnsKind, DnsResolver, Ingress, PathRoute, Proxy, PublishedPort,
	WwwRedirect,
};
use sha2::{Digest, Sha256};
use tracing::warn;

use crate::podgate;
use crate::podman::{ContainerSpec, Podman, PodmanError};
use crate::supervisor::Supervisor;

/// Podman network of the system containers: Traefik and the gateway sidecar.
/// Apps, databases and models live on their environment's network instead.
pub const NETWORK: &str = "podkit";
/// Label naming the network Traefik reaches a routed container on.
pub const NETWORK_LABEL: &str = "traefik.docker.network";

/// Name of the Traefik container.
pub const TRAEFIK_CONTAINER_NAME: &str = proto::TRAEFIK_CONTAINER;
/// Pinned Traefik image; `renovate.json` rewrites this literal.
pub const TRAEFIK_IMAGE: &str = "docker.io/library/traefik:v3.8.3";

pub(crate) const CONFIG_HASH_LABEL: &str = "podkit.config-hash";

/// Where Traefik finds the CA of `Ingress::acme_ca_file`.
const CA_FILE_IN_CONTAINER: &str = "/run/podkit/acme-ca.pem";

/// Where Traefik serves its Prometheus metrics, inside its own container. The address is
/// loopback: no other container (not even one on a network Traefik joins) can reach it, and
/// no host port is published for it. The agent reads it with `wget` run in the container.
pub const METRICS_ADDRESS: &str = "127.0.0.1";
/// Port of the `metrics` entrypoint.
pub const METRICS_PORT: u16 = 8082;
/// Where Traefik serves its API, inside its own container and on loopback like the metrics. The
/// agent asks it with `wget` run in the container which containers its Docker provider routes.
const API_PORT: u16 = 8083;
/// Latency buckets in seconds; p50 and p95 are read off them, so they are finer than
/// Traefik's default (0.1, 0.3, 1.2, 5).
const LATENCY_BUCKETS: &str = "0.005,0.01,0.025,0.05,0.1,0.25,0.5,1,2.5,5,10";

/// Where Traefik writes its access log: a tmpfs of its own, so the unmasked lines of the
/// routers that log never reach a disk. [`crate::requestlog`] empties it.
pub(crate) const ACCESS_LOG_DIR: &str = "/run/podkit-access";
/// The size of that tmpfs. A full one drops lines; requests are served all the same.
const ACCESS_LOG_MB: u32 = 16;
/// What of a request Traefik writes down. Everything else, every header included, is left out.
const ACCESS_LOG_FIELDS: [&str; 9] = [
	"StartUTC",
	"RequestMethod",
	"RequestHost",
	"RequestPath",
	"DownstreamStatus",
	"Duration",
	"DownstreamContentSize",
	"ClientHost",
	"RouterName",
];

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

/// Name of the entrypoint on the private address ([`Ingress::private`]).
pub(crate) const PRIVATE_ENTRYPOINT: &str = "private";

/// Name of the entrypoint `cloudflared` forwards to ([`proto::TUNNEL_PORT`]).
pub(crate) const TUNNEL_ENTRYPOINT: &str = "tunnel";

/// Where the directory of the file provider is mounted in Traefik.
const DYNAMIC_DIR_IN_CONTAINER: &str = "/dynamic";

/// Limits Traefik to the containers podkit labels. `traefik.enable` alone is any container on the
/// host: one podkit did not make could join an application's load balancer, take its host or,
/// reusing a router name, switch it off.
const PODKIT_ONLY: &str = "--providers.docker.constraints=LabelRegex(`podkit.service`,`.+`)";

fn is_filtered(traefik: &ContainerInspectResponse) -> bool {
	traefik
		.config
		.as_ref()
		.and_then(|c| c.cmd.as_ref())
		.is_some_and(|cmd| cmd.iter().any(|a| a == PODKIT_ONLY))
}

/// The running containers that ask to be routed without podkit having made them, by name: a
/// proxy limited to podkit's would take them off the air (the dashboard's own relay is one).
async fn unlabelled_routed(podman: &Podman) -> Result<Vec<String>, PodmanError> {
	let mut names: Vec<String> = podman
		.labeled_containers("traefik.enable=true")
		.await?
		.into_iter()
		.filter(|c| {
			!c.labels
				.as_ref()
				.is_some_and(|l| l.get("podkit.service").is_some_and(|v| !v.is_empty()))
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
fn published_ports(ingress: &Ingress) -> Vec<PublishedPort> {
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

/// The private entrypoint is bound to one address the server owns and listens on a port that
/// is none of Traefik's others.
pub(crate) fn validate_private(ingress: &Ingress) -> Result<(), String> {
	let Some(private) = &ingress.private else {
		return Ok(());
	};
	if private.host_ip.parse::<std::net::IpAddr>().is_err() {
		return Err(format!("invalid private address {:?}", private.host_ip));
	}
	let taken = [
		80,
		443,
		METRICS_PORT,
		API_PORT,
		ingress.http_port,
		ingress.https_port,
	];
	if private.port == 0 || taken.contains(&private.port) {
		return Err(format!("invalid private port {}", private.port));
	}
	Ok(())
}

/// Ensures Traefik runs with the configuration `ingress` describes, using the
/// docker-label provider on `podman_socket` (bind-mounted into the container).
/// Idempotent: safe to call on every deploy. A running Traefik whose
/// `podkit.config-hash` label differs from the wanted configuration is replaced.
///
/// Returns whether this call started a Traefik (a new one, or a stopped one). Such a proxy
/// reads the containers that exist while it connects and hears of later ones only once its
/// event stream is open, so a container that starts in between is not routed until some other
/// container starts or dies ([`await_routes`]).
///
/// ACME state persists in `<data_dir>/traefik-acme`.
///
/// # Errors
/// The network, image or container cannot be created or started.
pub async fn ensure_traefik(
	podman: &Podman,
	ingress: &Ingress,
	podman_socket: &str,
	data_dir: &Path,
) -> Result<bool, PodmanError> {
	let plan = plan_traefik(podman, ingress, data_dir).await?;
	ensure_planned_traefik(podman, ingress, podman_socket, data_dir, plan).await
}

/// What starting Traefik needs that can fail: [`plan_traefik`] computes it before anything is
/// removed, so a configuration that cannot work leaves the running proxy alone.
struct TraefikPlan {
	file_provider: bool,
	tunnel: Option<std::net::Ipv4Addr>,
	env: Vec<(String, String)>,
	/// The binds of the DNS providers' secrets.
	solver_binds: Vec<String>,
	/// Whether it is limited to podkit's containers: held back while that would cut a route off,
	/// and once applied it stays, whatever starts later.
	filtered: bool,
}

/// Checks the configuration `ingress` describes for Traefik and prepares what it needs on the
/// host, without touching a proxy container. Creating the `podkit` network and the ACME
/// directory is idempotent and harmless to whatever runs now.
async fn plan_traefik(
	podman: &Podman,
	ingress: &Ingress,
	data_dir: &Path,
) -> Result<TraefikPlan, PodmanError> {
	validate_private(ingress).map_err(PodmanError::Invalid)?;
	podman.ensure_network(NETWORK).await?;

	let file_provider = crate::remote_routes::present(data_dir).await?;
	let tunnel = crate::tunnel::address(podman, data_dir).await?;
	let filtered = podman
		.inspect(TRAEFIK_CONTAINER_NAME)
		.await?
		.as_ref()
		.is_some_and(is_filtered)
		|| unlabelled_routed(podman).await?.is_empty();
	let mut plan = TraefikPlan {
		filtered,
		file_provider,
		tunnel,
		env: Vec::new(),
		solver_binds: Vec::new(),
	};
	if ingress.acme_email.is_some() {
		crate::dns::one_per_kind(&ingress.dns).map_err(PodmanError::Invalid)?;
		for resolver in &ingress.dns {
			let solver = crate::dns::solver(data_dir, resolver.id).map_err(PodmanError::Invalid)?;
			plan.env.extend(solver.env);
			plan.solver_binds.extend(solver.bind);
		}
		tokio::fs::create_dir_all(data_dir.join("traefik-acme")).await?;
	}
	Ok(plan)
}

async fn ensure_planned_traefik(
	podman: &Podman,
	ingress: &Ingress,
	podman_socket: &str,
	data_dir: &Path,
	plan: TraefikPlan,
) -> Result<bool, PodmanError> {
	let TraefikPlan {
		file_provider,
		tunnel,
		mut env,
		solver_binds,
		filtered,
	} = plan;
	let mut hash = config_hash(ingress, podman_socket, file_provider, tunnel);
	if filtered {
		hash = sha256_hex(&format!("{hash}|podkit-only"));
	}
	if let Some(info) = podman.inspect(TRAEFIK_CONTAINER_NAME).await? {
		let current = info
			.config
			.and_then(|c| c.labels)
			.and_then(|mut l| l.remove(CONFIG_HASH_LABEL));
		if current.as_deref() == Some(hash.as_str()) {
			let running = info.state.and_then(|s| s.running).unwrap_or(false);
			if !running {
				podman.start(TRAEFIK_CONTAINER_NAME).await?;
			}
			sync_networks(podman).await?;
			return Ok(!running);
		}
		// Best effort: `remove` kills it anyway.
		let _ = podman.stop(TRAEFIK_CONTAINER_NAME).await;
		podman.remove(TRAEFIK_CONTAINER_NAME).await?;
	}

	pull_missing(podman, TRAEFIK_IMAGE).await?;

	let mut command = traefik_command(ingress, file_provider, tunnel);
	if !filtered {
		command.retain(|a| a != PODKIT_ONLY);
	}
	let published_ports = published_ports(ingress);
	let mut binds = vec![format!("{podman_socket}:/var/run/docker.sock")];
	if file_provider {
		binds.push(format!(
			"{}:{DYNAMIC_DIR_IN_CONTAINER}:ro",
			crate::remote_routes::dir(data_dir).display()
		));
	}
	if ingress.acme_email.is_some() {
		binds.push(format!(
			"{}:/letsencrypt",
			data_dir.join("traefik-acme").display()
		));
		if let Some(ca) = &ingress.acme_ca_file {
			binds.push(format!("{ca}:{CA_FILE_IN_CONTAINER}:ro"));
			env.insert(
				0,
				(
					"LEGO_CA_CERTIFICATES".to_string(),
					CA_FILE_IN_CONTAINER.to_string(),
				),
			);
		}
		binds.extend(solver_binds);
	}

	podman
		.create_container(ContainerSpec {
			name: TRAEFIK_CONTAINER_NAME.to_string(),
			image: TRAEFIK_IMAGE.to_string(),
			command: Some(command),
			published_ports,
			network: NETWORK.to_string(),
			labels: vec![(CONFIG_HASH_LABEL.to_string(), hash)],
			binds,
			env,
			tmpfs: vec![(ACCESS_LOG_DIR.to_string(), ACCESS_LOG_MB)],
			..Default::default()
		})
		.await?;
	podman.start(TRAEFIK_CONTAINER_NAME).await?;
	sync_networks(podman).await?;
	Ok(true)
}

/// How long a proxy image pull may go without a progress report, and how long it may take in all.
/// A pull runs under [`SETUP`], so one that never ends would hold up every deploy's [`ensure`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct PullLimits {
	pub stall: Duration,
	pub total: Duration,
}

impl Default for PullLimits {
	fn default() -> Self {
		Self {
			stall: Duration::from_secs(60),
			total: Duration::from_mins(10),
		}
	}
}

/// Pulls `image` unless the host has it. [`ensure`] calls this before it removes the running proxy,
/// so the time the host has no proxy does not include a download.
pub(crate) async fn pull_missing(podman: &Podman, image: &str) -> Result<(), PodmanError> {
	pull_missing_within(podman, image, PullLimits::default()).await
}

/// [`pull_missing`] that gives up when the registry goes silent or the pull takes too long.
pub(crate) async fn pull_missing_within(
	podman: &Podman,
	image: &str,
	limits: PullLimits,
) -> Result<(), PodmanError> {
	if podman.inspect_image(image).await?.is_some() {
		return Ok(());
	}
	let deadline = tokio::time::Instant::now() + limits.total;
	let mut pull = std::pin::pin!(podman.pull_image(image));
	loop {
		let left = deadline.saturating_duration_since(tokio::time::Instant::now());
		match tokio::time::timeout(limits.stall.min(left), pull.next()).await {
			Ok(Some(progress)) => {
				progress?;
			}
			Ok(None) => return Ok(()),
			Err(_) => {
				let why = if left <= limits.stall {
					format!("took longer than {:?}", limits.total)
				} else {
					format!("made no progress for {:?}", limits.stall)
				};
				return Err(PodmanError::Io(std::io::Error::new(
					std::io::ErrorKind::TimedOut,
					format!("pulling {image} {why}; the running proxy was left alone"),
				)));
			}
		}
	}
}

/// One proxy setup at a time: a switch the control plane stopped waiting for keeps running, and
/// its repeat waits for it instead of racing it.
static SETUP: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Whether a proxy setup runs now: the status sync's call is answered `409` instead of queueing
/// behind it.
#[must_use]
pub fn setup_running() -> bool {
	SETUP.try_lock().is_err()
}

/// Runs the proxy `ingress` names and removes the other one, so switching frees the host ports first.
/// Returns whether a Traefik was started by this call (see [`ensure_traefik`]).
///
/// # Errors
/// The proxy to stop cannot be removed, or the wanted one cannot be started.
pub async fn ensure(
	podman: &Podman,
	supervisor: &Supervisor,
	ingress: &Ingress,
	podman_socket: &str,
	data_dir: &Path,
) -> Result<bool, PodmanError> {
	ensure_within(
		podman,
		supervisor,
		ingress,
		podman_socket,
		data_dir,
		PullLimits::default(),
	)
	.await
}

async fn ensure_within(
	podman: &Podman,
	supervisor: &Supervisor,
	ingress: &Ingress,
	podman_socket: &str,
	data_dir: &Path,
	pull: PullLimits,
) -> Result<bool, PodmanError> {
	crate::dns::check(data_dir, &ingress.dns).map_err(PodmanError::Invalid)?;
	let _one_at_a_time = SETUP.lock().await;
	// Everything that can fail without touching the running proxy comes first: the old proxy
	// holds ports 80 and 443, so the new one cannot start before it is removed. The first
	// removal below is the point of no return.
	validate_private(ingress).map_err(PodmanError::Invalid)?;
	let image = match ingress.proxy {
		Proxy::Traefik => TRAEFIK_IMAGE,
		Proxy::Podgate => podgate::PODGATE_IMAGE,
	};
	pull_missing_within(podman, image, pull).await?;
	match ingress.proxy {
		Proxy::Traefik => {
			let plan = plan_traefik(podman, ingress, data_dir).await?;
			supervisor.remove(podgate::PODGATE_CONTAINER_NAME).await;
			supervisor.remove(podgate::PROVIDER_CONTAINER_NAME).await;
			podgate::remove(podman).await?;
			let started = Box::pin(ensure_planned_traefik(
				podman,
				ingress,
				podman_socket,
				data_dir,
				plan,
			))
			.await?;
			supervisor.add(TRAEFIK_CONTAINER_NAME).await;
			Ok(started)
		}
		Proxy::Podgate => {
			let plan = podgate::plan(podman, ingress, data_dir).await?;
			supervisor.remove(TRAEFIK_CONTAINER_NAME).await;
			// Best effort: `remove` kills it anyway.
			let _ = podman.stop(TRAEFIK_CONTAINER_NAME).await;
			podman.remove(TRAEFIK_CONTAINER_NAME).await?;
			podman.remove(REFRESH_CONTAINER_NAME).await?;
			Box::pin(podgate::ensure_planned(
				podman,
				ingress,
				podman_socket,
				data_dir,
				plan,
			))
			.await?;
			supervisor.add(podgate::PODGATE_CONTAINER_NAME).await;
			supervisor.add(podgate::PROVIDER_CONTAINER_NAME).await;
			Ok(false)
		}
	}
}

/// How long a freshly started Traefik gets to route a container that started right after it.
const ROUTES_TIMEOUT: Duration = Duration::from_secs(20);
/// The pause between two looks at what Traefik routes, and between two nudges.
const ROUTES_POLL: Duration = Duration::from_millis(500);
/// How long one question to Traefik's API may take.
const API_TIMEOUT: Duration = Duration::from_secs(3);

/// The URLs of the servers Traefik's Docker provider routes `service` to, `None` when Traefik
/// does not answer or does not know the service.
async fn routed_servers(podman: &Podman, service: &str) -> Option<Vec<String>> {
	let url = format!("http://{METRICS_ADDRESS}:{API_PORT}/api/http/services/{service}@docker");
	let argv = ["wget", "-q", "-O", "-", url.as_str()];
	let run = podman.exec_output(TRAEFIK_CONTAINER_NAME, &argv);
	let Ok(Ok((0, body))) = tokio::time::timeout(API_TIMEOUT, run).await else {
		return None;
	};
	let service: serde_json::Value = serde_json::from_str(&body).ok()?;
	let servers = service.get("loadBalancer")?.get("servers")?.as_array()?;
	Some(
		servers
			.iter()
			.filter_map(|s| s.get("url")?.as_str().map(str::to_owned))
			.collect(),
	)
}

/// Whether one of `servers` (`http://ip:port`) is `ip`.
fn routes_to(servers: &[String], ip: &str) -> bool {
	let ip = ip.trim();
	let hosts = [format!("http://{ip}:"), format!("http://[{ip}]:")];
	!ip.is_empty()
		&& servers
			.iter()
			.any(|url| hosts.iter().any(|host| url.starts_with(host)))
}

/// Every address `container` has, on any network.
pub(crate) async fn addresses_of(podman: &Podman, container: &str) -> Vec<String> {
	let info = podman.inspect(container).await.ok().flatten();
	info.and_then(|i| i.network_settings)
		.and_then(|n| n.networks)
		.map(|networks| {
			networks
				.into_values()
				.filter_map(|n| n.ip_address)
				.filter(|ip| !ip.is_empty())
				.collect()
		})
		.unwrap_or_default()
}

/// How long a stopped replica gets to leave Traefik's servers.
const UNROUTE_TIMEOUT: Duration = Duration::from_secs(5);
/// The pause between two looks at them.
const UNROUTE_POLL: Duration = Duration::from_millis(100);

/// Whether Traefik still routes `service` to one of `addresses`.
fn any_routed(servers: &[String], addresses: &[String]) -> bool {
	addresses.iter().any(|ip| routes_to(servers, ip))
}

/// Waits until Traefik no longer routes `service` to a container that was stopped and had
/// `addresses`: its provider drops a server only after the container's die event, so until
/// then a request sent to it fails, and with several replicas going in a row the retries of one
/// request can all land on stopped ones. `false` when Traefik cannot say (it does not answer, or
/// does not know the service) or still lists them after [`UNROUTE_TIMEOUT`].
pub(crate) async fn await_unrouted(podman: &Podman, service: &str, addresses: &[String]) -> bool {
	let deadline = tokio::time::Instant::now() + UNROUTE_TIMEOUT;
	loop {
		let Some(servers) = routed_servers(podman, service).await else {
			return false;
		};
		if !any_routed(&servers, addresses) {
			return true;
		}
		if tokio::time::Instant::now() >= deadline {
			return false;
		}
		tokio::time::sleep(UNROUTE_POLL).await;
	}
}

/// The address of `container` on `network`, `None` while it has none.
async fn address_on(
	podman: &Podman,
	container: &str,
	network: &str,
) -> Result<Option<String>, String> {
	let info = podman
		.inspect(container)
		.await
		.map_err(|e| format!("inspecting {container} failed: {e}"))?
		.ok_or_else(|| format!("{container} is gone"))?;
	Ok(info
		.network_settings
		.and_then(|n| n.networks)
		.and_then(|mut n| n.remove(network))
		.and_then(|e| e.ip_address)
		.filter(|ip| !ip.is_empty()))
}

/// Waits until the Traefik that was just started routes `service` to every one of `containers`
/// (started on `network`, the one their `traefik.docker.network` label names), and nudges it
/// with [`refresh`] while it does not.
///
/// Traefik's Docker provider lists the containers once while it connects, then opens its event
/// stream. A container that starts between the two is in neither, and Traefik leaves it unrouted
/// until another container starts or dies (measured here: the window is the time it takes to
/// inspect every container, and a started proxy that missed an app answered 404 for it for good).
/// The nudge is such an event; the look at the API tells when it is no longer needed.
///
/// # Errors
/// A message when Traefik still does not route them after [`ROUTES_TIMEOUT`], or a container
/// cannot be inspected.
pub(crate) async fn await_routes(
	podman: &Podman,
	service: &str,
	network: &str,
	containers: &[&str],
) -> Result<(), String> {
	let deadline = tokio::time::Instant::now() + ROUTES_TIMEOUT;
	loop {
		let servers = routed_servers(podman, service).await;
		let mut missing = None;
		for container in containers {
			let routed = match (&servers, address_on(podman, container, network).await?) {
				(Some(servers), Some(ip)) => routes_to(servers, &ip),
				_ => false,
			};
			if !routed {
				missing = Some(*container);
				break;
			}
		}
		let Some(missing) = missing else {
			return Ok(());
		};
		if tokio::time::Instant::now() >= deadline {
			return Err(format!(
				"the proxy does not route {missing} after {}s",
				ROUTES_TIMEOUT.as_secs()
			));
		}
		// Best effort: the next look tells whether it worked.
		let _ = refresh(podman).await;
		tokio::time::sleep(ROUTES_POLL).await;
	}
}

/// How long [`route_off_system_network`] waits for Traefik to stop using the system network.
const LEAVE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a reload takes to show in Traefik's API after the nudge that caused it (measured:
/// 0.6 to 0.7 s), and so how long the routes must stay put before they can be believed.
const RELOAD_SETTLE: Duration = Duration::from_millis(1000);
/// The pause between two looks, and the least time between two nudges.
const LEAVE_POLL: Duration = Duration::from_millis(250);

/// The Traefik services a container's labels define (`traefik.http.services.<name>.`).
fn traefik_services(labels: &std::collections::HashMap<String, String>) -> Vec<String> {
	let mut names: Vec<String> = labels
		.keys()
		.filter_map(|k| k.strip_prefix("traefik.http.services.")?.split('.').next())
		.map(str::to_owned)
		.collect();
	names.sort();
	names.dedup();
	names
}

/// Before a routed container that has no `traefik.docker.network` label leaves the system
/// network: waits until Traefik routes it to one of its other networks, so that the address it
/// is about to lose is not the one requests go to.
///
/// Traefik reads a container's addresses on a reload only, and without that label it takes one
/// of its networks at random on each reload; right after the container leaves it still sends
/// requests to the address it had on the system network, which is gone, and each of them hangs
/// until the dial times out (`networks_live` measured one failed request per move). So this
/// nudges until a reload picks another network, and then leaves the routes alone for
/// [`RELOAD_SETTLE`], so that a reload that is still on its way cannot pick the system network
/// again. The disconnect that follows nudges once more, and a container that is on no network
/// but the others then cannot be routed to the system network any more.
///
/// A labelled container is reached on the network its label names, so there is nothing to wait
/// for: a label that names the system network cannot be switched ahead, Traefik keeps that
/// address as long as it exists. Best effort and bounded by [`LEAVE_TIMEOUT`]: the container
/// leaves anyway, as it did before this wait.
pub(crate) async fn route_off_system_network(podman: &Podman, container: &str) {
	let Ok(Some(info)) = podman.inspect(container).await else {
		return;
	};
	let labels = info.config.and_then(|c| c.labels).unwrap_or_default();
	if labels.get("traefik.enable").map(String::as_str) != Some("true")
		|| labels.contains_key(NETWORK_LABEL)
		|| !matches!(podman.inspect(TRAEFIK_CONTAINER_NAME).await, Ok(Some(_)))
	{
		return;
	}
	let networks = info
		.network_settings
		.and_then(|n| n.networks)
		.unwrap_or_default();
	let Some(system_ip) = networks
		.get(NETWORK)
		.and_then(|n| n.ip_address.clone())
		.filter(|ip| !ip.is_empty())
	else {
		return;
	};
	let others: Vec<String> = networks
		.iter()
		.filter(|(name, _)| name.as_str() != NETWORK)
		.filter_map(|(_, n)| n.ip_address.clone())
		.filter(|ip| !ip.is_empty())
		.collect();
	if others.is_empty() {
		return;
	}
	for service in traefik_services(&labels) {
		let started = tokio::time::Instant::now();
		let mut nudged = started;
		loop {
			let servers = routed_servers(podman, &service).await;
			let off = servers.as_ref().is_some_and(|servers| {
				!servers.is_empty()
					&& !routes_to(servers, &system_ip)
					&& others.iter().any(|ip| routes_to(servers, ip))
			});
			if off && nudged.elapsed() >= RELOAD_SETTLE {
				tracing::info!(%container, %service, waited_ms = started.elapsed().as_millis(), "the proxy routes the container off the system network");
				break;
			}
			if started.elapsed() >= LEAVE_TIMEOUT {
				warn!(%container, %service, "the proxy still routes the container through the system network");
				break;
			}
			if !off && nudged.elapsed() >= LEAVE_POLL * 2 {
				let _ = refresh(podman).await;
				nudged = tokio::time::Instant::now();
			}
			tokio::time::sleep(LEAVE_POLL).await;
		}
	}
}

/// The networks that hold routed containers (those with a `traefik.docker.network`
/// label, which both proxies read), other than the system network.
///
/// # Errors
/// Podman is unreachable.
pub(crate) async fn routed_networks(podman: &Podman) -> Result<Vec<String>, PodmanError> {
	Ok(wanted_networks(
		podman
			.labeled_containers("traefik.enable=true")
			.await?
			.iter()
			.flat_map(|c| {
				let networks = c
					.network_settings
					.as_ref()
					.and_then(|n| n.networks.as_ref())
					.map(|n| n.keys().map(String::as_str).collect::<Vec<_>>())
					.unwrap_or_default();
				routed_networks_of(
					c.labels.as_ref().and_then(|l| l.get(NETWORK_LABEL)),
					&networks,
				)
			}),
	))
}

/// Makes `container` a member of every network in `want`, plus the system network. A missing
/// container is not an error.
///
/// It never leaves a network. Podman resets every established connection through a rootless
/// container's published ports when that container leaves a network (measured on Podman 5.4:
/// 10 of 10 keep-alive connections to Traefik broke, and none broke when it joined one), so
/// dropping the proxy from the network of a deleted application cut off the answer to the very
/// request that deleted it, and every other client's open connection with it. Staying on a
/// network that no longer holds a routed container is harmless; [`release_network`] lets go of
/// one that is being removed.
async fn join_networks(
	podman: &Podman,
	container: &str,
	want: &[String],
) -> Result<(), PodmanError> {
	let Some(info) = podman.inspect(container).await? else {
		return Ok(());
	};
	let on: Vec<String> = info
		.network_settings
		.and_then(|n| n.networks)
		.map(|n| n.into_keys().collect())
		.unwrap_or_default();
	for name in want {
		if on.contains(name) {
			continue;
		}
		// One network that cannot be joined must not stop the setup of every other route.
		if let Err(e) = podman.create_network(name, false).await {
			warn!(network = %name, error = %e, "cannot create a network for the proxy");
		} else if let Err(e) = podman.connect_network(name, container, &[]).await {
			warn!(network = %name, %container, error = %e, "cannot connect the proxy to a network");
		}
	}
	Ok(())
}

/// Makes the running proxy (Traefik or the podgate daemon) a member of the networks that hold
/// routed containers, plus the system network. Idempotent; a missing proxy is not an error. It
/// only joins: see [`join_networks`].
///
/// # Errors
/// Podman is unreachable or refuses a connect.
pub async fn sync_networks(podman: &Podman) -> Result<(), PodmanError> {
	let want = routed_networks(podman).await?;
	join_networks(podman, TRAEFIK_CONTAINER_NAME, &want).await?;
	join_networks(podman, podgate::PODGATE_CONTAINER_NAME, &want).await
}

/// The proxies among `members` (the container names on a network) when nothing else is on it,
/// so the network can be removed: Podman refuses to remove a network a container is on. Empty
/// while any other container is there, so the proxy keeps routing to it.
fn releasable_proxies(members: &[String]) -> Vec<&str> {
	let is_proxy = |m: &str| m == TRAEFIK_CONTAINER_NAME || m == podgate::PODGATE_CONTAINER_NAME;
	if members.iter().all(|m| is_proxy(m)) {
		members.iter().map(String::as_str).collect()
	} else {
		Vec::new()
	}
}

/// Takes the proxies off `network` when only they are on it, ahead of removing it. This is the
/// one place the proxy leaves a network, and it costs the open connections through the proxy:
/// see [`join_networks`]. A missing network is not an error. A stopped container counts as
/// being on the network: Podman refuses the removal for it too, and the proxy would have left
/// for nothing.
///
/// # Errors
/// Podman is unreachable or refuses a disconnect.
pub async fn release_network(podman: &Podman, network: &str) -> Result<(), PodmanError> {
	if podman.inspect_network(network).await?.is_none() {
		return Ok(());
	}
	let members = podman.network_members(network).await?;
	for proxy in releasable_proxies(&members) {
		podman.disconnect_network(network, proxy).await?;
	}
	Ok(())
}

/// The running proxy (Traefik, else the podgate daemon) as Podman reports it.
async fn running_proxy(
	podman: &Podman,
) -> Result<Option<bollard::models::ContainerInspectResponse>, PodmanError> {
	for name in [TRAEFIK_CONTAINER_NAME, podgate::PODGATE_CONTAINER_NAME] {
		if let Some(info) = podman.inspect(name).await?
			&& info.state.as_ref().and_then(|s| s.running) == Some(true)
		{
			return Ok(Some(info));
		}
	}
	Ok(None)
}

/// The host ports `info`'s container publishes.
fn published_host_ports(info: &bollard::models::ContainerInspectResponse) -> Vec<u16> {
	let mut ports: Vec<u16> = info
		.network_settings
		.as_ref()
		.and_then(|n| n.ports.as_ref())
		.into_iter()
		.flat_map(|p| p.values().flatten().flatten())
		.filter_map(|b| b.host_port.as_deref()?.parse().ok())
		.collect();
	ports.sort_unstable();
	ports.dedup();
	ports
}

/// How many `ESTABLISHED` sockets of a `/proc/net/tcp` or `/proc/net/tcp6` table have a local
/// port in `ports`.
fn count_established(table: &str, ports: &[u16]) -> u32 {
	let count = table
		.lines()
		.skip(1)
		.filter(|line| {
			let mut fields = line.split_whitespace().skip(1);
			let local = fields.next();
			let state = fields.nth(1);
			state == Some("01")
				&& local
					.and_then(|l| u16::from_str_radix(l.rsplit_once(':')?.1, 16).ok())
					.is_some_and(|p| ports.contains(&p))
		})
		.count();
	u32::try_from(count).unwrap_or(u32::MAX)
}

/// Open connections to the proxy's published ports, read from the host's socket tables: a
/// rootless proxy is reached through a forwarder on the host, so each client connection is a
/// socket there. `None` when no proxy runs or the tables cannot be read; a rootful server shows
/// none, since its ports are forwarded in the kernel and nothing resets them anyway.
pub async fn open_connections(podman: &Podman) -> Option<u32> {
	let info = running_proxy(podman).await.ok()??;
	let ports = published_host_ports(&info);
	if ports.is_empty() {
		return None;
	}
	let tcp = tokio::fs::read_to_string("/proc/net/tcp").await.ok()?;
	// IPv6 may be off on the host; its table is then absent and holds no connections.
	let tcp6 = tokio::fs::read_to_string("/proc/net/tcp6")
		.await
		.unwrap_or_default();
	Some(count_established(&tcp, &ports).saturating_add(count_established(&tcp6, &ports)))
}

/// Container that is started to make Traefik re-read its routes.
pub const REFRESH_CONTAINER_NAME: &str = "podkit-ingress-refresh";

/// Makes Traefik look at the addresses of its routed containers again.
///
/// Traefik rebuilds its routes on container `start` and `die` events only;
/// it never hears of a container joining or leaving a network, so it keeps
/// the address the container had on a network it just left. Starting a
/// throwaway container (it exits at once, and is kept so the next start is
/// cheap) emits those events without restarting Traefik. Verified with Podman
/// 6 and Traefik 3: the stale route answers again within a second.
///
/// # Errors
/// Podman is unreachable or refuses to create or start the container.
pub async fn refresh(podman: &Podman) -> Result<(), PodmanError> {
	if podman.inspect(TRAEFIK_CONTAINER_NAME).await?.is_none() {
		return Ok(());
	}
	if podman.inspect(REFRESH_CONTAINER_NAME).await?.is_none() {
		podman
			.create_container(ContainerSpec {
				name: REFRESH_CONTAINER_NAME.to_string(),
				image: TRAEFIK_IMAGE.to_string(),
				entrypoint: Some(vec!["/bin/true".to_string()]),
				network: NETWORK.to_string(),
				..Default::default()
			})
			.await?;
	}
	podman.start(REFRESH_CONTAINER_NAME).await
}

/// The networks Traefik reaches a routed container on: the one its label names. Without a label
/// (a container deployed before the label existed, or started outside podkit) Traefik takes one
/// of the container's networks at random on every reload, so it must be on all of them.
fn routed_networks_of(label: Option<&String>, networks: &[&str]) -> Vec<String> {
	match label {
		Some(label) => vec![label.clone()],
		None => networks.iter().map(|n| (*n).to_owned()).collect(),
	}
}

/// The networks Traefik should be on, given the network label of each routed
/// container: the labelled ones a container may be on (never the system network, a name Podman
/// would refuse, or a host-level one), deduplicated. A label that fails the check belongs to a
/// container that was not deployed by podkit and is ignored.
fn wanted_networks(labels: impl Iterator<Item = String>) -> Vec<String> {
	let mut out: Vec<String> = labels
		.filter(|n| crate::networks::valid_member_network(n))
		.collect();
	out.sort();
	out.dedup();
	out
}

fn config_hash(
	ingress: &Ingress,
	podman_socket: &str,
	file_provider: bool,
	tunnel: Option<std::net::Ipv4Addr>,
) -> String {
	let mut input = format!(
		"{TRAEFIK_IMAGE}|{}|{}|{:?}|{podman_socket}|per-network-routing|metrics-v1|api-v1|access-log-v1|{LATENCY_BUCKETS}",
		ingress.http_port, ingress.https_port, ingress.acme_email
	);
	// Only with a test CA, so an install without one keeps its hash and its Traefik.
	if let Some(directory) = &ingress.acme_directory {
		let _ = write!(input, "|ca:{directory}:{:?}", ingress.acme_ca_file);
	}
	// Likewise only when set: the private entrypoint and the file provider each replace the
	// proxy once, when they appear or go.
	if let Some(private) = &ingress.private {
		let _ = write!(
			input,
			"|private:{}:{}|private-forwarded-v1",
			private.host_ip, private.port
		);
	}
	if file_provider {
		input.push_str("|file-provider");
	}
	if let Some(cloudflared) = tunnel {
		let _ = write!(input, "|tunnel:{cloudflared}");
	}
	// Only with providers, so an install without any keeps its hash and its Traefik. The
	// version moves with every change of a provider's credentials, never the credentials.
	// In id order, whatever order they arrived in: the same set must never replace the proxy.
	let mut resolvers: Vec<_> = ingress.dns.iter().collect();
	resolvers.sort_by_key(|r| r.id);
	for resolver in resolvers {
		let _ = write!(
			input,
			"|dns:{}:{}:{}",
			resolver.id,
			resolver.version,
			resolver.zones.join(",")
		);
	}
	sha256_hex(&input)
}

/// Lowercase hex of `bytes`.
pub(crate) fn hex(bytes: &[u8]) -> String {
	bytes
		.iter()
		.fold(String::with_capacity(bytes.len() * 2), |mut out, b| {
			let _ = write!(out, "{b:02x}");
			out
		})
}

/// SHA-256 of `input`, in lowercase hex.
pub(crate) fn sha256_hex(input: &str) -> String {
	hex(&Sha256::digest(input.as_bytes()))
}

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
const DIAL_TIMEOUT_MS: u64 = 500;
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
		(format!("{base}.name"), format!("podkit-{service}")),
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
const PATH_PRIORITY: usize = 10_000;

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
fn path_rule(path: &PathRoute) -> (String, String) {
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
const NOBODY: &str = "255.255.255.255/32";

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

#[cfg(test)]
mod switch_tests;

#[cfg(test)]
mod tests {
	use super::*;

	fn ingress(http_port: u16) -> Ingress {
		Ingress {
			http_port,
			https_port: 443,
			acme_email: None,
			proxy: proto::Proxy::Traefik,
			acme_directory: None,
			acme_ca_file: None,
			dns: Vec::new(),
			private: None,
		}
	}

	fn rules() -> AccessRules {
		AccessRules {
			allow: vec!["10.0.0.0/8".to_string()],
			rate_average: Some(5),
			rate_burst: Some(10),
			basic_auth: vec!["ann:$2y$10$abc".to_string(), "bob:$2y$10$def".to_string()],
			security_headers: true,
			max_body_bytes: Some(1_048_576),
			..AccessRules::default()
		}
	}

	fn get<'a>(labels: &'a [(String, String)], key: &str) -> Option<&'a str> {
		labels
			.iter()
			.find(|(k, _)| k == key)
			.map(|(_, v)| v.as_str())
	}

	#[test]
	fn access_labels_write_every_middleware_and_chain_them_in_order() {
		let labels = access_labels("app-7", &rules(), true, &["app-7-secure".to_owned()]).unwrap();
		let m = |k: &str| get(&labels, &format!("traefik.http.middlewares.app-7-{k}"));
		assert_eq!(m("allow.ipallowlist.sourcerange"), Some("10.0.0.0/8"));
		assert_eq!(m("rate.ratelimit.average"), Some("5"));
		assert_eq!(m("rate.ratelimit.burst"), Some("10"));
		assert_eq!(
			m("auth.basicauth.users"),
			Some("ann:$2y$10$abc,bob:$2y$10$def")
		);
		assert_eq!(m("body.buffering.maxrequestbodybytes"), Some("1048576"));
		assert_eq!(m("headers.headers.stsseconds"), Some("31536000"));
		assert_eq!(m("headers.headers.framedeny"), Some("true"));
		assert_eq!(m("headers.headers.contenttypenosniff"), Some("true"));
		assert_eq!(
			m("headers.headers.referrerpolicy"),
			Some("strict-origin-when-cross-origin")
		);
		let chain = "app-7-allow,app-7-rate,app-7-auth,app-7-body,app-7-headers";
		assert_eq!(
			get(&labels, "traefik.http.routers.app-7.middlewares"),
			Some(chain)
		);
		assert_eq!(
			get(&labels, "traefik.http.routers.app-7-secure.middlewares"),
			Some(chain)
		);
	}

	#[test]
	fn access_labels_only_attach_to_routers_that_exist() {
		let labels = access_labels("app-7", &rules(), true, &[]).unwrap();
		assert!(get(&labels, "traefik.http.routers.app-7.middlewares").is_some());
		assert!(get(&labels, "traefik.http.routers.app-7-secure.middlewares").is_none());
		let none = access_labels(
			"app-7",
			&AccessRules::default(),
			true,
			&["app-7-secure".to_owned()],
		)
		.unwrap();
		assert!(none.is_empty());
	}

	#[test]
	fn access_labels_each_option_alone() {
		let only = |r: AccessRules| access_labels("s", &r, true, &[]).unwrap();
		let rate = only(AccessRules {
			rate_average: Some(2),
			..AccessRules::default()
		});
		assert_eq!(
			get(&rate, "traefik.http.middlewares.s-rate.ratelimit.burst"),
			Some("1")
		);
		assert_eq!(
			get(&rate, "traefik.http.routers.s.middlewares"),
			Some("s-rate")
		);
		let body = only(AccessRules {
			max_body_bytes: Some(10),
			..AccessRules::default()
		});
		assert_eq!(
			get(&body, "traefik.http.routers.s.middlewares"),
			Some("s-body")
		);
		let auth = only(AccessRules {
			basic_auth: vec!["a:b".into()],
			..AccessRules::default()
		});
		assert_eq!(
			get(&auth, "traefik.http.routers.s.middlewares"),
			Some("s-auth")
		);
		let headers = only(AccessRules {
			security_headers: true,
			..AccessRules::default()
		});
		assert_eq!(
			get(&headers, "traefik.http.routers.s.middlewares"),
			Some("s-headers")
		);
	}

	#[test]
	fn access_labels_turn_a_deny_list_into_the_ranges_that_remain() {
		let deny = AccessRules {
			deny: vec!["10.0.0.128/25".into()],
			allow: vec!["10.0.0.0/24".into()],
			..AccessRules::default()
		};
		let labels = access_labels("s", &deny, true, &[]).unwrap();
		assert_eq!(
			get(
				&labels,
				"traefik.http.middlewares.s-allow.ipallowlist.sourcerange"
			),
			Some("10.0.0.0/25")
		);
		// Everything denied: nobody gets in, rather than everybody.
		let all = AccessRules {
			deny: vec!["0.0.0.0/0".into(), "::/0".into()],
			..AccessRules::default()
		};
		let labels = access_labels("s", &all, true, &[]).unwrap();
		assert_eq!(
			get(
				&labels,
				"traefik.http.middlewares.s-allow.ipallowlist.sourcerange"
			),
			Some(NOBODY)
		);
		let bad = AccessRules {
			allow: vec!["nope".into()],
			..AccessRules::default()
		};
		assert!(access_labels("s", &bad, true, &[]).is_err());
	}

	#[test]
	fn routing_labels_key_by_service() {
		let hosts = ["a.example.com".to_string(), "b.example.com".to_string()];
		let labels = routing_labels("app-7", &hosts, 3000);
		assert!(labels.contains(&("traefik.enable".to_string(), "true".to_string())));
		assert!(labels.contains(&(
			"traefik.http.routers.app-7.rule".to_string(),
			"Host(`a.example.com`) || Host(`b.example.com`)".to_string()
		)));
		assert!(labels.contains(&(
			"traefik.http.services.app-7.loadbalancer.server.port".to_string(),
			"3000".to_string()
		)));
	}

	#[test]
	fn traefik_joins_only_the_networks_of_routed_containers() {
		let want = wanted_networks(
			["podkit-env-2", "podkit", "podkit-env-1", "podkit-env-2"]
				.into_iter()
				.map(String::from),
		);
		assert_eq!(want, ["podkit-env-1", "podkit-env-2"]);
		assert!(wanted_networks(std::iter::empty()).is_empty());
	}

	#[test]
	fn a_network_label_podman_would_refuse_or_that_is_not_a_member_network_is_ignored() {
		let want = wanted_networks(
			[
				"bad name",
				"host",
				"bridge",
				"",
				"podkit-env-3",
				"a/b",
				"imported-net",
			]
			.into_iter()
			.map(String::from),
		);
		assert_eq!(want, ["imported-net", "podkit-env-3"]);
	}

	/// A Podman API on a unix socket that keeps which containers are on which networks, answers
	/// the container and network inspects from that, and records every connect and disconnect as
	/// `"<verb> <network> <container>"`.
	struct FakeNetworks {
		_dir: tempfile::TempDir,
		podman: Podman,
		calls: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
	}

	/// The answer of Podman's container list filtered by network: the `running` containers
	/// of each network, and the `stopped` ones only when `all=true` is asked for.
	fn containers_on(
		uri: &axum::http::Uri,
		running: &[(String, Vec<String>)],
		stopped: &[(String, String)],
	) -> serde_json::Value {
		let url = reqwest::Url::parse(&format!("http://podman{uri}")).unwrap();
		let filters: serde_json::Value = url
			.query_pairs()
			.find(|(k, _)| k == "filters")
			.and_then(|(_, v)| serde_json::from_str(&v).ok())
			.unwrap_or_default();
		let net = filters["network"][0].as_str().unwrap_or_default();
		let running = running
			.iter()
			.filter(|(n, _)| n == net)
			.flat_map(|(_, c)| c);
		let all = url.query_pairs().any(|(k, v)| k == "all" && v == "true");
		let stopped = stopped
			.iter()
			.filter(|(n, _)| all && n == net)
			.map(|(_, c)| c);
		running
			.map(|c| (c, "running"))
			.chain(stopped.map(|c| (c, "exited")))
			.map(
				|(c, state)| serde_json::json!({ "Id": c, "Names": [format!("/{c}")], "State": state }),
			)
			.collect()
	}

	impl FakeNetworks {
		fn new(members: &[(&str, &[&str])]) -> Self {
			Self::with_stopped(members, &[])
		}

		/// `stopped` are `(network, container)` pairs: containers Podman's network inspect does
		/// not list, and its container list does.
		fn with_stopped(members: &[(&str, &[&str])], stopped: &[(&str, &str)]) -> Self {
			use std::sync::{Arc, Mutex};
			type State = (Vec<(String, Vec<String>)>, Vec<(String, String)>);
			let state: Arc<Mutex<State>> = Arc::new(Mutex::new((
				members
					.iter()
					.map(|(n, c)| ((*n).to_owned(), c.iter().map(|c| (*c).to_owned()).collect()))
					.collect(),
				stopped
					.iter()
					.map(|(n, c)| ((*n).to_owned(), (*c).to_owned()))
					.collect(),
			)));
			let calls = Arc::new(Mutex::new(Vec::new()));
			let (st, log) = (state, calls.clone());
			let app = axum::Router::new().fallback(
				move |method: axum::http::Method, uri: axum::http::Uri, body: axum::body::Bytes| {
					let (st, log) = (st.clone(), log.clone());
					async move {
						let path = uri.path().to_owned();
						let parts: Vec<&str> = path.split('/').skip(2).collect();
						let mut st = st.lock().unwrap();
						let json =
							|v: serde_json::Value| (axum::http::StatusCode::OK, v.to_string());
						match (method.as_str(), parts.as_slice()) {
							("GET", ["containers", name, "json"]) => {
								let on: serde_json::Map<String, serde_json::Value> =
									st.0.iter()
										.filter(|(_, c)| c.iter().any(|c| c == name))
										.map(|(n, _)| (n.clone(), serde_json::json!({})))
										.collect();
								if on.is_empty() {
									return (axum::http::StatusCode::NOT_FOUND, "{}".to_owned());
								}
								json(serde_json::json!({
									"Id": name, "Name": format!("/{name}"),
									"NetworkSettings": { "Networks": on },
								}))
							}
							("GET", ["containers", "json"]) => {
								json(containers_on(&uri, &st.0, &st.1))
							}
							("GET", ["networks", net]) => {
								let on: serde_json::Map<String, serde_json::Value> =
									st.0.iter()
										.find(|(n, _)| n == net)
										.map(|(_, c)| c.as_slice())
										.unwrap_or_default()
										.iter()
										.map(|c| (c.clone(), serde_json::json!({ "Name": c })))
										.collect();
								json(serde_json::json!({ "Name": net, "Containers": on }))
							}
							("POST", ["networks", "create"]) => {
								if String::from_utf8_lossy(&body).contains("bad name") {
									return (
										axum::http::StatusCode::INTERNAL_SERVER_ERROR,
										r#"{"message":"netavark: Invalid characters in network name"}"#
											.to_owned(),
									);
								}
								json(serde_json::json!({ "Id": "n", "Warning": "" }))
							}
							("POST", ["networks", net, verb]) => {
								let who = serde_json::from_slice::<serde_json::Value>(&body)
									.ok()
									.and_then(|b| b["Container"].as_str().map(str::to_owned))
									.unwrap_or_default();
								log.lock().unwrap().push(format!("{verb} {net} {who}"));
								let entry = st.0.iter_mut().find(|(n, _)| n == net);
								match (*verb, entry) {
									("disconnect", Some((_, c))) => c.retain(|c| *c != who),
									("connect", Some((_, c))) => c.push(who),
									_ => {}
								}
								json(serde_json::json!({}))
							}
							_ => (axum::http::StatusCode::NOT_FOUND, "{}".to_owned()),
						}
					}
				},
			);
			let dir = tempfile::tempdir().unwrap();
			let socket = dir.path().join("podman.sock");
			let listener = tokio::net::UnixListener::bind(&socket).unwrap();
			tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
			let podman = Podman::connect(&socket.display().to_string()).unwrap();
			Self {
				_dir: dir,
				podman,
				calls,
			}
		}

		fn calls(&self) -> Vec<String> {
			self.calls.lock().unwrap().clone()
		}
	}

	const TCP: &str = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000:0050 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 1
   1: 0A000001:0050 0B000001:C350 01 00000000:00000000 00:00000000 00000000     0        0 2
   2: 0A000001:0050 0B000001:C351 01 00000000:00000000 00:00000000 00000000     0        0 3
   3: 0A000001:01BB 0B000001:C352 01 00000000:00000000 00:00000000 00000000     0        0 4
   4: 0A000001:0050 0B000001:C353 06 00000000:00000000 00:00000000 00000000     0        0 5
   5: 0A000001:1F90 0B000001:C354 01 00000000:00000000 00:00000000 00000000     0        0 6
   6: 0A000001:C355 0A000001:0050 01 00000000:00000000 00:00000000 00000000     0        0 7
";

	const TCP6: &str = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000000000000000000000000000:01BB 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 1
   1: 0000000000000000FFFF00000A000001:01BB 0000000000000000FFFF00000B000001:C356 01 00000000:00000000 00:00000000 00000000     0        0 2
   2: 0000000000000000FFFF00000A000001:01BB 0000000000000000FFFF00000B000001:C357 06 00000000:00000000 00:00000000 00000000     0        0 3
";

	#[test]
	fn counts_only_established_sockets_on_the_published_ports() {
		assert_eq!(
			count_established(TCP, &[80, 443]),
			3,
			"two on 80 and one on 443; not the listener, the TIME_WAIT, port 8080, or a client of port 80"
		);
		assert_eq!(count_established(TCP, &[80, 443, 8080]), 4);
		assert_eq!(count_established(TCP6, &[80, 443]), 1);
		assert_eq!(count_established(TCP, &[]), 0);
		assert_eq!(count_established("", &[80]), 0);
	}

	#[test]
	fn the_published_host_ports_are_read_from_the_inspect() {
		use bollard::models::{ContainerInspectResponse, NetworkSettings, PortBinding};
		let bind = |port: &str| {
			Some(vec![PortBinding {
				host_ip: Some("0.0.0.0".to_owned()),
				host_port: Some(port.to_owned()),
			}])
		};
		let info = ContainerInspectResponse {
			network_settings: Some(NetworkSettings {
				ports: Some(
					[
						("80/tcp".to_owned(), bind("8080")),
						("443/tcp".to_owned(), bind("8443")),
						("8081/tcp".to_owned(), None),
					]
					.into(),
				),
				..Default::default()
			}),
			..Default::default()
		};
		assert_eq!(published_host_ports(&info), [8080, 8443]);
		assert!(published_host_ports(&ContainerInspectResponse::default()).is_empty());
	}

	#[tokio::test]
	async fn no_proxy_means_unknown_connections() {
		let fake = FakeNetworks::new(&[("podkit-env-1", &["podkit-app-1-2"])]);
		assert_eq!(open_connections(&fake.podman).await, None);
	}

	#[tokio::test]
	async fn the_proxy_never_leaves_a_network_it_is_on() {
		let fake = FakeNetworks::new(&[
			("podkit", &["podkit-traefik"]),
			("podkit-env-1", &["podkit-traefik"]),
			("podkit-env-2", &["podkit-traefik", "podkit-app-2-9"]),
		]);
		// No routed container is left on podkit-env-1, and the wanted list is empty.
		join_networks(&fake.podman, "podkit-traefik", &[])
			.await
			.unwrap();
		join_networks(&fake.podman, "podkit-traefik", &["podkit-env-2".to_owned()])
			.await
			.unwrap();
		assert_eq!(fake.calls(), Vec::<String>::new());
	}

	#[tokio::test]
	async fn a_network_the_proxy_cannot_join_does_not_stop_the_others() {
		let fake = FakeNetworks::new(&[
			("podkit", &["podkit-traefik"]),
			("podkit-env-3", &["podkit-app-3-1"]),
		]);
		join_networks(
			&fake.podman,
			"podkit-traefik",
			&["bad name".to_owned(), "podkit-env-3".to_owned()],
		)
		.await
		.unwrap();
		assert_eq!(fake.calls(), ["connect podkit-env-3 podkit-traefik"]);
	}

	#[tokio::test]
	async fn the_proxy_joins_a_wanted_network_it_is_not_on() {
		let fake = FakeNetworks::new(&[
			("podkit", &["podkit-traefik"]),
			("podkit-env-3", &["podkit-app-3-1"]),
		]);
		join_networks(&fake.podman, "podkit-traefik", &["podkit-env-3".to_owned()])
			.await
			.unwrap();
		assert_eq!(
			fake.calls(),
			["connect podkit-env-3 podkit-traefik"],
			"joined once, and no network was left"
		);
	}

	#[tokio::test]
	async fn a_network_with_an_app_on_it_keeps_the_proxies() {
		let fake = FakeNetworks::new(&[(
			"podkit-env-4",
			&["podkit-traefik", "podkit-podgate", "podkit-app-4-1"],
		)]);
		release_network(&fake.podman, "podkit-env-4").await.unwrap();
		assert_eq!(fake.calls(), Vec::<String>::new());
	}

	#[tokio::test]
	async fn the_proxies_alone_on_a_network_leave_it_once() {
		let fake = FakeNetworks::new(&[("podkit-env-5", &["podkit-traefik", "podkit-podgate"])]);
		release_network(&fake.podman, "podkit-env-5").await.unwrap();
		let mut calls = fake.calls();
		calls.sort();
		assert_eq!(
			calls,
			[
				"disconnect podkit-env-5 podkit-podgate",
				"disconnect podkit-env-5 podkit-traefik"
			]
		);
		release_network(&fake.podman, "podkit-env-5").await.unwrap();
		assert_eq!(fake.calls().len(), 2, "the second call has nothing to do");
		release_network(&fake.podman, "podkit-env-missing")
			.await
			.unwrap();
		assert_eq!(fake.calls().len(), 2, "a missing network is not an error");
	}

	#[tokio::test]
	async fn a_stopped_leftover_keeps_the_proxy_on_the_network() {
		let fake = FakeNetworks::with_stopped(
			&[("podkit-env-6", &["podkit-traefik"])],
			&[("podkit-env-6", "podkit-app-6-1")],
		);
		release_network(&fake.podman, "podkit-env-6").await.unwrap();
		assert_eq!(
			fake.calls(),
			Vec::<String>::new(),
			"the proxy stays: the network cannot be removed with the leftover on it"
		);
		assert_eq!(
			fake.podman.network_members("podkit-env-6").await.unwrap(),
			["podkit-app-6-1", "podkit-traefik"]
		);
	}

	#[test]
	fn a_network_is_released_only_when_the_proxies_alone_are_on_it() {
		let on = |names: &[&str]| names.iter().map(ToString::to_string).collect::<Vec<_>>();
		assert_eq!(
			releasable_proxies(&on(&["podkit-traefik"])),
			["podkit-traefik"]
		);
		assert_eq!(
			releasable_proxies(&on(&["podkit-podgate", "podkit-traefik"])),
			["podkit-podgate", "podkit-traefik"]
		);
		assert!(releasable_proxies(&on(&["podkit-traefik", "podkit-app-1-2"])).is_empty());
		assert!(releasable_proxies(&on(&[])).is_empty());
	}

	#[test]
	fn an_unlabelled_routed_container_is_reached_on_every_network_it_is_on() {
		let label = "podkit-env-3".to_string();
		assert_eq!(
			routed_networks_of(Some(&label), &["podkit-env-9", "podkit-net-1"]),
			["podkit-env-3"]
		);
		assert_eq!(
			routed_networks_of(None, &["podkit", "podkit-env-9", "podkit-net-1"]),
			["podkit", "podkit-env-9", "podkit-net-1"]
		);
	}

	#[test]
	fn traefik_metrics_are_not_exposed_publicly() {
		for acme in [None, Some("ops@example.com".to_string())] {
			let ingress = Ingress {
				acme_email: acme,
				..ingress(80)
			};
			let command = traefik_command(&ingress, false, None);
			// Prometheus is on, on its own entrypoint, bound to the container's loopback.
			assert!(command.contains(&"--metrics.prometheus=true".to_string()));
			assert!(command.contains(&"--metrics.prometheus.entrypoint=metrics".to_string()));
			assert!(command.contains(&format!(
				"--entrypoints.metrics.address={METRICS_ADDRESS}:{METRICS_PORT}"
			)));
			assert_eq!(METRICS_ADDRESS, "127.0.0.1");
			// Nothing publishes it: only the web and websecure ports leave the container.
			let ports = published_ports(&ingress);
			assert!(
				ports
					.iter()
					.all(|p| matches!(p.container, 80 | 443) && p.container != METRICS_PORT),
				"{ports:?}"
			);
			// The metrics entrypoint is not one of the public ones. The API and dashboard are
			// served on the entrypoint named `traefik` alone, which is bound to the loopback.
			assert!(
				command
					.iter()
					.filter(|a| a.starts_with("--api"))
					.eq(["--api.insecure=true"])
			);
			assert!(command.contains(&format!(
				"--entrypoints.traefik.address={METRICS_ADDRESS}:{API_PORT}"
			)));
			assert!(
				command
					.iter()
					.filter(|a| a.contains(&format!(":{METRICS_PORT}")))
					.all(|a| a.contains(&format!("{METRICS_ADDRESS}:{METRICS_PORT}")))
			);
		}
	}

	fn dns_host(host: &str, provider: i64) -> DnsHost {
		DnsHost {
			host: host.to_string(),
			provider,
			cert: None,
		}
	}

	fn resolver(id: i64, kind: DnsKind) -> DnsResolver {
		DnsResolver {
			id,
			kind,
			zones: vec!["example.com".to_string()],
			version: 1,
		}
	}

	#[test]
	fn a_wildcard_router_matches_one_label_and_names_the_certificate() {
		let labels = secure_routing_labels(
			"app-7",
			&["plain.example.com".to_string()],
			&[
				dns_host("*.apps.example.com", 5),
				dns_host("internal.example.com", 5),
				dns_host("other.example.org", 9),
			],
		);
		let get = |k: &str| get(&labels, k);
		assert_eq!(
			get("traefik.http.routers.app-7-secure.tls.certresolver"),
			Some("le")
		);
		assert_eq!(
			get("traefik.http.routers.app-7-secure-dns5.rule"),
			Some("Host(`internal.example.com`)")
		);
		assert_eq!(
			get("traefik.http.routers.app-7-secure-dns5.tls.certresolver"),
			Some("le-dns-5")
		);
		assert_eq!(
			get("traefik.http.routers.app-7-secure-dns5-wild.rule"),
			Some(r"HostRegexp(`^[^.]+\.apps\.example\.com$`)")
		);
		assert_eq!(
			get("traefik.http.routers.app-7-secure-dns5-wild.tls.certresolver"),
			Some("le-dns-5")
		);
		assert_eq!(
			get("traefik.http.routers.app-7-secure-dns5-wild.tls.domains[0].main"),
			Some("*.apps.example.com")
		);
		// A wildcard must lose to any exact host, whose rule is shorter: only wildcards are
		// ranked, and the lowest.
		assert_eq!(
			get("traefik.http.routers.app-7-secure-dns5-wild.priority"),
			Some("1")
		);
		for exact in ["app-7-secure", "app-7-secure-dns5", "app-7-secure-dns9"] {
			assert_eq!(
				get(&format!("traefik.http.routers.{exact}.priority")),
				None,
				"{exact}"
			);
		}
		assert_eq!(
			get("traefik.http.routers.app-7-secure-dns9.rule"),
			Some("Host(`other.example.org`)")
		);
		assert_eq!(
			get("traefik.http.routers.app-7-secure-dns9.tls.domains[0].main"),
			None
		);
		assert_eq!(
			secure_routers(
				"app-7",
				&["plain.example.com".to_string()],
				&[
					dns_host("a.example.org", 9),
					dns_host("*.b.example.com", 5),
					dns_host("c.example.com", 5)
				]
			),
			[
				"app-7-secure",
				"app-7-secure-dns5",
				"app-7-secure-dns5-wild",
				"app-7-secure-dns9"
			]
		);
	}

	fn redirect_routing(
		https_hosts: &[&str],
		paths: &[(&str, &str)],
		redirect_https: bool,
	) -> proto::Routing {
		proto::Routing {
			https_hosts: https_hosts.iter().map(ToString::to_string).collect(),
			paths: paths
				.iter()
				.map(|(host, prefix)| PathRoute {
					host: (*host).to_string(),
					prefix: (*prefix).to_string(),
					strip: false,
					provider: None,
					upstream_host: None,
				})
				.collect(),
			access: Some(AccessRules {
				redirect_https,
				..AccessRules::default()
			}),
			http_hosts: Vec::new(),
			dns_hosts: Vec::new(),
			www: Vec::new(),
			https_port: None,
			edge_hosts: Vec::new(),
			tunnel_hosts: Vec::new(),
			request_log: false,
		}
	}

	fn router_labels(labels: &[(String, String)]) -> Vec<(&str, &str)> {
		labels
			.iter()
			.filter(|(k, _)| k.starts_with("traefik.http.routers."))
			.map(|(k, v)| (k.as_str(), v.as_str()))
			.collect()
	}

	#[test]
	fn a_host_shared_by_path_gets_a_redirect_router_per_path_and_none_that_repeat() {
		// App 1 owns `/a`; app 2 owns the rest of the host and `/b`.
		let first = redirect_labels(
			"app-1",
			&redirect_routing(&[], &[("shop.example.com", "/a")], true),
		);
		let second = redirect_labels(
			"app-2",
			&redirect_routing(&["shop.example.com"], &[("shop.example.com", "/b")], true),
		);
		let path_rule =
			|p: &str| format!("Host(`shop.example.com`) && (Path(`{p}`) || PathPrefix(`{p}/`))");
		assert_eq!(
			router_labels(&first),
			[
				(
					"traefik.http.routers.app-1-redirect-path0.rule",
					path_rule("/a").as_str()
				),
				(
					"traefik.http.routers.app-1-redirect-path0.entrypoints",
					"web"
				),
				("traefik.http.routers.app-1-redirect-path0.service", "app-1"),
				(
					"traefik.http.routers.app-1-redirect-path0.middlewares",
					"app-1-https"
				),
				(
					"traefik.http.routers.app-1-redirect-path0.priority",
					"10061"
				),
			]
		);
		assert_eq!(
			router_labels(&second),
			[
				(
					"traefik.http.routers.app-2-redirect-https.rule",
					"Host(`shop.example.com`)"
				),
				(
					"traefik.http.routers.app-2-redirect-https.entrypoints",
					"web"
				),
				("traefik.http.routers.app-2-redirect-https.service", "app-2"),
				(
					"traefik.http.routers.app-2-redirect-https.middlewares",
					"app-2-https"
				),
				(
					"traefik.http.routers.app-2-redirect-path0.rule",
					path_rule("/b").as_str()
				),
				(
					"traefik.http.routers.app-2-redirect-path0.entrypoints",
					"web"
				),
				("traefik.http.routers.app-2-redirect-path0.service", "app-2"),
				(
					"traefik.http.routers.app-2-redirect-path0.middlewares",
					"app-2-https"
				),
				(
					"traefik.http.routers.app-2-redirect-path0.priority",
					"10061"
				),
			]
		);
		// No rule is declared twice across the applications.
		let mut rules: Vec<&str> = [&first, &second]
			.into_iter()
			.flat_map(|l| l.iter())
			.filter(|(k, _)| k.rsplit('.').next() == Some("rule"))
			.map(|(_, v)| v.as_str())
			.collect();
		rules.sort_unstable();
		rules.dedup();
		assert_eq!(rules.len(), 3);
	}

	#[test]
	fn a_host_in_two_places_is_matched_once_and_without_redirect_nothing_is_written() {
		let labels = redirect_labels(
			"app-1",
			&redirect_routing(
				&["shop.example.com", "shop.example.com"],
				&[("shop.example.com", "/a")],
				true,
			),
		);
		assert_eq!(
			get(&labels, "traefik.http.routers.app-1-redirect-https.rule"),
			Some("Host(`shop.example.com`)")
		);
		assert!(
			redirect_labels(
				"app-1",
				&redirect_routing(&["shop.example.com"], &[("shop.example.com", "/a")], false)
			)
			.is_empty()
		);
	}

	#[test]
	fn a_path_route_is_its_own_router_above_the_hosts_own_routers() {
		let route = |prefix: &str, strip: bool, provider: Option<i64>| PathRoute {
			host: "shop.example.com".to_string(),
			prefix: prefix.to_string(),
			strip,
			provider,
			upstream_host: None,
		};
		let paths = [route("/api", true, None), route("/api/v1", false, Some(3))];
		let labels = path_labels("app-1", &paths);
		assert_eq!(
			path_routers("app-1", &paths),
			["app-1-secure-path0", "app-1-secure-path1"]
		);
		let router = |n: u8, key: &str| {
			get(
				&labels,
				&format!("traefik.http.routers.app-1-secure-path{n}.{key}"),
			)
		};
		// `/apix` is not under `/api`.
		assert_eq!(
			router(0, "rule"),
			Some("Host(`shop.example.com`) && (Path(`/api`) || PathPrefix(`/api/`))")
		);
		assert_eq!(router(0, "tls.certresolver"), Some("le"));
		assert_eq!(router(1, "tls.certresolver"), Some("le-dns-3"));
		assert_eq!(router(0, "entrypoints"), Some("websecure"));
		assert_eq!(router(0, "service"), Some("app-1"));
		// A deeper prefix outranks a shallower one, and both outrank any host-only rule.
		let priority = |n: u8| router(n, "priority").unwrap().parse::<usize>().unwrap();
		assert!(priority(1) > priority(0) && priority(0) > PATH_PRIORITY);
		// Only the stripped route has the middleware.
		assert_eq!(
			get(
				&labels,
				"traefik.http.middlewares.app-1-secure-path0-strip.stripprefix.prefixes"
			),
			Some("/api")
		);
		assert_eq!(router(0, "middlewares"), Some("app-1-secure-path0-strip"));
		assert_eq!(router(1, "middlewares"), None);
		assert!(path_labels("app-1", &[]).is_empty());
	}

	#[test]
	fn previews_under_a_wildcard_share_its_certificate() {
		let under = |host: &str| DnsHost {
			host: host.to_string(),
			provider: 5,
			cert: Some("*.preview.example.com".to_string()),
		};
		let hosts = [
			under("pr-1-web.preview.example.com"),
			under("pr-1-api.preview.example.com"),
			dns_host("exact.example.com", 5),
		];
		let labels = secure_routing_labels("app-7", &[], &hosts);
		let get = |k: &str| get(&labels, k);
		assert_eq!(
			get("traefik.http.routers.app-7-secure-dns5-cert.rule"),
			Some("Host(`pr-1-web.preview.example.com`) || Host(`pr-1-api.preview.example.com`)")
		);
		assert_eq!(
			get("traefik.http.routers.app-7-secure-dns5-cert.tls.certresolver"),
			Some("le-dns-5")
		);
		// The certificate it names is the wildcard, once for both hosts, so no order is made
		// for either host.
		assert_eq!(
			get("traefik.http.routers.app-7-secure-dns5-cert.tls.domains[0].main"),
			Some("*.preview.example.com")
		);
		assert_eq!(
			get("traefik.http.routers.app-7-secure-dns5-cert.tls.domains[1].main"),
			None
		);
		assert_eq!(
			get("traefik.http.routers.app-7-secure-dns5-cert.priority"),
			None
		);
		// An exact host with no wildcard still names its own certificate.
		assert_eq!(
			get("traefik.http.routers.app-7-secure-dns5.tls.domains[0].main"),
			None
		);
		assert_eq!(
			secure_routers("app-7", &[], &hosts),
			["app-7-secure-dns5", "app-7-secure-dns5-cert"]
		);
	}

	#[test]
	fn middlewares_attach_to_every_secure_router() {
		let secure = secure_routers("app-7", &[], &[dns_host("a.example.org", 9)]);
		let labels = retry_labels("app-7", &secure);
		assert_eq!(
			get(
				&labels,
				"traefik.http.routers.app-7-secure-dns9.middlewares"
			),
			Some("app-7-retry")
		);
		assert_eq!(
			get(&labels, "traefik.http.routers.app-7-secure.middlewares"),
			None
		);
	}

	#[test]
	fn each_provider_is_a_resolver_with_its_own_storage_and_the_test_ca() {
		let mut ingress = ingress(80);
		ingress.acme_email = Some("ops@example.com".to_string());
		ingress.dns = vec![resolver(5, DnsKind::Webhook), resolver(6, DnsKind::Rfc2136)];
		let command = traefik_command(&ingress, false, None);
		let has = |flag: &str| command.iter().any(|c| c == flag);
		assert!(has(
			"--certificatesresolvers.le-dns-5.acme.dnschallenge.provider=httpreq"
		));
		assert!(has(
			"--certificatesresolvers.le-dns-6.acme.dnschallenge.provider=rfc2136"
		));
		assert!(has(
			"--certificatesresolvers.le-dns-5.acme.storage=/letsencrypt/acme-dns-5.json"
		));
		assert!(has(
			"--certificatesresolvers.le-dns-6.acme.storage=/letsencrypt/acme-dns-6.json"
		));
		assert!(!command.iter().any(|c| c.contains("caserver")));
		// A public staging directory keeps lego's propagation check.
		ingress.acme_directory =
			Some("https://acme-staging-v02.api.letsencrypt.org/directory".to_string());
		let staging = traefik_command(&ingress, false, None);
		assert!(staging.iter().any(|c| {
			c.starts_with("--certificatesresolvers.le-dns-5.acme.caserver=https://acme-staging")
		}));
		assert!(!staging.iter().any(|c| c.contains("disablechecks")));
		// A private root means a private CA and DNS, where the check cannot work.
		ingress.acme_directory = Some("https://pebble:14000/dir".to_string());
		ingress.acme_ca_file = Some("/ca.pem".to_string());
		let command = traefik_command(&ingress, false, None);
		for id in [5, 6] {
			assert!(command.contains(&format!(
				"--certificatesresolvers.le-dns-{id}.acme.dnschallenge.propagation.disablechecks=true"
			)));
		}
		assert!(!command.iter().any(|c| c.contains("le.acme.dnschallenge")));
		for name in ["le", "le-dns-5", "le-dns-6"] {
			assert!(
				command.contains(&format!(
					"--certificatesresolvers.{name}.acme.caserver=https://pebble:14000/dir"
				)),
				"{name}"
			);
		}
		// No email, no HTTPS: nothing to resolve.
		ingress.acme_email = None;
		assert!(
			!traefik_command(&ingress, false, None)
				.iter()
				.any(|c| c.contains("certificatesresolvers"))
		);
	}

	#[test]
	fn the_test_ca_changes_the_hash_only_when_set() {
		let base = config_hash(&ingress(80), "/run/podman.sock", false, None);
		let mut with = ingress(80);
		with.acme_directory = Some("https://pebble:14000/dir".to_string());
		assert_ne!(base, config_hash(&with, "/run/podman.sock", false, None));
		with.acme_ca_file = Some("/ca.pem".to_string());
		assert_ne!(
			config_hash(
				&Ingress {
					acme_ca_file: None,
					..with.clone()
				},
				"/run/podman.sock",
				false,
				None,
			),
			config_hash(&with, "/run/podman.sock", false, None)
		);
	}

	#[test]
	fn no_hosts_no_router() {
		assert_eq!(
			secure_routing_labels("app-7", &[], &[]),
			Vec::<(String, String)>::new()
		);
		let labels = routing_labels("app-7", &[], 3000);
		assert!(labels.iter().all(|(k, _)| !k.contains(".routers.")));
	}

	#[test]
	fn config_hash_tracks_every_input() {
		let base = config_hash(&ingress(80), "/run/podman.sock", false, None);
		assert_eq!(base.len(), 64);
		assert_eq!(
			base,
			config_hash(&ingress(80), "/run/podman.sock", false, None)
		);
		assert_ne!(
			base,
			config_hash(&ingress(8080), "/run/podman.sock", false, None)
		);
		assert_ne!(base, config_hash(&ingress(80), "/other.sock", false, None));
		let with_acme = Ingress {
			acme_email: Some("ops@example.com".to_string()),
			..ingress(80)
		};
		assert_ne!(
			base,
			config_hash(&with_acme, "/run/podman.sock", false, None)
		);

		let provider = |version| proto::DnsResolver {
			id: 3,
			kind: proto::DnsKind::Webhook,
			zones: vec!["example.com".to_owned()],
			version,
		};
		let with_dns = |version| Ingress {
			dns: vec![provider(version)],
			..ingress(80)
		};
		let socket = "/run/podman.sock";
		assert_ne!(base, config_hash(&with_dns(1), socket, false, None));
		assert_eq!(
			config_hash(&with_dns(1), socket, false, None),
			config_hash(&with_dns(1), socket, false, None)
		);
		assert_ne!(
			config_hash(&with_dns(1), socket, false, None),
			config_hash(&with_dns(2), socket, false, None),
			"a rotated credential replaces the proxy"
		);

		let other = proto::DnsResolver {
			id: 9,
			kind: proto::DnsKind::Rfc2136,
			zones: vec!["example.org".to_owned()],
			version: 1,
		};
		let both = |first: &proto::DnsResolver, second: &proto::DnsResolver| Ingress {
			dns: vec![first.clone(), second.clone()],
			..ingress(80)
		};
		assert_eq!(
			config_hash(&both(&provider(1), &other), socket, false, None),
			config_hash(&both(&other, &provider(1)), socket, false, None),
			"the order the providers arrive in does not change the hash"
		);
	}

	fn with_private(ip: &str, port: u16) -> Ingress {
		Ingress {
			private: Some(proto::PrivateEntry {
				host_ip: ip.to_string(),
				port,
			}),
			..ingress(80)
		}
	}

	#[test]
	fn the_private_entrypoint_is_one_more_entrypoint_published_on_its_address_only() {
		let plain = traefik_command(&ingress(80), false, None);
		assert!(!plain.iter().any(|c| c.contains("private")));
		assert_eq!(published_ports(&ingress(80)).len(), 1);

		let with = with_private("10.0.0.7", 9100);
		assert!(
			traefik_command(&with, false, None)
				.contains(&"--entrypoints.private.address=:9100".to_string())
		);
		let ports = published_ports(&with);
		assert_eq!(
			ports.last().unwrap(),
			&PublishedPort {
				host: 9100,
				container: 9100,
				protocol: proto::Protocol::Tcp,
				host_ip: Some("10.0.0.7".to_string()),
			}
		);
		assert!(
			ports[..ports.len() - 1].iter().all(|p| p.host_ip.is_none()),
			"nothing else is bound to a chosen address"
		);
	}

	#[test]
	fn the_file_provider_is_a_flag_pair_that_only_a_routes_file_adds() {
		let off = traefik_command(&ingress(80), false, None);
		let on = traefik_command(&ingress(80), true, None);
		assert!(!off.iter().any(|c| c.contains("providers.file")));
		assert!(on.contains(&"--providers.file.directory=/dynamic".to_string()));
		assert!(on.contains(&"--providers.file.watch=true".to_string()));
		assert_eq!(on.len(), off.len() + 2);
	}

	#[test]
	fn the_tunnel_entrypoint_trusts_cloudflared_alone_and_is_not_published() {
		let cloudflared: std::net::Ipv4Addr = "10.89.0.254".parse().unwrap();
		let off = traefik_command(&ingress(80), false, None);
		let on = traefik_command(&ingress(80), false, Some(cloudflared));
		assert!(!off.iter().any(|c| c.contains("entrypoints.tunnel")));
		assert_eq!(
			on.iter().filter(|c| !off.contains(c)).collect::<Vec<_>>(),
			[
				"--entrypoints.tunnel.address=:8081",
				"--entrypoints.tunnel.forwardedheaders.trustedips=10.89.0.254/32",
				"--entrypoints.tunnel.observability.accesslogs=false",
			]
		);
		assert!(
			published_ports(&ingress(80))
				.iter()
				.all(|p| p.container != proto::TUNNEL_PORT)
		);
		let socket = "/run/podman.sock";
		let base = config_hash(&ingress(80), socket, false, None);
		let with = config_hash(&ingress(80), socket, false, Some(cloudflared));
		assert_ne!(base, with, "the entrypoint replaces Traefik once");
		assert_ne!(
			with,
			config_hash(
				&ingress(80),
				socket,
				false,
				Some("10.90.0.254".parse().unwrap())
			)
		);
	}

	#[test]
	fn the_private_entrypoint_and_the_routes_file_each_replace_traefik_once() {
		let socket = "/run/podman.sock";
		let base = config_hash(&ingress(80), socket, false, None);
		let private = config_hash(&with_private("10.0.0.7", 8480), socket, false, None);
		let file = config_hash(&ingress(80), socket, true, None);
		let both = config_hash(&with_private("10.0.0.7", 8480), socket, true, None);
		let all = [&base, &private, &file, &both];
		for (i, a) in all.iter().enumerate() {
			for b in &all[i + 1..] {
				assert_ne!(a, b);
			}
		}
		assert_eq!(
			private,
			config_hash(&with_private("10.0.0.7", 8480), socket, false, None)
		);
		assert_ne!(
			private,
			config_hash(&with_private("10.0.0.8", 8480), socket, false, None)
		);
		assert_ne!(
			private,
			config_hash(&with_private("10.0.0.7", 8481), socket, false, None)
		);
	}

	#[test]
	fn the_private_entry_needs_an_address_and_a_port_no_other_listener_has() {
		assert!(validate_private(&ingress(80)).is_ok());
		assert!(validate_private(&with_private("10.0.0.7", 8480)).is_ok());
		assert!(validate_private(&with_private("fd00::7", 8480)).is_ok());
		for (ip, port) in [
			("not-an-ip", 8480),
			("", 8480),
			("10.0.0.7:80", 8480),
			("10.0.0.7", 0),
			("10.0.0.7", 80),
			("10.0.0.7", 443),
			("10.0.0.7", METRICS_PORT),
		] {
			assert!(
				validate_private(&with_private(ip, port)).is_err(),
				"{ip} {port}"
			);
		}
	}

	#[test]
	fn traefik_serves_its_api_on_loopback_only_and_no_port_is_published_for_it() {
		let command = traefik_command(&ingress(80), false, None);
		assert!(command.contains(&"--api.insecure=true".to_string()));
		assert!(command.contains(&format!(
			"--entrypoints.traefik.address=127.0.0.1:{API_PORT}"
		)));
		assert!(
			published_ports(&with_private("10.0.0.7", 8480))
				.iter()
				.all(|p| p.container != API_PORT)
		);
		assert!(validate_private(&with_private("10.0.0.7", API_PORT)).is_err());
	}

	#[test]
	fn a_container_is_routed_when_a_server_has_its_address_and_not_a_longer_one() {
		let servers = [
			"http://10.89.0.5:80".to_string(),
			"http://[fd00::7]:3000".to_string(),
		];
		assert!(routes_to(&servers, "10.89.0.5"));
		assert!(routes_to(&servers, "fd00::7"));
		assert!(!routes_to(&servers, "10.89.0.50"));
		assert!(!routes_to(&servers, "10.89.0.6"));
		assert!(!routes_to(&servers, ""));
		assert!(!routes_to(&[], "10.89.0.5"));
		// A replica with an address on two networks is gone only when both are.
		let both = ["10.89.0.5".to_owned(), "10.90.0.5".to_owned()];
		assert!(any_routed(&servers, &both));
		assert!(!any_routed(&servers, &["10.89.0.50".to_owned()]));
		assert!(!any_routed(&servers, &[]));
	}

	#[test]
	fn the_private_entrypoint_trusts_forwarded_headers_and_only_that_entrypoint() {
		let flags = [
			"--entrypoints.private.forwardedheaders.insecure=true",
			"--entrypoints.private.forwardedheaders.notappendxforwardedfor=true",
		];
		let with = traefik_command(&with_private("10.0.0.7", 8480), false, None);
		for flag in flags {
			assert!(with.contains(&flag.to_string()), "{flag}");
		}
		let without = traefik_command(&ingress(80), false, None);
		assert!(
			!without.iter().any(|c| c.contains("forwardedheaders")),
			"no private entrypoint, no forwarded headers settings: {without:?}"
		);
	}

	#[test]
	fn edge_labels_name_hosts_on_the_private_entrypoint_and_nothing_about_tls() {
		let hosts = ["a.example.com".to_string(), "b.example.com".to_string()];
		assert_eq!(
			edge_labels("app-7", &hosts),
			[
				(
					"traefik.http.routers.app-7-edge.rule".to_string(),
					"Host(`a.example.com`) || Host(`b.example.com`)".to_string()
				),
				(
					"traefik.http.routers.app-7-edge.entrypoints".to_string(),
					"private".to_string()
				),
				(
					"traefik.http.routers.app-7-edge.service".to_string(),
					"app-7".to_string()
				),
			]
		);
		assert!(edge_labels("app-7", &[]).is_empty());
		assert!(edge_routers("app-7", &[]).is_empty());
	}

	#[test]
	fn a_wildcard_edge_host_is_its_own_low_priority_router() {
		let hosts = ["*.example.com".to_string(), "www.example.com".to_string()];
		let labels = edge_labels("app-7", &hosts);
		assert_eq!(
			get(&labels, "traefik.http.routers.app-7-edge.rule"),
			Some("Host(`www.example.com`)")
		);
		assert_eq!(
			get(&labels, "traefik.http.routers.app-7-edge-wild.rule"),
			Some("HostRegexp(`^[^.]+\\.example\\.com$`)")
		);
		assert_eq!(
			get(&labels, "traefik.http.routers.app-7-edge-wild.priority"),
			Some("1")
		);
		assert_eq!(
			get(&labels, "traefik.http.routers.app-7-edge.priority"),
			None
		);
		assert_eq!(
			edge_routers("app-7", &hosts),
			["app-7-edge", "app-7-edge-wild"]
		);
		assert_eq!(edge_routers("app-7", &hosts[..1]), ["app-7-edge-wild"]);
	}

	#[test]
	fn host_names_a_rule_can_hold() {
		for ok in ["a.example.com", "a-b.c1.example.org", "localhost"] {
			assert!(valid_host(ok, false), "{ok}");
		}
		for bad in [
			"",
			"a b",
			"a`b",
			"a..b",
			"-a.com",
			"a-.com",
			"*.a.com",
			"a.com.",
			&"a".repeat(64),
		] {
			assert!(!valid_host(bad, false), "{bad}");
		}
		assert!(valid_host("*.example.com", true));
		assert!(!valid_host("*", true));
		assert!(!valid_host("*.*.example.com", true));
	}

	#[test]
	fn the_services_of_a_container_are_named_once_each_by_its_labels() {
		let labels = [
			("traefik.enable", "true"),
			("traefik.http.routers.web.rule", "Host(`a.test`)"),
			("traefik.http.services.web.loadbalancer.server.port", "80"),
			("traefik.http.services.web.loadbalancer.sticky", "true"),
			("traefik.http.services.api.loadbalancer.server.port", "81"),
		]
		.into_iter()
		.map(|(k, v)| (k.to_owned(), v.to_owned()))
		.collect();
		assert_eq!(traefik_services(&labels), ["api", "web"]);
	}
}

#[cfg(test)]
mod filter_tests {
	use std::sync::{Arc, Mutex};

	use axum::body::{Body, Bytes};
	use axum::http::{Method, StatusCode, Uri};
	use proto::Ingress;

	use super::{PODKIT_ONLY, ensure_traefik, unfiltered_routes};
	use crate::podman::Podman;

	/// A Podman with `routed` containers and, with `cmd`, a Traefik started with it; records the
	/// containers it is asked to create.
	fn fake(
		routed: &'static str,
		cmd: Option<String>,
	) -> (tempfile::TempDir, Podman, Arc<Mutex<Vec<String>>>) {
		let created = Arc::new(Mutex::new(Vec::<String>::new()));
		let seen = created.clone();
		let app = axum::Router::new().fallback(move |method: Method, uri: Uri, body: Bytes| {
			let (seen, cmd) = (seen.clone(), cmd.clone());
			async move {
				let path = uri.path().to_owned();
				let ok = |b: String| (StatusCode::OK, Body::from(b));
				if method == Method::POST && path.ends_with("/containers/create") {
					seen.lock()
						.unwrap()
						.push(String::from_utf8_lossy(&body).into_owned());
					return (
						StatusCode::CREATED,
						Body::from(r#"{"Id":"t","Warnings":[]}"#),
					);
				}
				if path.ends_with("/containers/json") {
					return ok(routed.to_owned());
				}
				if path.ends_with("/containers/podkit-traefik/json") {
					return match cmd {
						Some(cmd) => ok(serde_json::json!({
							"Config": { "Cmd": [cmd], "Labels": {} },
						})
						.to_string()),
						None => (StatusCode::NOT_FOUND, Body::from(r#"{"message":"no"}"#)),
					};
				}
				if path.ends_with("/networks/create") {
					return (
						StatusCode::CREATED,
						Body::from(r#"{"Id":"n","Warning":""}"#),
					);
				}
				if path.contains("/images/") {
					return ok(r#"{"Id":"sha256:aaa","Config":{}}"#.to_owned());
				}
				ok("{}".to_owned())
			}
		});
		let dir = tempfile::tempdir().unwrap();
		let socket = dir.path().join("podman.sock");
		let listener = tokio::net::UnixListener::bind(&socket).unwrap();
		tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
		let podman = Podman::connect(&socket.display().to_string()).unwrap();
		(dir, podman, created)
	}

	const RELAY: &str = r#"[{"Id":"r","Names":["/podkit-dash"],"Labels":{"traefik.enable":"true"}},
		{"Id":"a","Names":["/app-1-x"],"Labels":{"traefik.enable":"true","podkit.service":"app-1"}}]"#;
	const OWN: &str = r#"[{"Id":"a","Names":["/app-1-x"],
		"Labels":{"traefik.enable":"true","podkit.service":"app-1"}}]"#;

	/// Whether the Traefik that `ensure` created is limited to podkit's containers.
	async fn created_filtered(routed: &'static str, cmd: Option<String>) -> bool {
		let (dir, podman, created) = fake(routed, cmd);
		let ingress = Ingress {
			http_port: 80,
			https_port: 443,
			acme_email: None,
			proxy: proto::Proxy::Traefik,
			acme_directory: None,
			acme_ca_file: None,
			dns: Vec::new(),
			private: None,
		};
		ensure_traefik(&podman, &ingress, "/run/podman.sock", dir.path())
			.await
			.unwrap();
		let created = created.lock().unwrap();
		assert_eq!(created.len(), 1);
		assert!(created[0].contains("--providers.docker.exposedbydefault=false"));
		created[0].contains("providers.docker.constraints")
	}

	#[tokio::test]
	async fn the_filter_waits_while_it_would_cut_a_route_off_and_then_stays() {
		assert!(created_filtered(OWN, None).await);
		assert!(!created_filtered(RELAY, None).await);
		assert!(!created_filtered(RELAY, Some("--old".to_owned())).await);
		assert!(created_filtered(RELAY, Some(PODKIT_ONLY.to_owned())).await);
	}

	#[tokio::test]
	async fn only_an_unfiltered_proxy_reports_what_podkit_did_not_make() {
		let (_dir, podman, _) = fake(RELAY, Some("--old".to_owned()));
		assert_eq!(unfiltered_routes(&podman).await.unwrap(), ["podkit-dash"]);
		let (_dir, podman, _) = fake(RELAY, Some(PODKIT_ONLY.to_owned()));
		assert!(unfiltered_routes(&podman).await.unwrap().is_empty());
		let (_dir, podman, _) = fake(RELAY, None);
		assert!(unfiltered_routes(&podman).await.unwrap().is_empty());
	}
}
