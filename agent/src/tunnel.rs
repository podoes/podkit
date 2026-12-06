//! The Cloudflare Tunnel of a server: the token `cloudflared` runs with (`PUT /v1/tunnel`) and the
//! `podkit-cloudflared` container that carries it.
//!
//! The token is kept in `<data_dir>/tunnel/token` (directory 0700, file 0600) and mounted
//! read-only into the container, which `cloudflared` reads with `--token-file`: it is in no
//! command line, no environment and no `podman inspect`. The container has a fixed address on
//! the `podkit` network, the last usable one of its subnet, so Traefik's `tunnel` entrypoint can
//! trust the forwarded headers of that address alone ([`crate::ingress`]).

use std::io;
use std::net::Ipv4Addr;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use futures_util::StreamExt;
use proto::TunnelCredentials;
use sha2::{Digest, Sha256};
use tracing::info;

use crate::ingress::{CONFIG_HASH_LABEL, NETWORK};
use crate::podman::{ContainerSpec, Podman, PodmanError};
use crate::supervisor::Supervisor;

/// Name of the container.
pub const CONTAINER: &str = "podkit-cloudflared";
/// Pinned image; `renovate.json` rewrites this literal.
pub const IMAGE: &str = "docker.io/cloudflare/cloudflared:2026.12.0";

const MOUNT: &str = "/etc/cloudflared";
const TOKEN_FILE: &str = "token";
const MAX_TOKEN: usize = 4096;
const MEMORY_BYTES: i64 = 256 << 20;

/// `<data_dir>/tunnel`.
#[must_use]
pub fn dir(data_dir: &Path) -> PathBuf {
	data_dir.join("tunnel")
}

/// Whether this server holds a tunnel token: Traefik then has the `tunnel` entrypoint.
///
/// # Errors
/// The data directory cannot be read.
pub async fn present(data_dir: &Path) -> io::Result<bool> {
	tokio::fs::try_exists(dir(data_dir).join(TOKEN_FILE)).await
}

/// Stores the token, replacing the one held.
///
/// # Errors
/// `InvalidInput` for a token that cannot be one, otherwise the file system's error.
pub fn put(data_dir: &Path, creds: &TunnelCredentials) -> io::Result<()> {
	let token = creds.token.expose();
	if token.is_empty() || token.len() > MAX_TOKEN || !token.bytes().all(|b| b.is_ascii_graphic()) {
		return Err(io::Error::new(
			io::ErrorKind::InvalidInput,
			"a tunnel token is printable characters without spaces",
		));
	}
	let dir = dir(data_dir);
	std::fs::DirBuilder::new()
		.recursive(true)
		.mode(0o700)
		.create(&dir)?;
	crate::dns::write_private(&dir.join(TOKEN_FILE), token.as_bytes())
}

/// Removes the token. A server that held none is not an error.
///
/// # Errors
/// The file system's error.
pub fn remove(data_dir: &Path) -> io::Result<()> {
	match std::fs::remove_dir_all(dir(data_dir)) {
		Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
		_ => Ok(()),
	}
}

/// The last usable address of an IPv4 subnet (`10.89.0.0/24` is `10.89.0.254`): the first ones
/// go to the gateway and to containers in the order they start.
#[must_use]
pub fn last_usable(subnet: &str) -> Option<Ipv4Addr> {
	let (net, bits) = subnet.split_once('/')?;
	let net: Ipv4Addr = net.parse().ok()?;
	let bits: u32 = bits.parse().ok()?;
	if !(8..=29).contains(&bits) {
		return None;
	}
	let mask = u32::MAX << (32 - bits);
	Some(Ipv4Addr::from((u32::from(net) & mask | !mask) - 1))
}

/// The address `cloudflared` has on the `podkit` network when this server holds a tunnel token,
/// else `None`. The network must exist.
///
/// # Errors
/// Podman is unreachable, or the network has no IPv4 subnet.
pub async fn address(podman: &Podman, data_dir: &Path) -> Result<Option<Ipv4Addr>, PodmanError> {
	if !present(data_dir).await? {
		return Ok(None);
	}
	let subnet = podman.network_subnet(NETWORK).await?;
	subnet
		.as_deref()
		.and_then(last_usable)
		.map(Some)
		.ok_or_else(|| PodmanError::Invalid(format!("the {NETWORK} network has no IPv4 subnet")))
}

