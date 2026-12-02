//! The per-server podgate: the `podgate` daemon and `podgate-provider`, an opt-in
//! replacement for Traefik. The provider reads the same `traefik.*` container labels
//! Traefik does (plus the `podgate.*` ones the deployer adds) and pushes the routes to the
//! daemon over its admin socket.

use std::fmt::Write as _;
use std::io;
use std::path::Path;

use futures_util::StreamExt;
use proto::{
	ContainerOptions, ENV_NETWORK_PREFIX, Ingress, PublishedPort, STACK_NETWORK_PREFIX,
	USER_NETWORK_PREFIX,
};
use tokio::io::AsyncWriteExt as _;

use crate::ingress::{self, CONFIG_HASH_LABEL, sha256_hex};
use crate::podman::{ContainerSpec, Podman, PodmanError};

/// Pinned podgate image holding `podgate` and `podgate-provider` (podoes/podgate#14); renovate rewrites it.
pub const PODGATE_IMAGE: &str = "ghcr.io/podoes/podgate:0.2.6";
/// Name of the podgate daemon container.
pub const PODGATE_CONTAINER_NAME: &str = proto::PODGATE_CONTAINER;
/// Name of the provider container.
pub const PROVIDER_CONTAINER_NAME: &str = "podkit-podgate-provider";
/// Where podgate orders certificates unless `Ingress::acme_directory` says otherwise.
const LETS_ENCRYPT_DIRECTORY: &str = "https://acme-v02.api.letsencrypt.org/directory";
/// Where the CA file of `Ingress::acme_ca_file` appears inside the daemon container.
const ACME_CA_MOUNT: &str = "/acme-ca.pem";
/// `NODE_NAME` of the daemon and `issuer_node` of the broker: one podgate per server.
const NODE_NAME: &str = "podkit";

/// A TOML basic string. A JSON string is a valid TOML basic string.
fn quote(s: &str) -> String {
	serde_json::Value::String(s.to_owned()).to_string()
}

/// The networks the provider reads containers on, in order of preference: the ones podkit makes
/// for environments, stacks and users, then the system network. A container names the one to use
/// with `traefik.docker.network` (podoes/podgate#16).
fn networks() -> String {
	[
		format!("{ENV_NETWORK_PREFIX}*"),
		format!("{STACK_NETWORK_PREFIX}*"),
		format!("{USER_NETWORK_PREFIX}*"),
		ingress::NETWORK.to_string(),
	]
	.iter()
	.map(|n| quote(n))
	.collect::<Vec<_>>()
	.join(", ")
}

