use super::{
	API_PORT, Duration, METRICS_ADDRESS, NETWORK, NETWORK_LABEL, Podman, TRAEFIK_CONTAINER_NAME,
	refresh, warn,
};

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
pub(super) fn routes_to(servers: &[String], ip: &str) -> bool {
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
pub(super) fn any_routed(servers: &[String], addresses: &[String]) -> bool {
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
pub(super) fn traefik_services(labels: &std::collections::HashMap<String, String>) -> Vec<String> {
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
