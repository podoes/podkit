//! Keeps the visitor's address on a rootless server: the way in for a forwarder on the host.
//!
//! Rootless Podman hands the proxy every connection to a published port from an address of the
//! proxy's own. A forwarder on the host (`HAProxy`, `deploy/forwarder`) sees the visitor and says who
//! it is with the PROXY protocol, but on that path Traefik could not tell it from anyone else. So
//! it connects to a socket in `<data_dir>/forwarder` instead, and the `podkit-forwarder` container,
//! this same binary, carries the connection to Traefik from a fixed address on the `podkit`
//! network. Traefik believes the PROXY protocol of that address alone ([`trust_flags`]).
//!
//! The directory turns it on, for Traefik only. Its mode, 0700, is what keeps other users of the
//! host from naming an address. The ports stay published: containers reach the server's own
//! public address through them, and the forwarder falls back to them.

use std::io;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use tokio::net::{TcpStream, UnixListener};
use tracing::{info, warn};

use crate::gateway::sidecar::{current_exe, needs_nix_store};
use crate::ingress::{CONFIG_HASH_LABEL, NETWORK, TRAEFIK_CONTAINER_NAME, sha256_hex};
use crate::model_download::IMAGE;
use crate::podman::{ContainerSpec, Podman, PodmanError};
use crate::supervisor::Supervisor;

/// Name of the container.
pub const CONTAINER: &str = "podkit-forwarder";

const MOUNT: &str = "/forwarder";
/// The sockets, and the port of Traefik each one leads to.
const SOCKETS: [(&str, u16); 2] = [("http.sock", 80), ("https.sock", 443)];
const MEMORY_BYTES: i64 = 256 << 20;

/// `<data_dir>/forwarder`.
#[must_use]
pub fn dir(data_dir: &Path) -> PathBuf {
	data_dir.join("forwarder")
}

/// The container's address on the `podkit` network when the forwarder is on, else `None`: the one
/// below `cloudflared`'s. The network must exist.
///
/// # Errors
/// Podman is unreachable, or the network has no IPv4 subnet.
pub async fn address(podman: &Podman, data_dir: &Path) -> Result<Option<Ipv4Addr>, PodmanError> {
	if !tokio::fs::try_exists(dir(data_dir)).await? {
		return Ok(None);
	}
	podman
		.network_subnet(NETWORK)
		.await?
		.as_deref()
		.and_then(crate::tunnel::last_usable)
		.map(|last| Some(Ipv4Addr::from(u32::from(last) - 1)))
		.ok_or_else(|| PodmanError::Invalid(format!("the {NETWORK} network has no IPv4 subnet")))
}

/// Traefik's flags that make it believe the PROXY protocol of `ip`, and of nobody else.
/// Flag: `--entrypoints.<name>.proxyprotocol.trustedips` in `traefik --help` (v3.8.3).
pub(crate) fn trust_flags(ip: Ipv4Addr, https: bool) -> Vec<String> {
	["web", "websecure"][..if https { 2 } else { 1 }]
		.iter()
		.map(|e| format!("--entrypoints.{e}.proxyprotocol.trustedips={ip}/32"))
		.collect()
}

/// Whether the running Traefik believes `ip`. One that does not answers `400` to the PROXY
/// protocol, so the sockets must not lead to it.
async fn trusted(podman: &Podman, ip: Ipv4Addr) -> Result<bool, PodmanError> {
	let flag = &trust_flags(ip, false)[0];
	Ok(podman
		.inspect(TRAEFIK_CONTAINER_NAME)
		.await?
		.and_then(|t| t.config?.cmd)
		.is_some_and(|cmd| cmd.contains(flag)))
}

/// The container: the agent binary `exe` at `ip`, with the socket directory `dir`.
#[must_use]
pub fn container_spec(exe: &Path, label: &str, dir: &Path, ip: Ipv4Addr) -> ContainerSpec {
	let mut binds = vec![
		format!("{}:{MOUNT}", dir.display()),
		format!("{0}:{0}:ro", exe.display()),
	];
	if needs_nix_store(exe) {
		// A dev build is linked against the Nix store; the production binary is static.
		binds.push("/nix/store:/nix/store:ro".to_owned());
	}
	ContainerSpec {
		name: CONTAINER.to_owned(),
		image: IMAGE.to_owned(),
		entrypoint: Some(vec![exe.display().to_string()]),
		command: Some(vec!["--forwarder".to_owned(), format!("--dir={MOUNT}")]),
		network: NETWORK.to_owned(),
		ipv4: Some(ip.to_string()),
		labels: vec![(
			CONFIG_HASH_LABEL.to_owned(),
			sha256_hex(&format!("{IMAGE}|{ip}|{label}|forwarder-v1")),
		)],
		binds,
		memory_bytes: Some(MEMORY_BYTES),
		stop_timeout_s: Some(1),
		options: proto::ContainerOptions {
			cap_drop: vec!["ALL".to_owned()],
			..Default::default()
		},
		..Default::default()
	}
}

