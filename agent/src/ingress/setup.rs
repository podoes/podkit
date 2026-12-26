use super::*;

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
pub(super) struct TraefikPlan {
	pub(super) file_provider: bool,
	pub(super) tunnel: Option<std::net::Ipv4Addr>,
	/// The address whose PROXY protocol Traefik believes ([`crate::forwarder`]).
	pub(super) forwarder: Option<std::net::Ipv4Addr>,
	pub(super) env: Vec<(String, String)>,
	/// The binds of the DNS providers' secrets.
	pub(super) solver_binds: Vec<String>,
	/// Whether it is limited to podkit's containers: held back while that would cut a route off,
	/// and once applied it stays, whatever starts later.
	pub(super) filtered: bool,
}

/// Checks the configuration `ingress` describes for Traefik and prepares what it needs on the
/// host, without touching a proxy container. Creating the `podkit` network and the ACME
/// directory is idempotent and harmless to whatever runs now.
pub(super) async fn plan_traefik(
	podman: &Podman,
	ingress: &Ingress,
	data_dir: &Path,
) -> Result<TraefikPlan, PodmanError> {
	validate_private(ingress).map_err(PodmanError::Invalid)?;
	podman.ensure_network(NETWORK).await?;

	let file_provider = crate::remote_routes::present(data_dir).await?;
	let tunnel = crate::tunnel::address(podman, data_dir).await?;
	let forwarder = crate::forwarder::address(podman, data_dir).await?;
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
		forwarder,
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

pub(super) async fn ensure_planned_traefik(
	podman: &Podman,
	ingress: &Ingress,
	podman_socket: &str,
	data_dir: &Path,
	plan: TraefikPlan,
) -> Result<bool, PodmanError> {
	let TraefikPlan {
		file_provider,
		tunnel,
		forwarder,
		mut env,
		solver_binds,
		filtered,
	} = plan;
	let mut hash = config_hash(ingress, podman_socket, file_provider, tunnel);
	if filtered {
		hash = sha256_hex(&format!("{hash}|podkit-only"));
	}
	if let Some(ip) = forwarder {
		hash = sha256_hex(&format!("{hash}|forwarder:{ip}"));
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
	if let Some(ip) = forwarder {
		command.extend(crate::forwarder::trust_flags(
			ip,
			ingress.acme_email.is_some(),
		));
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
pub(super) static SETUP: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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

pub(super) fn config_hash(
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
