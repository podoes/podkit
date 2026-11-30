//! The per-server podgate: the `podgate` daemon and `podgate-provider`, an opt-in
//! replacement for Traefik. The provider reads the same `traefik.*` container labels
//! Traefik does (plus the `podgate.*` ones the deployer adds) and pushes the routes to the
//! daemon over its admin socket.

use std::fmt::Write as _;
use std::io;
use std::path::Path;

use futures_util::StreamExt;
use proto::{ContainerOptions, Ingress, PublishedPort};
use tokio::io::AsyncWriteExt as _;

use crate::ingress::{self, CONFIG_HASH_LABEL, sha256_hex};
use crate::podman::{ContainerSpec, Podman, PodmanError};

/// Pinned podgate image holding `podgate` and `podgate-provider` (podoes/podgate#14); renovate rewrites it.
pub const PODGATE_IMAGE: &str = "ghcr.io/podoes/podgate:0.1.0";
/// Name of the podgate daemon container.
pub const PODGATE_CONTAINER_NAME: &str = "podkit-podgate";
/// Name of the provider container.
pub const PROVIDER_CONTAINER_NAME: &str = "podkit-podgate-provider";
/// `NODE_NAME` of the daemon and `issuer_node` of the broker: one podgate per server.
const NODE_NAME: &str = "podkit";

/// The last [`Ingress`] [`ensure`] applied, under `<data_dir>/podgate/`.
const INGRESS_FILE: &str = "ingress.json";

/// A TOML basic string. A JSON string is a valid TOML basic string.
fn quote(s: &str) -> String {
	serde_json::Value::String(s.to_owned()).to_string()
}

/// The provider's TOML configuration for `ingress`, reading containers on `networks`.
#[must_use]
pub fn provider_config(ingress: &Ingress, networks: &[String]) -> String {
	let networks = networks
		.iter()
		.map(|n| quote(n))
		.collect::<Vec<_>>()
		.join(", ");
	// shortcut: the network list is static until podoes/podgate#16; the provider is recreated when it changes.
	// shortcut: resync every 5 s because network moves emit no event the source follows (podoes/podgate#19).
	let mut out = format!(
		r#"admin_socket = "/run/podgate/admin.sock"
debounce_ms = 200
resync_secs = 5

[default_tenant]
budget = {{ max_inflight = 1000, max_buffer_bytes = 67108864 }}

[snapshot]
skew_secret_file = "/var/lib/podgate-provider/skew.key"

[[source]]
kind = "docker"
name = "podkit"
socket = "/var/run/docker.sock"
network = [{networks}]
exposed_by_default = false
resync_secs = 5
"#
	);
	if let Some(email) = &ingress.acme_email {
		let _ = write!(
			out,
			r#"
[acme]
enabled = true
mode = "broker"
state_dir = "/var/lib/podgate-provider/acme"
directory_url = "https://acme-v02.api.letsencrypt.org/directory"
issuer_node = {}
contact = [{}]
"#,
			quote(NODE_NAME),
			quote(&format!("mailto:{email}")),
		);
	}
	out
}

/// Ensures the podgate daemon runs with the configuration `ingress` describes and that the
/// provider feeds it the routes of the routed containers. Idempotent: safe to call on every
/// deploy. A daemon whose `podkit.config-hash` label differs from the wanted configuration is
/// replaced. State persists in `<data_dir>/podgate`.
///
/// # Errors
/// The network, image, state directory or a container cannot be created or started.
pub async fn ensure(
	podman: &Podman,
	ingress: &Ingress,
	podman_socket: &str,
	data_dir: &Path,
) -> Result<(), PodmanError> {
	podman.ensure_network(ingress::NETWORK).await?;

	let root = data_dir.join("podgate");
	tokio::fs::create_dir_all(root.join("run")).await?;
	tokio::fs::create_dir_all(root.join("provider")).await?;
	ensure_skew_key(&root.join("provider/skew.key")).await?;
	let applied = serde_json::to_vec(ingress).map_err(io::Error::other)?;
	tokio::fs::write(root.join(INGRESS_FILE), applied).await?;

	ensure_daemon(podman, ingress, &root).await?;
	// Joins the daemon to the routed networks, then `sync` starts the provider.
	ingress::sync_networks(podman, podman_socket, data_dir).await
}