/// The provider's TOML configuration for `ingress`.
#[must_use]
pub fn provider_config(ingress: &Ingress) -> String {
	let networks = networks();
	let mut out = format!(
		r#"admin_socket = "/run/podgate/admin.sock"
debounce_ms = 200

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
directory_url = {}
issuer_node = {}
contact = [{}]
"#,
			quote(
				ingress
					.acme_directory
					.as_deref()
					.unwrap_or(LETS_ENCRYPT_DIRECTORY)
			),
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

	ensure_daemon(podman, ingress, &root).await?;
	ingress::sync_networks(podman).await?;
	ensure_provider(podman, ingress, podman_socket, data_dir).await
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

/// What the daemon container carries as its config-hash label. The CA file joins the input only
/// when set, so a daemon created before the override existed keeps its hash.
fn daemon_hash(ingress: &Ingress) -> String {
	let mut input = format!(
		"{PODGATE_IMAGE}|{}|{}|{:?}|podgate-v1",
		ingress.http_port, ingress.https_port, ingress.acme_email
	);
	if let Some(ca_file) = ingress
		.acme_ca_file
		.as_deref()
		.filter(|_| ingress.acme_directory.is_some())
	{
		let _ = write!(input, "|ca={ca_file}");
	}
	sha256_hex(&input)
}

async fn ensure_daemon(podman: &Podman, ingress: &Ingress, root: &Path) -> Result<(), PodmanError> {
	let hash = daemon_hash(ingress);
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
	let mut binds = vec![format!("{}:/run/podgate", root.join("run").display())];
	if let Some(ca_file) = ingress
		.acme_ca_file
		.as_deref()
		.filter(|_| ingress.acme_directory.is_some())
	{
		env.push(("ACME_CA_FILE".to_string(), ACME_CA_MOUNT.to_string()));
		binds.push(format!("{ca_file}:{ACME_CA_MOUNT}:ro"));
	}
	podman
		.create_container(ContainerSpec {
			name: PODGATE_CONTAINER_NAME.to_string(),
			image: PODGATE_IMAGE.to_string(),
			env,
			published_ports,
			network: ingress::NETWORK.to_string(),
			labels: vec![(CONFIG_HASH_LABEL.to_string(), hash)],
			binds,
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

/// Starts the provider, and recreates it when its configuration or image changed. A provider
/// that starts while the daemon serves a snapshot waits for every source before it pushes, so
/// the recreate drops no route.
async fn ensure_provider(
	podman: &Podman,
	ingress: &Ingress,
	podman_socket: &str,
	data_dir: &Path,
) -> Result<(), PodmanError> {
	let text = provider_config(ingress);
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

/// Removes both containers. The provider's state stays,
/// so a switch back keeps the certificates.
///
/// # Errors
/// Podman refuses the removal.
pub async fn remove(podman: &Podman) -> Result<(), PodmanError> {
	for name in [PROVIDER_CONTAINER_NAME, PODGATE_CONTAINER_NAME] {
		// Best effort: `remove` kills it anyway.
		let _ = podman.stop(name).await;
		podman.remove(name).await?;
	}
	Ok(())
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
			acme_directory: None,
			acme_ca_file: None,
			dns: Vec::new(),
		}
	}

	#[test]
	fn the_provider_reads_the_networks_and_orders_certificates() {
		let text = provider_config(&ingress(Some("ops@example.com")));
		assert_eq!(
			text,
			r#"admin_socket = "/run/podgate/admin.sock"
debounce_ms = 200

[default_tenant]
budget = { max_inflight = 1000, max_buffer_bytes = 67108864 }

[snapshot]
skew_secret_file = "/var/lib/podgate-provider/skew.key"

[[source]]
kind = "docker"
name = "podkit"
socket = "/var/run/docker.sock"
network = ["podkit-env-*", "podkit-stack-*", "podkit-net-*", "podkit"]
exposed_by_default = false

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
		let text = provider_config(&ingress(None));
		assert!(!text.contains("[acme]"), "{text}");
		assert!(text.ends_with("exposed_by_default = false\n"), "{text}");
	}

	#[test]
	fn an_email_cannot_break_out_of_its_string() {
		let text = provider_config(&ingress(Some("a\"b@example.com")));
		assert!(
			text.contains(r#"contact = ["mailto:a\"b@example.com"]"#),
			"{text}"
		);
	}

	#[test]
	fn the_directory_override_reaches_the_provider_and_defaults_to_production() {
		let mut config = ingress(Some("ops@example.com"));
		assert!(
			provider_config(&config)
				.contains(r#"directory_url = "https://acme-v02.api.letsencrypt.org/directory""#)
		);
		config.acme_directory = Some("https://pebble:14000/dir".to_string());
		let text = provider_config(&config);
		assert!(
			text.contains(r#"directory_url = "https://pebble:14000/dir""#),
			"{text}"
		);
		assert!(!text.contains("letsencrypt"), "{text}");
	}

	#[test]
	fn the_ca_file_changes_the_daemon_hash_only_when_it_is_used() {
		let mut config = ingress(Some("ops@example.com"));
		let plain = daemon_hash(&config);
		config.acme_ca_file = Some("/ca.pem".to_string());
		assert_eq!(
			daemon_hash(&config),
			plain,
			"a CA file without a directory is ignored"
		);
		config.acme_directory = Some("https://pebble:14000/dir".to_string());
		assert_ne!(daemon_hash(&config), plain);
	}
}
