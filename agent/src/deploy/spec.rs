use super::{ContainerSpec, DeploySpec, NETWORK, Podman, ingress};
use proto::names;

/// Where the agent binary appears inside a container that runs a bridge.
const BRIDGE_EXE: &str = "/podkit-agent";

/// The spec with the bridge's command filled in from the image's own
/// entrypoint and command when the spec names none. `None` when the container
/// runs no bridge or already has its command.
pub(super) async fn with_bridge_command(
	podman: &Podman,
	spec: &DeploySpec,
	image: &str,
) -> Result<Option<DeploySpec>, String> {
	let Some(bridge) = spec
		.options
		.mcp_bridge
		.as_ref()
		.filter(|b| b.command.is_empty())
	else {
		return Ok(None);
	};
	let config = podman
		.inspect_image(image)
		.await
		.map_err(|e| format!("cannot read the image's command: {e}"))?
		.and_then(|i| i.config);
	let command: Vec<String> = config
		.iter()
		.flat_map(|c| c.entrypoint.iter().flatten().chain(c.cmd.iter().flatten()))
		.cloned()
		.collect();
	if command.is_empty() {
		return Err(
			"the image has no entrypoint or command to run behind the bridge; \
			give the MCP server a command"
				.to_string(),
		);
	}
	let mut spec = spec.clone();
	spec.options.mcp_bridge = Some(proto::McpBridge {
		command,
		..bridge.clone()
	});
	Ok(Some(spec))
}

/// The container's entrypoint and the mounts for a bridge: the agent binary,
/// and for a dev build linked against the Nix store, the store.
fn bridge_parts(bridge: &proto::McpBridge) -> (Vec<String>, Vec<String>) {
	let mut binds = Vec::new();
	if let Ok((path, _)) = crate::gateway::sidecar::current_exe() {
		binds.push(format!("{}:{BRIDGE_EXE}:ro", path.display()));
		if crate::gateway::sidecar::needs_nix_store(&path) {
			binds.push("/nix/store:/nix/store:ro".to_string());
		}
	}
	let mut entrypoint = vec![
		BRIDGE_EXE.to_string(),
		"--mcp-bridge".to_string(),
		format!("--listen=0.0.0.0:{}", bridge.port),
		format!("--path={}", bridge.path),
		"--".to_string(),
	];
	entrypoint.extend(bridge.command.iter().cloned());
	(entrypoint, binds)
}

/// Writes the spec's file mounts below `<data_dir>/stack-files/<service>/` and
/// returns the read-only binds for them. A file's name carries a hash of its
/// content, so a changed file is a new bind and an unchanged one is reused.
pub(super) async fn write_files(
	data_dir: &std::path::Path,
	spec: &DeploySpec,
) -> Result<Vec<String>, String> {
	use sha2::{Digest, Sha256};
	use std::fmt::Write as _;

	if spec.options.files.is_empty() {
		return Ok(Vec::new());
	}
	let dir = data_dir.join("stack-files").join(&spec.service);
	tokio::fs::create_dir_all(&dir)
		.await
		.map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
	let mut binds = Vec::new();
	for file in &spec.options.files {
		let digest = Sha256::digest(format!("{}\0{}", file.path, file.content).as_bytes());
		let hash = digest.iter().take(8).fold(String::new(), |mut out, b| {
			let _ = write!(out, "{b:02x}");
			out
		});
		let base = file.path.rsplit('/').next().unwrap_or("file");
		let host = dir.join(format!("{hash}-{base}"));
		tokio::fs::write(&host, &file.content)
			.await
			.map_err(|e| format!("cannot write {}: {e}", host.display()))?;
		binds.push(format!("{}:{}:ro", host.display(), file.path));
	}
	Ok(binds)
}