/// The key the provider signs its stickiness cookies with. Created once, readable by the
/// owner only.
async fn ensure_skew_key(path: &Path) -> io::Result<()> {
	let mut key = [0u8; 32];
	getrandom::fill(&mut key).expect("OS RNG unavailable");
	match tokio::fs::OpenOptions::new()
		.write(true)
		.create_new(true)
		.mode(0o600)
		.open(path)
		.await
	{
		Ok(mut file) => file.write_all(ingress::hex(&key).as_bytes()).await,
		Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
		Err(e) => Err(e),
	}
}

async fn ensure_daemon(podman: &Podman, ingress: &Ingress, root: &Path) -> Result<(), PodmanError> {
	let hash = sha256_hex(&format!(
		"{PODGATE_IMAGE}|{}|{}|{:?}|podgate-v1",
		ingress.http_port, ingress.https_port, ingress.acme_email
	));
	if replace_unless_current(podman, PODGATE_CONTAINER_NAME, &hash).await? {
		return Ok(());
	}
	pull_missing(podman).await?;

	let mut published_ports = vec![PublishedPort::tcp(ingress.http_port, 8080)];
	let mut env = vec![("NODE_NAME".to_string(), NODE_NAME.to_string())];
	if ingress.acme_email.is_some() {
		published_ports.push(PublishedPort::tcp(ingress.https_port, 8443));
		env.push(("PROXY_TLS_ADDR".to_string(), "0.0.0.0:8443".to_string()));
	}
	podman
		.create_container(ContainerSpec {
			name: PODGATE_CONTAINER_NAME.to_string(),
			image: PODGATE_IMAGE.to_string(),
			env,
			published_ports,
			network: ingress::NETWORK.to_string(),
			labels: vec![(CONFIG_HASH_LABEL.to_string(), hash)],
			binds: vec![format!("{}:/run/podgate", root.join("run").display())],
			options: root_user(),
			..Default::default()
		})
		.await?;
	podman.start(PODGATE_CONTAINER_NAME).await
}

/// Container root is the agent's own user under rootless Podman, so the agent can open the
/// daemon's 0600 admin socket; Traefik runs as root as well.
fn root_user() -> ContainerOptions {
	ContainerOptions {
		user: Some("0:0".to_string()),
		..Default::default()
	}
}

/// Starts `name` when it carries `hash` and is stopped; true when it carries it. Otherwise
/// removes it, so the caller creates it afresh.
async fn replace_unless_current(
	podman: &Podman,
	name: &str,
	hash: &str,
) -> Result<bool, PodmanError> {
	let Some(info) = podman.inspect(name).await? else {
		return Ok(false);
	};
	let current = info
		.config
		.and_then(|c| c.labels)
		.and_then(|mut l| l.remove(CONFIG_HASH_LABEL));
	if current.as_deref() == Some(hash) {
		if !info.state.and_then(|s| s.running).unwrap_or(false) {
			podman.start(name).await?;
		}
		return Ok(true);
	}
	// Best effort: `remove` kills it anyway.
	let _ = podman.stop(name).await;
	podman.remove(name).await?;
	Ok(false)
}

async fn pull_missing(podman: &Podman) -> Result<(), PodmanError> {
	if podman.inspect_image(PODGATE_IMAGE).await?.is_none() {
		let mut pull = std::pin::pin!(podman.pull_image(PODGATE_IMAGE));
		while let Some(progress) = pull.next().await {
			progress?;
		}
	}
	Ok(())
}

/// Starts the provider with the configuration for `wanted` plus the system network, and
/// recreates it when that configuration changed. A provider that starts while the daemon
/// serves a snapshot waits for every source before it pushes, so the recreate drops no route.
async fn sync(
	podman: &Podman,
	ingress: &Ingress,
	podman_socket: &str,
	data_dir: &Path,
	wanted: &[String],
) -> Result<(), PodmanError> {
	// The source takes a container's first listed network that it has an address on.
	let mut networks = wanted.to_vec();
	networks.push(ingress::NETWORK.to_string());
	let text = provider_config(ingress, &networks);
	let hash = sha256_hex(&format!("{PODGATE_IMAGE}|{podman_socket}|{text}"));
	if replace_unless_current(podman, PROVIDER_CONTAINER_NAME, &hash).await? {
		return Ok(());
	}
	pull_missing(podman).await?;

	let root = data_dir.join("podgate");
	tokio::fs::write(root.join("provider.toml"), text).await?;
	podman
		.create_container(ContainerSpec {
			name: PROVIDER_CONTAINER_NAME.to_string(),
			image: PODGATE_IMAGE.to_string(),
			entrypoint: Some(vec!["/usr/local/bin/podgate-provider".to_string()]),
			command: Some(vec![
				"run".to_string(),
				"--config".to_string(),
				"/etc/podgate/provider.toml".to_string(),
			]),
			network: ingress::NETWORK.to_string(),
			labels: vec![(CONFIG_HASH_LABEL.to_string(), hash)],
			binds: vec![
				format!("{podman_socket}:/var/run/docker.sock"),
				format!("{}:/run/podgate", root.join("run").display()),
				format!(
					"{}:/var/lib/podgate-provider",
					root.join("provider").display()
				),
				format!(
					"{}:/etc/podgate/provider.toml:ro",
					root.join("provider.toml").display()
				),
			],
			options: root_user(),
			..Default::default()
		})
		.await?;
	podman.start(PROVIDER_CONTAINER_NAME).await
}

