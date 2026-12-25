//! The network and the proxy container of an `allowlist` sandbox.
//!
//! The sandbox joins an internal network with no name server: no route leads off it, so the only
//! other thing it can talk to is the proxy. The proxy joins that network and one of its own with
//! a way out, which is limited like an `open` sandbox's ([`crate::egress`]), so a proxy gone
//! wrong still reaches no private address.

use std::net::Ipv4Addr;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bollard::query_parameters::{
	DownloadFromContainerOptionsBuilder, UploadToContainerOptionsBuilder,
};
use futures_util::StreamExt as _;
use outbound::allow;
use proto::sandbox::{SandboxBlocks, SandboxSpec};
use time::OffsetDateTime;

use super::certs::Authority;
use super::{Binding, CONFIG, Config, PORT, ROOTS};
use crate::egress;
use crate::model_download::IMAGE;
use crate::podman::{ContainerSpec, Podman};
use crate::sandbox::SandboxError;

/// Where the folder with the configuration is mounted in the proxy.
const MOUNT: &str = "/proxy";
/// Where the authority's certificate and the bundle with it are put in the sandbox.
pub const CA_DIR: &str = "/etc/podkit-ca";
const PROXY_LABEL: &str = "podkit.sandbox-proxy";
const MEMORY_BYTES: i64 = 128 << 20;
/// The image's certificate bundle, where the distributions keep it.
const BUNDLES: [&str; 2] = [
	"/etc/ssl/certs/ca-certificates.crt",
	"/etc/pki/tls/certs/ca-bundle.crt",
];
const MAX_BUNDLE: usize = 4 << 20;
/// Reading a file or a log out of a container gives up after this long.
const READ_TIMEOUT: Duration = Duration::from_secs(30);
/// Most of the proxy's log that is read for its last report.
const MAX_LOG: usize = 64 << 10;

/// The proxy's container and its network with a way out share this name.
#[must_use]
pub fn proxy_name(sandbox: &str) -> String {
	format!("{sandbox}-proxy")
}

fn dir(data_dir: &Path, sandbox: &str) -> PathBuf {
	data_dir.join("sandbox-proxy").join(sandbox)
}

fn failed(what: &str, e: impl std::fmt::Display) -> SandboxError {
	SandboxError::Failed(format!("{what}: {e}"))
}

/// Readable by the proxy's user, which is not the agent's; the folder above keeps others out.
async fn write(path: &Path, config: &Config) -> Result<(), SandboxError> {
	let bytes =
		serde_json::to_vec(config).map_err(|e| failed("writing the proxy's settings", e))?;
	let tmp = path.with_extension("tmp");
	let written = async {
		tokio::fs::write(&tmp, &bytes).await?;
		tokio::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644)).await?;
		tokio::fs::rename(&tmp, path).await
	};
	written
		.await
		.map_err(|e| failed("writing the proxy's settings", e))
}

/// The environment that points common tools at the proxy, and at the authority when it ends TLS.
/// A convenience only: nothing else is reachable whatever a program does with these.
#[must_use]
pub fn environment(proxy: Ipv4Addr, with_authority: bool) -> Vec<(String, String)> {
	let url = format!("http://{proxy}:{PORT}");
	let mut env: Vec<(String, String)> = ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"]
		.map(|k| (k.to_owned(), url.clone()))
		.into();
	env.extend(["NO_PROXY", "no_proxy"].map(|k| (k.to_owned(), "localhost,127.0.0.1".to_owned())));
	// Node reads the proxy variables only when told to.
	env.push(("NODE_USE_ENV_PROXY".to_owned(), "1".to_owned()));
	if with_authority {
		let bundle = format!("{CA_DIR}/bundle.pem");
		env.extend(
			[
				// OpenSSL, Go and Python's ssl module.
				"SSL_CERT_FILE",
				"CURL_CA_BUNDLE",
				"REQUESTS_CA_BUNDLE",
				"GIT_SSL_CAINFO",
				"PIP_CERT",
			]
			.map(|k| (k.to_owned(), bundle.clone())),
		);
		env.push(("NODE_EXTRA_CA_CERTS".to_owned(), format!("{CA_DIR}/ca.pem")));
	}
	env
}