/// The Traefik labels of a routed service: the network to reach it on, its routers and the
/// middlewares of its access rules. Nothing for a service that is not routed.
pub(crate) fn traefik_labels(spec: &DeploySpec) -> Vec<(String, String)> {
	let (Some(routing), Some(port)) = (&spec.routing, spec.container_port) else {
		return Vec::new();
	};
	// Traefik reaches the container on the network it lives on.
	let mut labels = vec![(
		ingress::NETWORK_LABEL.to_string(),
		spec.attach
			.first()
			.map_or(NETWORK, |a| a.name.as_str())
			.to_string(),
	)];
	// podgate serves a redeploy from the newest revision while the old one drains; Traefik ignores
	// the label. Replicas group by the Traefik service name (podoes/podgate#17).
	labels.push((
		"podgate.revision".to_string(),
		format!("d-{}", spec.instance_id),
	));
	labels.extend(ingress::routing_labels(
		&spec.service,
		&routing.http_hosts,
		port,
	));
	if spec.replicas.is_some_and(|r| r.sticky) {
		labels.extend(ingress::sticky_labels(&spec.service));
	}
	let podgate = spec.ingress.proxy == proto::Proxy::Podgate;
	// podgate keeps a revision per deployment, so a container that is stopped while it is still
	// listed is the only server of its revision: every routed service retries, and the retry
	// moves to the other revision.
	labels.extend(domain_labels(
		&spec.service,
		routing,
		spec.replicas.is_some() || podgate,
	));
	if podgate {
		labels.push((
			"podgate.dial_timeout_secs".to_string(),
			ingress::PODGATE_DIAL_TIMEOUT_SECS.to_string(),
		));
		ingress::adapt_labels_for_podgate(&mut labels, routing);
		labels.extend(spec.sleep.map(ingress::sleep_labels).into_iter().flatten());
	} else if routing.request_log {
		let logged: Vec<_> = labels
			.iter()
			.filter_map(|(key, _)| key.strip_suffix(".rule"))
			.filter(|router| router.starts_with("traefik.http.routers."))
			.map(|router| {
				(
					format!("{router}.observability.accesslogs"),
					"true".to_string(),
				)
			})
			.collect();
		labels.extend(logged);
	}
	labels
}

/// The labels of the routers of `routing` and of the middlewares in front of them: the custom
/// domains, their redirects, access rules and path routes, and the private routers for another
/// server's proxy. The proxy that is the edge of a service whose containers run elsewhere gets
/// the same ones, minus the routers of `edge_hosts` and the retries, as a file
/// ([`crate::remote_routes`]). `retry` adds the replica retries.
pub(crate) fn domain_labels(
	service: &str,
	routing: &proto::Routing,
	retry: bool,
) -> Vec<(String, String)> {
	let http = !routing.http_hosts.is_empty();
	let mut labels =
		ingress::secure_routing_labels(service, &routing.https_hosts, &routing.dns_hosts);
	let mut secure = ingress::secure_routers(service, &routing.https_hosts, &routing.dns_hosts);
	secure.extend(ingress::path_routers(service, &routing.paths));
	secure.extend(ingress::tunnel_routers(service, &routing.tunnel_hosts));
	labels.extend(ingress::tunnel_labels(service, &routing.tunnel_hosts));
	labels.extend(ingress::edge_labels(service, &routing.edge_hosts));
	// The retry middleware goes before the access chain, so it wraps the whole chain and the
	// service.
	let mut retried = Vec::new();
	if http {
		retried.push(service.to_string());
		retried.extend(secure.iter().cloned());
	}
	retried.extend(ingress::edge_routers(service, &routing.edge_hosts));
	if retry && !retried.is_empty() {
		labels.extend(ingress::retry_labels(service, &retried));
	}
	if routing.access.is_some() {
		labels.extend(ingress::redirect_labels(service, routing));
	}
	if let Some(access) = &routing.access {
		// `validate` already refused rules that do not parse.
		labels.extend(ingress::access_labels(service, access, http, &secure).unwrap_or_default());
	}
	// Last, so the strip middleware ends each chain.
	labels.extend(ingress::path_labels(service, &routing.paths));
	if let Some(access) = &routing.access {
		labels.extend(ingress::raw_labels(service, access).unwrap_or_default());
	}
	merge_router_middlewares(labels)
}

/// The label of a container whose image podkit keeps up to date with its tag.
pub const AUTO_UPDATE_LABEL: &str = "podkit.autoupdate";

