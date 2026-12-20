//! Rootless netavark keeps one aardvark-dns file per network, in
//! `$XDG_RUNTIME_DIR/containers/networks/aardvark-dns/`, and loses track of it in two ways
//! (netavark issue 1528, podkit#520).
//!
//! - Removing two containers of one network at once is a lost update: its `delete_entry` takes no
//!   lock, so a line stays in the file and the file is never deleted. [`hold`] makes the agent
//!   take the containers of one network down one at a time.
//! - A file whose network is gone stays behind. The next aardvark-dns, in a new rootless network
//!   namespace, binds the gateway of a bridge that does not exist, and no container on a network
//!   with DNS starts until the file is gone or the host reboots. [`clear_stale`] removes such
//!   files, but only while no container is left, so no running aardvark-dns is under it.
//!
//! [`clear_stale`] runs before a container is created and when the agent starts. A check after a
//! removal would rarely fire: the ingress container of a server usually outlives every app, so the
//! host is hardly ever empty at that moment. The point at which the empty host matters is the
//! first container created on it.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use tokio::sync::OwnedMutexGuard;
use tracing::{info, warn};

use crate::podman::Podman;

/// One lock per network name; a lock nobody holds or waits for is dropped on the next [`hold`].
static LOCKS: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
	LazyLock::new(Mutex::default);

/// Waits for, and holds, the lock of every network in `networks`. Locks are taken in name order,
/// so two callers with overlapping sets cannot wait on each other.
pub(crate) async fn hold(networks: impl IntoIterator<Item = String>) -> Vec<OwnedMutexGuard<()>> {
	let names: BTreeSet<String> = networks.into_iter().collect();
	let locks: Vec<_> = {
		let mut map = LOCKS.lock().unwrap_or_else(PoisonError::into_inner);
		map.retain(|_, lock| Arc::strong_count(lock) > 1);
		names
			.into_iter()
			.map(|name| map.entry(name).or_default().clone())
			.collect()
	};
	let mut held = Vec::with_capacity(locks.len());
	for lock in locks {
		held.push(lock.lock_owned().await);
	}
	held
}

/// Where rootless netavark keeps the aardvark-dns files.
fn dns_dir() -> PathBuf {
	Path::new(&crate::podman::runtime_dir()).join("containers/networks/aardvark-dns")
}

/// Removes the aardvark-dns files of networks that no longer exist, when Podman is rootless and
/// no container is left. A file of a network Podman still lists is never touched. Best effort:
/// whatever cannot be read is left as it is.
pub async fn clear_stale(podman: &Podman) {
	clear_stale_in(podman, &dns_dir()).await;
}

async fn clear_stale_in(podman: &Podman, dir: &Path) {
	let files = file_names(dir).await;
	if files.is_empty() {
		return;
	}
	let docker = podman.docker();
	// Cheapest check first: on a busy host this runs before every container create.
	let options = bollard::query_parameters::ListContainersOptions {
		all: true,
		limit: Some(1),
		..Default::default()
	};
	match docker.list_containers(Some(options)).await {
		Ok(found) if found.is_empty() => {}
		_ => return,
	}
	if !matches!(podman.rootless().await, Ok(true)) {
		return;
	}
	let Ok(networks) = docker
		.list_networks(None::<bollard::query_parameters::ListNetworksOptions>)
		.await
	else {
		return;
	};
	let live: BTreeSet<String> = networks.into_iter().filter_map(|n| n.name).collect();
	for name in files.iter().filter(|f| !live.contains(*f)) {
		match tokio::fs::remove_file(dir.join(name)).await {
			Ok(()) => info!(network = %name, "removed a stale aardvark-dns file"),
			Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
			Err(e) => warn!(network = %name, error = %e, "stale aardvark-dns file stays"),
		}
	}
}

/// The regular files of `dir` that name a network. `aardvark.pid` belongs to the running
/// aardvark-dns, not to a network.
async fn file_names(dir: &Path) -> Vec<String> {
	let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
		return Vec::new();
	};
	let mut names = Vec::new();
	while let Ok(Some(entry)) = entries.next_entry().await {
		let is_file = entry.file_type().await.is_ok_and(|t| t.is_file());
		if let Some(name) = entry.file_name().to_str()
			&& is_file
			&& name != "aardvark.pid"
		{
			names.push(name.to_owned());
		}
	}
	names
}

#[cfg(test)]
mod tests {
	use std::sync::atomic::{AtomicUsize, Ordering};
	use std::time::Duration;

	use axum::body::Body;
	use axum::http::{Method, StatusCode, Uri};

	use super::*;

	/// A fake Podman. `containers` are `(name, network)`; a `DELETE` of one takes 50 ms and the
	/// fake counts how many are in flight per network and overall.
	struct Fake {
		_dir: tempfile::TempDir,
		podman: Podman,
		peak: Arc<AtomicUsize>,
	}

