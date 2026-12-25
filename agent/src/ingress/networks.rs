use super::{
	ContainerSpec, NETWORK, NETWORK_LABEL, Podman, PodmanError, TRAEFIK_CONTAINER_NAME,
	TRAEFIK_IMAGE, podgate, warn,
};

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
pub(super) async fn join_networks(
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
pub(super) fn releasable_proxies(members: &[String]) -> Vec<&str> {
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
pub(super) fn published_host_ports(info: &bollard::models::ContainerInspectResponse) -> Vec<u16> {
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
pub(super) fn count_established(table: &str, ports: &[u16]) -> u32 {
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
pub(super) fn routed_networks_of(label: Option<&String>, networks: &[&str]) -> Vec<String> {
	match label {
		Some(label) => vec![label.clone()],
		None => networks.iter().map(|n| (*n).to_owned()).collect(),
	}
}

/// The networks Traefik should be on, given the network label of each routed
/// container: the labelled ones a container may be on (never the system network, a name Podman
/// would refuse, or a host-level one), deduplicated. A label that fails the check belongs to a
/// container that was not deployed by podkit and is ignored.
pub(super) fn wanted_networks(labels: impl Iterator<Item = String>) -> Vec<String> {
	let mut out: Vec<String> = labels
		.filter(|n| crate::networks::valid_member_network(n))
		.collect();
	out.sort();
	out.dedup();
	out
}
