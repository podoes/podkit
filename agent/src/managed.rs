//! What on a host is podkit's, decided here and nowhere else.
//!
//! The host view ([`crate::host`]) shows only the outside of such a thing and never acts on it.
//! podkit's containers, volumes and images are recognised by the names and labels it gives them,
//! and the control plane's own installation by the names the install guide and `compose.yaml`
//! give it and by what it mounts. When in doubt, it is podkit's.

use std::collections::HashMap;
use std::hash::BuildHasher;
use std::path::PathBuf;

use bollard::models::MountPoint;

/// Container and volume names podkit gives. The second is what Quadlet calls the volume of the
/// install guide's `podkit-db.volume`.
const NAME_PREFIXES: [&str; 2] = ["podkit", "systemd-podkit"];
const LABEL_PREFIXES: [&str; 2] = ["podkit.", "podgate."];
/// Labels whose value names the compose project or the systemd unit something belongs to.
const OWNER_LABELS: [&str; 3] = [
	"com.docker.compose.project",
	"io.podman.compose.project",
	"PODMAN_SYSTEMD_UNIT",
];
/// Organisation podkit's own images are published under.
const PUBLISHER: &str = "/podoes/";

/// What the agent knows about itself.
pub struct Host {
	/// The agent's own container, when it runs in one.
	pub own_id: Option<String>,
	/// The agent's state directory: whatever mounts from it is part of podkit.
	pub data_dir: PathBuf,
}

fn named(name: &str) -> bool {
	NAME_PREFIXES.iter().any(|p| name.starts_with(p))
}

fn labelled<S: BuildHasher>(labels: Option<&HashMap<String, String, S>>) -> bool {
	labels.into_iter().flatten().any(|(key, value)| {
		LABEL_PREFIXES.iter().any(|p| {
			key.get(..p.len())
				.is_some_and(|head| head.eq_ignore_ascii_case(p))
		}) || (OWNER_LABELS.contains(&key.as_str()) && named(value))
	})
}

/// Whether the volume is podkit's: an application's, database's, stack's, model's or tailnet
/// node's, a helper's cache, or the control plane's own, also under a compose project's name.
#[must_use]
pub fn volume<S: BuildHasher>(name: &str, labels: Option<&HashMap<String, String, S>>) -> bool {
	named(name)
		|| name.contains("_podkit")
		|| numbered(name, "model-files-", "")
		|| numbered(name, "ts-app-", "-state")
		|| labelled(labels)
}

fn numbered(name: &str, prefix: &str, suffix: &str) -> bool {
	name.strip_prefix(prefix)
		.and_then(|rest| rest.strip_suffix(suffix))
		.is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether a tag or digest reference names an image podkit built or publishes.
#[must_use]
pub fn image_ref(reference: &str) -> bool {
	let repository = reference.split('@').next().unwrap_or(reference);
	let last = repository.rsplit('/').next().unwrap_or(repository);
	named(last) || repository.contains(PUBLISHER)
}

/// Whether an image is podkit's, by any of its references or labels.
#[must_use]
pub fn image<'a, S: BuildHasher>(
	refs: impl IntoIterator<Item = &'a String>,
	labels: Option<&HashMap<String, String, S>>,
) -> bool {
	refs.into_iter().any(|r| image_ref(r)) || labelled(labels)
}

impl Host {
	/// Whether a container is podkit's.
	#[must_use]
	pub fn container(
		&self,
		id: &str,
		name: &str,
		image: &str,
		labels: Option<&HashMap<String, String>>,
		mounts: &[MountPoint],
	) -> bool {
		self.own_id.as_deref() == Some(id)
			|| named(name)
			|| image_ref(image)
			|| labelled(labels)
			|| mounts.iter().any(|m| self.mount(m))
	}

	fn mount(&self, mount: &MountPoint) -> bool {
		if mount.typ.as_deref() == Some("volume") {
			return mount
				.name
				.as_deref()
				.is_some_and(|n| volume(n, None::<&HashMap<String, String>>));
		}
		mount
			.source
			.as_deref()
			.is_some_and(|s| std::path::Path::new(s).starts_with(&self.data_dir))
	}
}