/// The container: the token directory mounted read-only, at `ip` on the `podkit` network. It
/// runs as the container's root, which on rootless Podman is the user that owns the 0600 token,
/// with no capability.
#[must_use]
pub fn container_spec(ip: Ipv4Addr, token_hash: &str, dir: &Path) -> ContainerSpec {
	ContainerSpec {
		name: CONTAINER.to_owned(),
		image: IMAGE.to_owned(),
		command: Some(
			[
				"tunnel",
				"--no-autoupdate",
				"run",
				"--token-file",
				&format!("{MOUNT}/{TOKEN_FILE}"),
			]
			.map(str::to_owned)
			.to_vec(),
		),
		network: NETWORK.to_owned(),
		ipv4: Some(ip.to_string()),
		labels: vec![(CONFIG_HASH_LABEL.to_owned(), config_hash(ip, token_hash))],
		binds: vec![format!("{}:{MOUNT}:ro", dir.display())],
		memory_bytes: Some(MEMORY_BYTES),
		stop_timeout_s: Some(10),
		options: proto::ContainerOptions {
			user: Some("0".to_owned()),
			cap_drop: vec!["ALL".to_owned()],
			..Default::default()
		},
		..Default::default()
	}
}

/// Changes with the image, the address and the token, so any of them replaces the container.
fn config_hash(ip: Ipv4Addr, token_hash: &str) -> String {
	hex(&Sha256::digest(format!(
		"{IMAGE}|{ip}|{token_hash}|token-file-v1"
	)))
}

fn hex(bytes: &[u8]) -> String {
	use std::fmt::Write as _;
	bytes.iter().fold(String::new(), |mut out, b| {
		let _ = write!(out, "{b:02x}");
		out
	})
}

/// Makes sure `cloudflared` runs with the token held. A container of another image, address or
/// token is replaced; a running current one is left alone.
///
/// # Errors
/// There is no token, or the container could not be created or started.
pub async fn ensure_running(
	podman: &Podman,
	supervisor: &Supervisor,
	data_dir: &Path,
) -> Result<(), String> {
	let token = tokio::fs::read(dir(data_dir).join(TOKEN_FILE))
		.await
		.map_err(|e| format!("this server holds no tunnel token: {e}"))?;
	let token_hash = hex(&Sha256::digest(&token));
	podman
		.ensure_network(NETWORK)
		.await
		.map_err(|e| format!("creating the network failed: {e}"))?;
	let ip = address(podman, data_dir)
		.await
		.map_err(|e| e.to_string())?
		.ok_or("this server holds no tunnel token")?;
	let wanted = config_hash(ip, &token_hash);
	let existing = podman
		.inspect(CONTAINER)
		.await
		.map_err(|e| format!("inspecting cloudflared failed: {e}"))?;
	if let Some(info) = existing {
		let current = info
			.config
			.as_ref()
			.and_then(|c| c.labels.as_ref())
			.and_then(|l| l.get(CONFIG_HASH_LABEL))
			.is_some_and(|l| *l == wanted);
		if current {
			if info.state.as_ref().and_then(|s| s.running) != Some(true) {
				podman
					.start(CONTAINER)
					.await
					.map_err(|e| format!("starting cloudflared failed: {e}"))?;
			}
			supervisor.add(CONTAINER).await;
			return Ok(());
		}
		supervisor.remove(CONTAINER).await;
		podman
			.remove(CONTAINER)
			.await
			.map_err(|e| format!("removing the old cloudflared failed: {e}"))?;
	}
	if podman
		.inspect_image(IMAGE)
		.await
		.map_err(|e| format!("image check failed: {e}"))?
		.is_none()
	{
		let mut pull = std::pin::pin!(podman.pull_image(IMAGE));
		while let Some(item) = pull.next().await {
			item.map_err(|e| format!("image pull failed: {e}"))?;
		}
	}
	podman
		.create_container(container_spec(ip, &token_hash, &dir(data_dir)))
		.await
		.map_err(|e| format!("creating cloudflared failed: {e}"))?;
	podman
		.start(CONTAINER)
		.await
		.map_err(|e| format!("starting cloudflared failed: {e}"))?;
	supervisor.add(CONTAINER).await;
	info!("cloudflared started");
	Ok(())
}