/// The `address/prefix` of an internal network and the address the proxy takes on it: the second,
/// as the first may already be given out.
async fn subnet(podman: &Podman, network: &str) -> Result<(String, Ipv4Addr), SandboxError> {
	let answer = inspect_network(podman, network).await?;
	answer["subnets"]
		.as_array()
		.into_iter()
		.flatten()
		.filter_map(|s| s["subnet"].as_str())
		.find_map(|text| {
			let base: Ipv4Addr = text.split_once('/')?.0.parse().ok()?;
			let proxy = u32::from(base).checked_add(2)?;
			Some((text.to_owned(), Ipv4Addr::from(proxy)))
		})
		.ok_or_else(|| SandboxError::Failed(format!("network {network} has no IPv4 subnet")))
}

async fn inspect_network(
	podman: &Podman,
	network: &str,
) -> Result<serde_json::Value, SandboxError> {
	Ok(podman
		.libpod(
			reqwest::Method::GET,
			&format!("networks/{network}/json"),
			None,
		)
		.await?)
}

/// Refuses a sandbox whose confinement is not in force: its own network leads nowhere and
/// resolves nothing, its proxy runs, and the rules loaded now name the proxy's subnet.
///
/// # Errors
/// Any of these does not hold.
pub async fn verify(podman: &Podman, sandbox: &str) -> Result<(), SandboxError> {
	verify_closed(podman, sandbox).await?;
	if !running(podman, sandbox).await? {
		return Err(SandboxError::Failed(
			"the sandbox's proxy does not run".to_owned(),
		));
	}
	egress::verify_sandbox(podman, &proxy_name(sandbox))
		.await
		.map_err(SandboxError::Failed)
}

/// Refuses a sandbox whose own network leads anywhere or resolves names.
///
/// # Errors
/// It does.
pub async fn verify_closed(podman: &Podman, sandbox: &str) -> Result<(), SandboxError> {
	let own = inspect_network(podman, sandbox).await?;
	if own["internal"] != true || own["dns_enabled"] != false {
		return Err(SandboxError::Failed(
			"the sandbox's network is not closed".to_owned(),
		));
	}
	Ok(())
}

/// Makes the two networks, writes the configuration and starts the proxy. Returns its address
/// on the sandbox's network and the authority's certificate when there are credentials. The
/// caller has admitted [`proxy_name`] and holds that until the sandbox runs.
///
/// # Errors
/// Podman refuses, or the settings cannot be written.
pub async fn start(
	podman: &Podman,
	data_dir: &Path,
	spec: &SandboxSpec,
) -> Result<(Ipv4Addr, Option<String>), SandboxError> {
	let proxy = spec.proxy.clone().unwrap_or_default();
	let name = proxy_name(&spec.name);
	if podman.inspect_image(IMAGE).await?.is_none() {
		let mut pull = std::pin::pin!(podman.pull_image(IMAGE));
		while let Some(item) = pull.next().await {
			item.map_err(|e| failed("pulling the proxy's image", e))?;
		}
	}
	podman.create_network(&name, false).await?;
	// No name server on the sandbox's side: one that forwards would be a way out.
	podman
		.libpod(
			reqwest::Method::POST,
			"networks/create",
			Some(&serde_json::json!({
				"name": spec.name,
				"driver": "bridge",
				"internal": true,
				"dns_enabled": false,
			})),
		)
		.await?;
	let (client_net, address) = subnet(podman, &spec.name).await?;

	let now = OffsetDateTime::now_utc();
	let lifetime = time::Duration::seconds(i64::try_from(spec.lifetime_s).unwrap_or(86_400));
	let until = now + lifetime + time::Duration::hours(1);
	let mut authority = None;
	let mut bindings = Vec::with_capacity(proxy.inject.len());
	if !proxy.inject.is_empty() {
		let new = Authority::new(&spec.name, now - time::Duration::hours(1), until)
			.map_err(SandboxError::Failed)?;
		for credential in &proxy.inject {
			let (cert, key) = new.server(&credential.host).map_err(SandboxError::Failed)?;
			bindings.push(Binding {
				host: credential.host.clone(),
				port: credential.port,
				header: credential.header.clone(),
				placeholder: credential.placeholder.clone(),
				value: credential.value.clone(),
				masks: credential.masks.clone(),
				cert: STANDARD.encode(cert),
				key: STANDARD.encode(key),
			});
		}
		// The authority's key ends with it, here.
		authority = Some(new.pem);
	}
	let folder = dir(data_dir, &spec.name);
	let root = data_dir.join("sandbox-proxy");
	let made = async {
		tokio::fs::create_dir_all(&folder).await?;
		tokio::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).await?;
		tokio::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).await
	};
	made.await
		.map_err(|e| failed("making the proxy's folder", e))?;
	// The operator's authorities for upstreams that no public one signs.
	match tokio::fs::read(root.join(ROOTS)).await {
		Ok(pem) => tokio::fs::write(folder.join(ROOTS), pem)
			.await
			.map_err(|e| failed("copying the server's authorities", e))?,
		Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
		Err(e) => return Err(failed("reading the server's authorities", e)),
	}
	write(
		&folder.join(CONFIG),
		&Config {
			client_net,
			expires_at: u64::try_from(until.unix_timestamp()).unwrap_or(0),
			allow: proxy.allow,
			refused: proxy.refused,
			inject: bindings,
		},
	)
	.await?;

	podman
		.create_container(container_spec(spec, &folder, address)?)
		.await?;
	podman.start(&name).await?;
	Ok((address, authority))
}