	impl Fake {
		fn new(rootless: bool, containers: &[(&str, &str)], networks: &[&str]) -> Self {
			#[allow(deprecated)]
			let _ = rustls::crypto::ring::default_provider().install_default();
			let containers: Vec<(String, String)> = containers
				.iter()
				.map(|(c, n)| ((*c).to_owned(), (*n).to_owned()))
				.collect();
			let networks: Vec<String> = networks.iter().map(|n| (*n).to_owned()).collect();
			let (inflight, peak_out) =
				(Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
			let peak = peak_out.clone();
			let app = axum::Router::new().fallback(move |method: Method, uri: Uri| {
				let (containers, networks) = (containers.clone(), networks.clone());
				let (inflight, peak) = (inflight.clone(), peak.clone());
				async move {
					let path = uri.path().to_owned();
					let ok = |body: String| (StatusCode::OK, Body::from(body));
					if path.ends_with("/info") {
						let options = if rootless {
							r#"["name=rootless"]"#
						} else {
							"[]"
						};
						return ok(format!(r#"{{"SecurityOptions":{options}}}"#));
					}
					if path.ends_with("/containers/json") {
						let listed: Vec<String> = containers
							.iter()
							.map(|(c, _)| format!(r#"{{"Id":"{c}","Names":["/{c}"]}}"#))
							.collect();
						return ok(format!("[{}]", listed.join(",")));
					}
					if path.ends_with("/networks") {
						let listed: Vec<String> = networks
							.iter()
							.map(|n| format!(r#"{{"Name":"{n}"}}"#))
							.collect();
						return ok(format!("[{}]", listed.join(",")));
					}
					let name = path
						.strip_suffix("/json")
						.and_then(|p| p.rsplit('/').next())
						.or_else(|| path.rsplit('/').next())
						.unwrap_or_default();
					let on = containers.iter().find(|(c, _)| c == name);
					if method == Method::GET && path.ends_with("/json") {
						return match on {
							Some((_, net)) => ok(format!(
								r#"{{"Id":"{name}","NetworkSettings":{{"Networks":{{"{net}":{{}}}}}}}}"#
							)),
							None => (StatusCode::NOT_FOUND, Body::from(r#"{"message":"no"}"#)),
						};
					}
					if method == Method::DELETE {
						let now = inflight.fetch_add(1, Ordering::SeqCst) + 1;
						peak.fetch_max(now, Ordering::SeqCst);
						tokio::time::sleep(Duration::from_millis(50)).await;
						inflight.fetch_sub(1, Ordering::SeqCst);
						return (StatusCode::NO_CONTENT, Body::empty());
					}
					(StatusCode::NOT_FOUND, Body::from("{}"))
				}
			});
			let dir = tempfile::tempdir().unwrap();
			let socket = dir.path().join("podman.sock");
			let listener = tokio::net::UnixListener::bind(&socket).unwrap();
			tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
			let podman = Podman::connect(&socket.display().to_string()).unwrap();
			Self {
				_dir: dir,
				podman,
				peak: peak_out,
			}
		}
	}

	async fn remove_together(fake: &Fake, names: &[&str]) {
		let removals = names.iter().map(|n| fake.podman.remove(n));
		for result in futures_util::future::join_all(removals).await {
			result.unwrap();
		}
	}

	#[tokio::test]
	async fn containers_of_one_network_are_removed_one_at_a_time() {
		let fake = Fake::new(
			true,
			&[
				("a1", "net-a"),
				("a2", "net-a"),
				("a3", "net-a"),
				("a4", "net-a"),
			],
			&["net-a"],
		);
		remove_together(&fake, &["a1", "a2", "a3", "a4"]).await;
		assert_eq!(fake.peak.load(Ordering::SeqCst), 1);
	}

	#[tokio::test]
	async fn containers_of_different_networks_are_removed_at_the_same_time() {
		let fake = Fake::new(
			true,
			&[("a1", "split-a"), ("b1", "split-b"), ("c1", "split-c")],
			&["split-a", "split-b", "split-c"],
		);
		remove_together(&fake, &["a1", "b1", "c1"]).await;
		assert_eq!(fake.peak.load(Ordering::SeqCst), 3);
	}

	fn dns_dir_with(files: &[&str]) -> tempfile::TempDir {
		let dir = tempfile::tempdir().unwrap();
		for f in files {
			std::fs::write(dir.path().join(f), "10.89.0.1\n").unwrap();
		}
		dir
	}

	fn left(dir: &tempfile::TempDir) -> Vec<String> {
		let mut names: Vec<String> = std::fs::read_dir(dir.path())
			.unwrap()
			.map(|e| e.unwrap().file_name().into_string().unwrap())
			.collect();
		names.sort();
		names
	}

	#[tokio::test]
	async fn an_empty_rootless_host_loses_the_files_of_networks_that_are_gone() {
		let fake = Fake::new(true, &[], &["podkit", "podkit-env-1"]);
		let dir = dns_dir_with(&["podkit", "podkit-env-1", "podkit-env-9", "aardvark.pid"]);
		clear_stale_in(&fake.podman, dir.path()).await;
		assert_eq!(left(&dir), ["aardvark.pid", "podkit", "podkit-env-1"]);
	}

	#[tokio::test]
	async fn a_host_with_a_container_keeps_every_file() {
		let fake = Fake::new(true, &[("web", "podkit")], &["podkit"]);
		let dir = dns_dir_with(&["podkit", "podkit-env-9"]);
		clear_stale_in(&fake.podman, dir.path()).await;
		assert_eq!(left(&dir), ["podkit", "podkit-env-9"]);
	}

	#[tokio::test]
	async fn a_rootful_host_keeps_every_file() {
		let fake = Fake::new(false, &[], &["podkit"]);
		let dir = dns_dir_with(&["podkit", "podkit-env-9"]);
		clear_stale_in(&fake.podman, dir.path()).await;
		assert_eq!(left(&dir), ["podkit", "podkit-env-9"]);
	}
}