/// The agent's own container id, from the file Podman puts in every container.
#[must_use]
pub fn own_container(containerenv: &str) -> Option<String> {
	containerenv
		.lines()
		.find_map(|line| line.strip_prefix("id=\""))
		.and_then(|rest| rest.strip_suffix('"'))
		.filter(|id| proto::host::is_full_id(id))
		.map(str::to_owned)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn host() -> Host {
		Host {
			own_id: Some("ab".repeat(32)),
			data_dir: PathBuf::from("/home/u/.podkit"),
		}
	}

	fn labels(pairs: &[(&str, &str)]) -> HashMap<String, String> {
		pairs
			.iter()
			.map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
			.collect()
	}

	fn volume_mount(name: &str) -> MountPoint {
		MountPoint {
			typ: Some("volume".to_owned()),
			name: Some(name.to_owned()),
			..Default::default()
		}
	}

	fn bind(source: &str) -> MountPoint {
		MountPoint {
			typ: Some("bind".to_owned()),
			source: Some(source.to_owned()),
			..Default::default()
		}
	}

	fn managed(name: &str) -> bool {
		host().container("cd", name, "docker.io/library/alpine:3.21", None, &[])
	}

	#[test]
	fn everything_podkit_names_is_its_own() {
		for name in [
			"podkit-app-12-40",
			"podkit-app-12-40-r2",
			"podkit-app-12-canary-41",
			"podkit-db-3-9",
			"podkit-pooler-3",
			"podkit-upgrade-src-3",
			"podkit-drill-7",
			"podkit-model-4-2",
			"podkit-modeldl-model-files-4",
			"podkit-stack-5-web-1",
			"podkit-cron-8",
			"podkit-predeploy-app-12",
			"podkit-traefik",
			"podkit-podgate",
			"podkit-podgate-provider",
			"podkit-ingress-refresh",
			"podkit-cloudflared",
			"podkit-forwarder",
			"podkit-ts-app-12-1",
			"podkit-gateway",
			"podkit-sbx-9",
			"podkit-probe-4-1",
			"podkit-build-plan-1-1",
			"podkit-scan-trivy-1-1",
			"podkit-volbk-1",
			"podkit-pitr-1",
			// The control plane: compose, the install guide's Quadlet, and by hand.
			"podkit-server-1",
			"podkit_database_1",
			"podkit-db",
			"systemd-podkit-db",
			"podkit",
		] {
			assert!(managed(name), "{name}");
		}
		for name in ["web", "my-podkit", "pod", "postgres"] {
			assert!(!managed(name), "{name}");
		}
	}

	#[test]
	fn a_container_is_podkits_by_label_image_mount_or_identity() {
		let c = |labels: Option<&HashMap<String, String>>, image: &str, mounts: &[MountPoint]| {
			host().container("cd", "web", image, labels, mounts)
		};
		for pair in [
			("podkit.service", "app-1"),
			("PODKIT.cron", "1"),
			("podgate.host", "x"),
			("com.docker.compose.project", "podkit"),
			("PODMAN_SYSTEMD_UNIT", "podkit-server.service"),
		] {
			assert!(c(Some(&labels(&[pair])), "alpine", &[]), "{pair:?}");
		}
		for image in [
			"ghcr.io/podoes/podkit:0.3.0",
			"ghcr.io/podoes/podkit@sha256:aa",
			"localhost/podkit-app-1:abc",
		] {
			assert!(c(None, image, &[]), "{image}");
		}
		assert!(c(None, "postgres", &[volume_mount("srv_podkit-db")]));
		assert!(c(None, "x", &[bind("/home/u/.podkit/agent.sock")]));
		assert!(host().container(&"ab".repeat(32), "agent", "x", None, &[]));

		let own = labels(&[
			("traefik.enable", "true"),
			("com.docker.compose.project", "blog"),
		]);
		assert!(!c(
			Some(&own),
			"docker.io/library/postgres:18",
			&[volume_mount("blog_data"), bind("/srv/podkit-notes")]
		));
	}

	#[test]
	fn podkits_volumes_are_recognised_whether_mounted_or_not() {
		for name in [
			"podkit-vol-7",
			"podkit-db-3-data",
			"podkit-db-3-wal-g2",
			"podkit-stack-5-data",
			"podkit-model-4-state",
			"podkit-scanner-db",
			"podkit-railpack-cache",
			"model-files-77151290893914112",
			"ts-app-12-state",
			"podkit_podkit-db",
			"srv_podkit-data",
			"systemd-podkit-db",
		] {
			assert!(volume(name, None::<&HashMap<String, String>>), "{name}");
		}
		assert!(volume("x", Some(&labels(&[("podkit.backup", "1")]))));
		for name in ["blog_data", "model-files-notes", "ts-app-state", "pgdata"] {
			assert!(!volume(name, None::<&HashMap<String, String>>), "{name}");
		}
	}

	#[test]
	fn the_own_container_is_read_from_containerenv() {
		let id = "0f".repeat(32);
		let file = format!("engine=\"podman-5\"\nname=\"agent\"\nid=\"{id}\"\n");
		assert_eq!(own_container(&file), Some(id));
		assert_eq!(own_container("engine=\"x\"\n"), None);
		assert_eq!(own_container(""), None);
	}
}