static BINARY: OnceLock<PathBuf> = OnceLock::new();

/// Runs the proxies with the binary at `path`, not with this process's own: a test's process is
/// not the agent.
pub fn use_binary(path: PathBuf) {
	let _ = BINARY.set(path);
}

fn container_spec(
	spec: &SandboxSpec,
	folder: &Path,
	address: Ipv4Addr,
) -> Result<ContainerSpec, SandboxError> {
	let exe = match BINARY.get() {
		Some(path) => path.clone(),
		None => {
			crate::gateway::sidecar::current_exe()
				.map_err(SandboxError::Failed)?
				.0
		}
	};
	let mut binds = vec![
		format!("{}:{MOUNT}:ro", folder.display()),
		format!("{0}:{0}:ro", exe.display()),
	];
	if crate::gateway::sidecar::needs_nix_store(&exe) {
		// A dev build is linked against the Nix store; the released binary is static.
		binds.push("/nix/store:/nix/store:ro".to_owned());
	}
	let name = proxy_name(&spec.name);
	Ok(ContainerSpec {
		name: name.clone(),
		image: IMAGE.to_owned(),
		entrypoint: Some(vec![exe.display().to_string()]),
		command: Some(vec![
			"--sandbox-proxy".to_owned(),
			format!("--dir={MOUNT}"),
			format!("--listen={address}:{PORT}"),
		]),
		network: spec.name.clone(),
		ipv4: Some(address.to_string()),
		extra_networks: vec![(name, Vec::new())],
		labels: vec![(PROXY_LABEL.to_owned(), "1".to_owned())],
		binds,
		memory_bytes: Some(MEMORY_BYTES),
		cpu_cores: Some(1.0),
		egress: spec.egress.clone(),
		stop_timeout_s: Some(0),
		options: proto::ContainerOptions {
			user: Some("65534:65534".to_owned()),
			cap_drop: vec!["ALL".to_owned()],
			read_only: true,
			..Default::default()
		},
		..Default::default()
	})
}

/// The certificate bundle of the created sandbox's image, empty when it has none.
async fn image_bundle(podman: &Podman, sandbox: &str) -> Vec<u8> {
	for path in BUNDLES {
		let options = DownloadFromContainerOptionsBuilder::new()
			.path(path)
			.build();
		let mut stream = podman
			.docker()
			.download_from_container(sandbox, Some(options));
		let mut archive = Vec::new();
		let read = async {
			while let Some(Ok(chunk)) = stream.next().await {
				archive.extend_from_slice(&chunk);
				if archive.len() > MAX_BUNDLE {
					break;
				}
			}
		};
		// The image's file: it may never end.
		if tokio::time::timeout(READ_TIMEOUT, read).await.is_err() {
			continue;
		}
		let mut entries = tar::Archive::new(archive.as_slice());
		let found = entries.entries().ok().and_then(|mut all| {
			let mut entry = all.next()?.ok()?;
			if !entry.header().entry_type().is_file() {
				return None;
			}
			let mut bytes = Vec::new();
			std::io::Read::read_to_end(&mut entry, &mut bytes).ok()?;
			Some(bytes)
		});
		if let Some(bytes) = found {
			return bytes;
		}
	}
	Vec::new()
}

