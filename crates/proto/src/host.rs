//! Every container, image and volume on a server's host, podkit's or not (`/v1/host/...`).
//!
//! The agent decides what is podkit's ([`HostContainer::managed`]) and refuses to show the
//! inside of, or act on, anything that is, whatever it is asked.

use serde::{Deserialize, Serialize};

use crate::{ContainerState, ResourceRef};

/// A [`crate::Health::features`] entry: the agent answers `/v1/host/...`.
pub const FEATURE_HOST_CONTAINERS: &str = "host-containers";

/// Whether `id` is a full container or image id: 64 lowercase hex digits. Actions take nothing
/// else, so a name reused since the page was read is never hit.
#[must_use]
pub fn is_full_id(id: &str) -> bool {
	id.len() == 64
		&& id
			.bytes()
			.all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

/// What can be done to a container podkit did not make.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostAction {
	/// Starts it.
	Start,
	/// Stops it.
	Stop,
	/// Stops and starts it.
	Restart,
	/// Removes the container and keeps its volumes, anonymous ones too.
	Remove,
}

impl HostAction {
	/// Its name in a path.
	#[must_use]
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Start => "start",
			Self::Stop => "stop",
			Self::Restart => "restart",
			Self::Remove => "remove",
		}
	}

	/// The inverse of [`HostAction::as_str`].
	#[must_use]
	pub fn parse(raw: &str) -> Option<Self> {
		[Self::Start, Self::Stop, Self::Restart, Self::Remove]
			.into_iter()
			.find(|a| a.as_str() == raw)
	}
}

/// That a container is podkit's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Managed {
	/// The application, database, model, bucket or stack service it runs, when its labels say.
	pub resource: Option<ResourceRef>,
}

/// One container of the host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostContainer {
	/// The full id.
	pub id: String,
	/// The container's name.
	pub name: String,
	/// The image reference it was made from.
	pub image: String,
	/// Its state.
	pub state: ContainerState,
	/// As `0.0.0.0:8080->80/tcp`, or `80/tcp` when not published.
	pub ports: Vec<String>,
	/// Unix time it was created.
	pub created: i64,
	/// Share of the whole host's CPU now, 0 to 100. Running containers only.
	pub cpu_percent: Option<f64>,
	/// Memory without page cache, in bytes. Running containers only.
	pub mem_used: Option<u64>,
	/// Set when it is podkit's.
	pub managed: Option<Managed>,
}

/// `GET /v1/host/containers`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostContainers {
	/// The user whose Podman this is: a name, or `uid 1000`.
	pub user: Option<String>,
	/// Whether that Podman is rootless.
	pub rootless: Option<bool>,
	/// By name.
	pub containers: Vec<HostContainer>,
}

/// One mount of a container.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct HostMount {
	/// `bind`, `volume` or `tmpfs`.
	pub kind: String,
	/// The host path, or the volume's name.
	pub source: String,
	/// Where the container sees it.
	pub destination: String,
	/// Mounted read-only.
	pub read_only: bool,
}

/// What only a reader who may see secrets gets: any of it can carry one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct HostSecrets {
	/// `NAME=value`.
	pub env: Vec<String>,
	/// The entrypoint.
	pub entrypoint: Vec<String>,
	/// The command.
	pub command: Vec<String>,
	/// The healthcheck's test.
	pub healthcheck: Vec<String>,
	/// `key=value`.
	pub labels: Vec<String>,
}

/// `GET /v1/host/containers/{id}?reveal=`: one container podkit did not make.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct HostInspect {
	/// The full id.
	pub id: String,
	/// The container's name.
	pub name: String,
	/// The image reference.
	pub image: String,
	/// The image's id.
	pub image_id: String,
	/// Its state.
	pub state: ContainerState,
	/// The last exit code.
	pub exit_code: Option<i64>,
	/// Podman's restart policy.
	pub restart_policy: String,
	/// As in the list.
	pub ports: Vec<String>,
	/// The networks it is on.
	pub networks: Vec<String>,
	/// Its mounts.
	pub mounts: Vec<HostMount>,
	/// Environment variable names, sorted.
	pub env_names: Vec<String>,
	/// Label names, sorted.
	pub label_names: Vec<String>,
	/// Only when asked for with `reveal`.
	pub secrets: Option<HostSecrets>,
}

/// An image no container uses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct HostImage {
	/// Without the `sha256:` prefix.
	pub id: String,
	/// Its tags, or its digest references when it has none.
	pub refs: Vec<String>,
	/// Bytes, layers it shares with other images included.
	pub size: u64,
}

/// A volume no container mounts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct HostVolume {
	/// The volume's name.
	pub name: String,
	/// `None` when Podman did not say in time.
	pub size: Option<u64>,
}

/// What a prune would remove: `POST /v1/host/reclaimable`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Reclaimable {
	/// Unused images.
	pub images: Vec<HostImage>,
	/// Dangling volumes.
	pub volumes: Vec<HostVolume>,
}

/// The body of `POST /v1/host/reclaimable`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReclaimableRequest {
	/// Image references the control plane may still deploy from, as a rollback does.
	pub keep_images: Vec<String>,
}

/// The body of `POST /v1/host/prune`: what a preview showed. Only those still unused are
/// removed, and nothing else.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PruneRequest {
	/// As in [`ReclaimableRequest::keep_images`].
	pub keep_images: Vec<String>,
	/// Image ids from the preview.
	pub images: Vec<String>,
	/// Volume names from the preview.
	pub volumes: Vec<String>,
}

/// What a prune did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Pruned {
	/// Images removed.
	pub images: Vec<HostImage>,
	/// Volumes removed.
	pub volumes: Vec<HostVolume>,
	/// Asked for and left alone: in use again, gone, or refused by Podman.
	pub skipped: Vec<String>,
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn only_a_full_lowercase_hex_id_names_a_container() {
		assert!(is_full_id(&"0a".repeat(32)));
		for bad in [
			"web".to_owned(),
			"0a".repeat(6),
			"0A".repeat(32),
			format!("{}/", "0a".repeat(31) + "0"),
			"..".to_owned(),
		] {
			assert!(!is_full_id(&bad), "{bad}");
		}
	}
}
