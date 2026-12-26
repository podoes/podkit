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

mod command;
mod labels;
mod networks;
mod routes_wait;
mod setup;

pub(crate) use command::*;
pub use labels::*;
pub use networks::*;
pub(crate) use routes_wait::*;
pub use setup::*;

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

/// Name of the entrypoint on the private address ([`Ingress::private`]).
pub(crate) const PRIVATE_ENTRYPOINT: &str = "private";

/// Name of the entrypoint `cloudflared` forwards to ([`proto::TUNNEL_PORT`]).
pub(crate) const TUNNEL_ENTRYPOINT: &str = "tunnel";

/// Where the directory of the file provider is mounted in Traefik.
const DYNAMIC_DIR_IN_CONTAINER: &str = "/dynamic";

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
			if plan.forwarder.is_none() {
				// Before the Traefik that believes it goes: the next one would refuse its connections.
				supervisor.remove(crate::forwarder::CONTAINER).await;
				podman.remove(crate::forwarder::CONTAINER).await?;
			}
			let started = Box::pin(ensure_planned_traefik(
				podman,
				ingress,
				podman_socket,
				data_dir,
				plan,
			))
			.await?;
			supervisor.add(TRAEFIK_CONTAINER_NAME).await;
			// Without it the forwarder on the host falls back to the published ports.
			if let Err(e) = Box::pin(crate::forwarder::sync(podman, supervisor, data_dir)).await {
				warn!(error = %e, "starting the forwarder failed; visitors' addresses are lost");
			}
			Ok(started)
		}
		Proxy::Podgate => {
			let plan = podgate::plan(podman, ingress, data_dir).await?;
			supervisor.remove(TRAEFIK_CONTAINER_NAME).await;
			// Best effort: `remove` kills it anyway.
			let _ = podman.stop(TRAEFIK_CONTAINER_NAME).await;
			podman.remove(TRAEFIK_CONTAINER_NAME).await?;
			podman.remove(REFRESH_CONTAINER_NAME).await?;
			supervisor.remove(crate::forwarder::CONTAINER).await;
			podman.remove(crate::forwarder::CONTAINER).await?;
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

#[cfg(test)]
mod switch_tests;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod filter_tests;