/// Points the provider at exactly the networks in `wanted`. Does nothing while podgate is
/// not in use (no `ingress.json`).
///
/// # Errors
/// Podman is unreachable or refuses to recreate the provider.
pub async fn sync_networks(
	podman: &Podman,
	podman_socket: &str,
	data_dir: &Path,
	wanted: &[String],
) -> Result<(), PodmanError> {
	let bytes = match tokio::fs::read(data_dir.join("podgate").join(INGRESS_FILE)).await {
		Ok(bytes) => bytes,
		Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
		Err(e) => return Err(e.into()),
	};
	let ingress: Ingress = match serde_json::from_slice(&bytes) {
		Ok(ingress) => ingress,
		Err(e) => {
			tracing::warn!(error = %e, "ignoring an unreadable podgate/ingress.json");
			return Ok(());
		}
	};
	sync(podman, &ingress, podman_socket, data_dir, wanted).await
}

/// Removes both containers and forgets the applied settings. The provider's state stays,
/// so a switch back keeps the certificates.
///
/// # Errors
/// Podman refuses the removal.
pub async fn remove(podman: &Podman, data_dir: &Path) -> Result<(), PodmanError> {
	for name in [PROVIDER_CONTAINER_NAME, PODGATE_CONTAINER_NAME] {
		// Best effort: `remove` kills it anyway.
		let _ = podman.stop(name).await;
		podman.remove(name).await?;
	}
	match tokio::fs::remove_file(data_dir.join("podgate").join(INGRESS_FILE)).await {
		Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e.into()),
		_ => Ok(()),
	}
}

#[cfg(test)]
mod tests {
	use proto::Proxy;

	use super::*;

	fn ingress(acme_email: Option<&str>) -> Ingress {
		Ingress {
			http_port: 80,
			https_port: 443,
			acme_email: acme_email.map(str::to_owned),
			proxy: Proxy::Podgate,
		}
	}

	fn networks() -> Vec<String> {
		vec!["podkit-env-1".to_string(), "podkit".to_string()]
	}

	#[test]
	fn the_provider_reads_the_networks_and_orders_certificates() {
		let text = provider_config(&ingress(Some("ops@example.com")), &networks());
		assert_eq!(
			text,
			r#"admin_socket = "/run/podgate/admin.sock"
debounce_ms = 200
resync_secs = 5

[default_tenant]
budget = { max_inflight = 1000, max_buffer_bytes = 67108864 }

[snapshot]
skew_secret_file = "/var/lib/podgate-provider/skew.key"

[[source]]
kind = "docker"
name = "podkit"
socket = "/var/run/docker.sock"
network = ["podkit-env-1", "podkit"]
exposed_by_default = false
resync_secs = 5

[acme]
enabled = true
mode = "broker"
state_dir = "/var/lib/podgate-provider/acme"
directory_url = "https://acme-v02.api.letsencrypt.org/directory"
issuer_node = "podkit"
contact = ["mailto:ops@example.com"]
"#
		);
	}

	#[test]
	fn without_an_acme_email_the_provider_orders_nothing() {
		let text = provider_config(&ingress(None), &networks());
		assert!(!text.contains("[acme]"), "{text}");
		assert!(text.ends_with("resync_secs = 5\n"), "{text}");
	}

	#[test]
	fn a_network_name_cannot_break_out_of_its_string() {
		let text = provider_config(&ingress(None), &["a\"b".to_string()]);
		assert!(text.contains(r#"network = ["a\"b"]"#), "{text}");
	}
}