/// Stops and removes the container and the token.
///
/// # Errors
/// The container or the token cannot be removed.
pub async fn stop(podman: &Podman, supervisor: &Supervisor, data_dir: &Path) -> Result<(), String> {
	supervisor.remove(CONTAINER).await;
	podman
		.remove(CONTAINER)
		.await
		.map_err(|e| format!("removing cloudflared failed: {e}"))?;
	remove(data_dir).map_err(|e| format!("removing the tunnel token failed: {e}"))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn the_last_usable_address_is_below_the_broadcast() {
		for (subnet, expected) in [
			("10.89.0.0/24", Some("10.89.0.254")),
			("10.89.4.0/22", Some("10.89.7.254")),
			("10.89.0.17/24", Some("10.89.0.254")),
			("192.168.1.0/29", Some("192.168.1.6")),
			("10.0.0.0/8", Some("10.255.255.254")),
			("10.89.0.0/30", None),
			("fd00::/64", None),
			("nonsense", None),
		] {
			assert_eq!(
				last_usable(subnet).map(|ip| ip.to_string()).as_deref(),
				expected,
				"{subnet}"
			);
		}
	}

	#[test]
	fn the_container_reads_its_token_from_a_file_and_has_a_fixed_address() {
		let ip: Ipv4Addr = "10.89.0.254".parse().unwrap();
		let spec = container_spec(ip, "abc", Path::new("/data/tunnel"));
		assert_eq!(
			spec.command.unwrap(),
			[
				"tunnel",
				"--no-autoupdate",
				"run",
				"--token-file",
				"/etc/cloudflared/token"
			]
		);
		assert_eq!(spec.ipv4.as_deref(), Some("10.89.0.254"));
		assert_eq!(spec.network, NETWORK);
		assert_eq!(spec.binds, ["/data/tunnel:/etc/cloudflared:ro"]);
		assert!(spec.env.is_empty() && spec.published_ports.is_empty());
		let shown = format!("{:?}", spec.labels);
		assert!(!shown.contains("abc"), "the token hash is only hashed in");
	}

	#[test]
	fn another_token_address_or_image_replaces_the_container() {
		let a: Ipv4Addr = "10.89.0.254".parse().unwrap();
		let b: Ipv4Addr = "10.90.0.254".parse().unwrap();
		assert_eq!(config_hash(a, "t1"), config_hash(a, "t1"));
		assert_ne!(config_hash(a, "t1"), config_hash(a, "t2"));
		assert_ne!(config_hash(a, "t1"), config_hash(b, "t1"));
	}

	#[test]
	fn the_token_is_stored_private_and_removed_whole() {
		use std::os::unix::fs::PermissionsExt;
		let tmp = std::env::temp_dir().join(format!("podkit-tunnel-{}", std::process::id()));
		let creds = |t: &str| TunnelCredentials {
			token: proto::TunnelSecret::new(t.to_owned()),
		};
		put(&tmp, &creds("eyJhIjoiYSJ9")).unwrap();
		let mode = |p: PathBuf| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
		assert_eq!(mode(dir(&tmp)), 0o700);
		assert_eq!(mode(dir(&tmp).join(TOKEN_FILE)), 0o600);
		assert_eq!(
			std::fs::read_to_string(dir(&tmp).join(TOKEN_FILE)).unwrap(),
			"eyJhIjoiYSJ9"
		);
		for bad in ["", "two words", "new\nline"] {
			assert_eq!(
				put(&tmp, &creds(bad)).unwrap_err().kind(),
				io::ErrorKind::InvalidInput,
				"{bad:?}"
			);
		}
		remove(&tmp).unwrap();
		remove(&tmp).unwrap();
		assert!(!dir(&tmp).exists());
		let _ = std::fs::remove_dir_all(&tmp);
	}
}