/// Puts the authority's certificate, and the image's bundle with it, into the created sandbox.
///
/// # Errors
/// Podman refuses the copy.
pub async fn install_authority(
	podman: &Podman,
	sandbox: &str,
	pem: &str,
) -> Result<(), SandboxError> {
	let mut bundle = image_bundle(podman, sandbox).await;
	if !bundle.is_empty() && !bundle.ends_with(b"\n") {
		bundle.push(b'\n');
	}
	bundle.extend_from_slice(pem.as_bytes());
	let mut tar = tar::Builder::new(Vec::new());
	let folder = CA_DIR.trim_start_matches('/');
	let build = |tar: &mut tar::Builder<Vec<u8>>| -> std::io::Result<()> {
		let mut header = tar::Header::new_gnu();
		header.set_entry_type(tar::EntryType::Directory);
		header.set_mode(0o755);
		header.set_size(0);
		tar.append_data(&mut header, format!("{folder}/"), std::io::empty())?;
		for (name, bytes) in [
			("ca.pem", pem.as_bytes()),
			("bundle.pem", bundle.as_slice()),
		] {
			let mut header = tar::Header::new_gnu();
			header.set_mode(0o644);
			header.set_size(bytes.len() as u64);
			tar.append_data(&mut header, format!("{folder}/{name}"), bytes)?;
		}
		Ok(())
	};
	build(&mut tar).map_err(|e| failed("packing the certificate", e))?;
	let archive = tar
		.into_inner()
		.map_err(|e| failed("packing the certificate", e))?;
	let options = UploadToContainerOptionsBuilder::new().path("/").build();
	podman
		.docker()
		.upload_to_container(sandbox, Some(options), bollard::body_full(archive.into()))
		.await?;
	Ok(())
}

/// Whether the proxy of `sandbox` runs.
async fn running(podman: &Podman, sandbox: &str) -> Result<bool, SandboxError> {
	Ok(podman
		.inspect(&proxy_name(sandbox))
		.await?
		.and_then(|c| c.state)
		.and_then(|s| s.running)
		.unwrap_or(false))
}

/// Removes the proxy, its settings and both networks; missing ones are fine.
///
/// # Errors
/// Podman refuses a removal.
pub async fn remove(podman: &Podman, data_dir: &Path, sandbox: &str) -> Result<(), SandboxError> {
	let name = proxy_name(sandbox);
	podman.remove(&name).await?;
	egress::forget(&name).await;
	match podman.remove_network(&name).await {
		Ok(()) => egress::refresh(podman).await,
		Err(e) if e.is_not_found() => {}
		Err(e) => return Err(e.into()),
	}
	match tokio::fs::remove_dir_all(dir(data_dir, sandbox)).await {
		Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
			Err(failed("removing the proxy's settings", e))
		}
		_ => Ok(()),
	}
}

/// What the proxy last reported: its refusals.
///
/// # Errors
/// There is no proxy.
pub async fn blocks(podman: &Podman, sandbox: &str) -> Result<SandboxBlocks, SandboxError> {
	let name = proxy_name(sandbox);
	if podman.inspect(&name).await?.is_none() {
		return Err(SandboxError::NotFound(
			"the sandbox has no allow list".to_owned(),
		));
	}
	let mut lines = std::pin::pin!(podman.logs(&name, Some(5), false));
	let mut text = Vec::new();
	let read = async {
		while let Some(line) = lines.next().await {
			text.extend_from_slice(&line?.into_bytes());
			if text.len() > MAX_LOG {
				break;
			}
		}
		Ok::<_, SandboxError>(())
	};
	tokio::time::timeout(READ_TIMEOUT, read)
		.await
		.map_err(|_| SandboxError::Failed("the proxy's log took too long".to_owned()))??;
	Ok(String::from_utf8_lossy(&text)
		.lines()
		.rev()
		.find_map(|l| serde_json::from_str(l).ok())
		.unwrap_or_default())
}

/// Puts a new allow list in force, without touching the credentials.
///
/// # Errors
/// An entry is wrong, or there is no proxy.
pub async fn set_allow(
	data_dir: &Path,
	sandbox: &str,
	entries: &[String],
) -> Result<(), SandboxError> {
	let entries = allow::normalize(entries).map_err(SandboxError::Invalid)?;
	let path = dir(data_dir, sandbox).join(CONFIG);
	let bytes = tokio::fs::read(&path)
		.await
		.map_err(|_| SandboxError::NotFound("the sandbox has no allow list".to_owned()))?;
	// Not the parser's words: they could quote a value.
	let mut config: Config = serde_json::from_slice(&bytes)
		.map_err(|_| SandboxError::Failed("the proxy's settings cannot be read".to_owned()))?;
	config.allow = entries;
	write(&path, &config).await
}