/// Makes the container what the server asks for: running this binary when the forwarder is on and
/// Traefik believes it, and gone otherwise. A running current one is left alone.
///
/// # Errors
/// Podman is unreachable, or the container could not be removed, created or started.
pub async fn sync(
	podman: &Podman,
	supervisor: &Supervisor,
	data_dir: &Path,
) -> Result<(), PodmanError> {
	let existing = podman.inspect(CONTAINER).await?;
	let ip = match address(podman, data_dir).await? {
		Some(ip) if trusted(podman, ip).await? => ip,
		_ => {
			if existing.is_some() {
				supervisor.remove(CONTAINER).await;
				podman.remove(CONTAINER).await?;
			}
			return Ok(());
		}
	};
	let (exe, label) = current_exe().map_err(PodmanError::Invalid)?;
	let spec = container_spec(&exe, &label, &dir(data_dir), ip);
	if let Some(info) = existing {
		let current = info
			.config
			.and_then(|c| c.labels)
			.and_then(|mut l| l.remove(CONFIG_HASH_LABEL));
		if current.as_ref() == Some(&spec.labels[0].1) {
			if info.state.and_then(|s| s.running) != Some(true) {
				podman.start(CONTAINER).await?;
			}
			supervisor.add(CONTAINER).await;
			return Ok(());
		}
		supervisor.remove(CONTAINER).await;
		podman.remove(CONTAINER).await?;
	}
	podman
		.pull_if_missing(IMAGE)
		.await
		.map_err(PodmanError::Invalid)?;
	podman.create_container(spec).await?;
	podman.start(CONTAINER).await?;
	supervisor.add(CONTAINER).await;
	info!("forwarder started");
	Ok(())
}

/// Runs in the container: carries every connection to a socket in `dir` to Traefik.
///
/// # Errors
/// A socket cannot be bound.
pub async fn serve(dir: &Path) -> io::Result<()> {
	let mut listeners = Vec::new();
	for (name, port) in SOCKETS {
		let path = dir.join(name);
		match std::fs::remove_file(&path) {
			Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
			_ => {}
		}
		listeners.push(carry(
			UnixListener::bind(path)?,
			TRAEFIK_CONTAINER_NAME,
			port,
		));
	}
	futures_util::future::join_all(listeners).await;
	Ok(())
}

async fn carry(listener: UnixListener, host: &'static str, port: u16) {
	loop {
		let mut from = match listener.accept().await {
			Ok((stream, _)) => stream,
			Err(e) => {
				// Out of file descriptors, most likely: wait for some to close.
				warn!(error = %e, "accepting a connection failed");
				tokio::time::sleep(std::time::Duration::from_millis(100)).await;
				continue;
			}
		};
		tokio::spawn(async move {
			// By name each time: a new Traefik has a new address.
			match TcpStream::connect((host, port)).await {
				// An error here is a visitor or Traefik hanging up.
				Ok(mut to) => drop(tokio::io::copy_bidirectional(&mut from, &mut to).await),
				Err(e) => warn!(error = %e, port, "Traefik cannot be reached"),
			}
		});
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use tokio::io::{AsyncReadExt, AsyncWriteExt};

	const IP: Ipv4Addr = Ipv4Addr::new(10, 89, 0, 253);

	#[test]
	fn traefik_believes_one_address_on_the_entrypoints_it_has() {
		let web = "--entrypoints.web.proxyprotocol.trustedips=10.89.0.253/32";
		assert_eq!(trust_flags(IP, false), [web]);
		assert_eq!(
			trust_flags(IP, true),
			[
				web,
				"--entrypoints.websecure.proxyprotocol.trustedips=10.89.0.253/32"
			]
		);
	}

	#[test]
	fn the_container_has_the_trusted_address_and_publishes_nothing() {
		let spec = container_spec(
			Path::new("/bin/agent"),
			"v1",
			Path::new("/data/forwarder"),
			IP,
		);
		assert_eq!(spec.ipv4.as_deref(), Some("10.89.0.253"));
		assert_eq!(spec.network, "podkit");
		assert!(spec.published_ports.is_empty());
		assert_eq!(
			spec.binds,
			["/data/forwarder:/forwarder", "/bin/agent:/bin/agent:ro"]
		);
		let other = container_spec(
			Path::new("/bin/agent"),
			"v2",
			Path::new("/data/forwarder"),
			IP,
		);
		assert_ne!(spec.labels, other.labels, "an upgraded agent replaces it");
	}

	#[tokio::test]
	async fn a_connection_is_carried_both_ways_and_ends_with_the_visitor() {
		let dir = tempfile::tempdir().unwrap();
		let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let port = proxy.local_addr().unwrap().port();
		let path = dir.path().join("http.sock");
		tokio::spawn(carry(UnixListener::bind(&path).unwrap(), "127.0.0.1", port));

		let mut visitor = tokio::net::UnixStream::connect(&path).await.unwrap();
		visitor
			.write_all(b"PROXY header, then a request")
			.await
			.unwrap();
		visitor.shutdown().await.unwrap();
		let (mut seen, _) = proxy.accept().await.unwrap();
		let mut request = String::new();
		seen.read_to_string(&mut request).await.unwrap();
		assert_eq!(request, "PROXY header, then a request");
		seen.write_all(b"the answer").await.unwrap();
		drop(seen);
		let mut answer = String::new();
		visitor.read_to_string(&mut answer).await.unwrap();
		assert_eq!(answer, "the answer");
	}
}