/// Two features (replica retries and access rules) each attach middlewares to a router with a
/// `traefik.http.routers.<name>.middlewares` label; a repeated label key would make the last
/// one win and silently drop the other. One label per key, the values chained in the order
/// they were added.
fn merge_router_middlewares(labels: Vec<(String, String)>) -> Vec<(String, String)> {
	let is_chain =
		|key: &str| key.starts_with("traefik.http.routers.") && key.ends_with(".middlewares");
	let mut out: Vec<(String, String)> = Vec::with_capacity(labels.len());
	for (key, value) in labels {
		if is_chain(&key)
			&& let Some(existing) = out.iter_mut().find(|(k, _)| *k == key)
		{
			existing.1 = format!("{},{value}", existing.1);
			continue;
		}
		out.push((key, value));
	}
	out
}

pub(super) fn container_spec(
	spec: &DeploySpec,
	image: &str,
	name: &str,
	file_binds: &[String],
) -> ContainerSpec {
	let mut labels = vec![(names::SERVICE_LABEL.to_string(), spec.service.clone())];
	labels.extend(traefik_labels(spec));
	// Says that podkit watches the image's tag. Not `io.containers.autoupdate`: podman's own
	// `podman auto-update` would then list the container, fail it for having no systemd unit,
	// and mark its service failed; podkit's check, not podman's timer, owns the redeploy.
	if spec.auto_update {
		labels.push((AUTO_UPDATE_LABEL.to_string(), "registry".to_string()));
	}
	// Where the container lives: the stack network alone when isolated,
	// otherwise `podkit` first and the stack networks after it.
	let attached = |skip: usize| {
		spec.attach
			.iter()
			.skip(skip)
			.map(|a| (a.name.clone(), a.aliases.clone()))
			.collect::<Vec<_>>()
	};
	let stack_networks = || {
		spec.networks
			.iter()
			.filter(|n| !spec.attach.iter().any(|a| &a.name == *n))
			.map(|n| (n.clone(), spec.options.net_aliases.clone()))
			.collect::<Vec<_>>()
	};
	let (network, aliases, extra_networks) = if spec.options.isolated {
		let mut networks = spec.networks.iter();
		let first = networks.next().cloned().unwrap_or_default();
		let mut rest: Vec<_> = networks
			.map(|n| (n.clone(), spec.options.net_aliases.clone()))
			.collect();
		// A stack service linked to other resources also sits on their network.
		rest.extend(attached(0));
		(first, spec.options.net_aliases.clone(), rest)
	} else if let Some(first) = spec.attach.first() {
		let mut rest = attached(1);
		rest.extend(stack_networks());
		(first.name.clone(), first.aliases.clone(), rest)
	} else {
		let rest = spec
			.networks
			.iter()
			.map(|n| (n.clone(), spec.options.net_aliases.clone()))
			.collect();
		(NETWORK.to_string(), spec.network_aliases.clone(), rest)
	};
	let bridge = spec.options.mcp_bridge.as_ref().map(bridge_parts);
	ContainerSpec {
		name: name.to_string(),
		image: image.to_string(),
		command: spec.command.clone(),
		env: spec.env.clone(),
		published_ports: spec.published_ports.clone(),
		network,
		aliases,
		ipv4: None,
		network_of: None,
		extra_networks,
		labels,
		binds: spec
			.volumes
			.iter()
			.filter_map(crate::sources::bind)
			.chain(file_binds.iter().cloned())
			.chain(bridge.iter().flat_map(|(_, binds)| binds.iter().cloned()))
			.collect(),
		memory_bytes: spec.memory_bytes,
		cpu_cores: spec.cpu_cores,
		gpus: spec.gpus.clone(),
		entrypoint: bridge
			.map(|(entrypoint, _)| entrypoint)
			.or_else(|| spec.entrypoint.clone()),
		shm_bytes: spec.shm_bytes,
		privileged: false,
		stop_timeout_s: spec.stop_timeout_s,
		no_network: false,
		egress: spec.egress.clone(),
		tmpfs: spec
			.volumes
			.iter()
			.filter_map(crate::sources::tmpfs)
			.collect(),
		options: {
			let mut options = spec.options.clone();
			if let Some(gate) = &spec.health {
				options.healthcheck = Some(crate::health::podman_check(gate));
			}
			options
		},
	}
}
