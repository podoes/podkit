//! Container operations against a Podman REST socket. Podman's API is
//! Docker-Engine-API compatible, so `bollard` talks to it unmodified.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use bollard::Docker;
use bollard::auth::DockerCredentials;
use bollard::container::LogOutput;
use bollard::models::{
	ContainerCreateBody, ContainerInspectResponse, ContainerSummary, CreateImageInfo,
	DeviceMapping, EndpointIpamConfig, EndpointSettings, EventMessage, HealthConfig, HostConfig,
	HostConfigLogConfig, ImageInspect, ImageSummary, NetworkConnectRequest, NetworkCreateRequest,
	NetworkingConfig, PortBinding, ResourcesUlimits, RestartPolicy, RestartPolicyNameEnum,
	VolumeCreateRequest,
};
use bollard::query_parameters::{
	BuildImageOptions, CreateContainerOptions, CreateImageOptions, EventsOptions,
	ExportImageOptions, InspectContainerOptions, InspectImageOptions, ListContainersOptions,
	ListImagesOptions, LogsOptions, RemoveContainerOptions, RemoveImageOptions,
	StartContainerOptions, StopContainerOptions,
};
use futures_util::{Stream, StreamExt, stream};
use proto::{GpuDevices, GpuRequest, GpuVendor, RegistryAuth};

mod containers;
mod exec;
mod images;
mod networks;

pub use containers::*;
pub use exec::*;
pub use images::*;

/// Per-request timeout of the Podman client. It bounds the wait for response
/// headers only; streamed bodies (builds, logs, events) run untimed.
pub(crate) const REQUEST_TIMEOUT_SECS: u64 = 900;

/// Failure of a Podman operation.
#[derive(Debug, thiserror::Error)]
pub enum PodmanError {
	/// The Podman API answered with an error or could not be reached.
	#[error("{0}")]
	Api(#[from] bollard::errors::Error),
	/// An image build reported an error.
	#[error("{0}")]
	Build(String),
	/// Local file access failed.
	#[error("{0}")]
	Io(#[from] std::io::Error),
	/// The request cannot be carried out as it was sent; the message says what to change.
	#[error("{0}")]
	Invalid(String),
}

impl PodmanError {
	/// HTTP status Podman answered with, if any.
	#[must_use]
	pub fn status(&self) -> Option<u16> {
		match self {
			Self::Api(bollard::errors::Error::DockerResponseServerError {
				status_code, ..
			}) => Some(*status_code),
			_ => None,
		}
	}

	/// Whether trying again later can help: Podman could not be reached, or a file could not be
	/// read. An answer that refuses the request, or a request that cannot be carried out, will
	/// be the same next time.
	#[must_use]
	pub fn is_transient(&self) -> bool {
		match self {
			Self::Api(_) => self.status().is_none(),
			Self::Io(_) => true,
			Self::Build(_) | Self::Invalid(_) => false,
		}
	}

	/// Podman said the object does not exist.
	#[must_use]
	pub fn is_not_found(&self) -> bool {
		self.status() == Some(404)
	}
}

/// Handle on one server's Podman.
#[derive(Clone)]
pub struct Podman {
	docker: Docker,
	/// For the calls `bollard` cannot make; see [`crate::runtimes`].
	socket: Option<Arc<str>>,
}

impl Podman {
	/// Wraps an existing connection.
	#[must_use]
	pub fn new(docker: Docker) -> Self {
		Self {
			docker,
			socket: None,
		}
	}

	/// The same handle, able to reach the libpod API on `socket_path`.
	#[must_use]
	pub fn with_socket(mut self, socket_path: &str) -> Self {
		self.socket = Some(socket_path.into());
		self
	}

	/// The path of the Podman API socket, when known.
	pub(crate) fn socket(&self) -> Option<&str> {
		self.socket.as_deref()
	}

	/// Connects to a Podman API socket.
	///
	/// # Errors
	/// The socket does not exist or cannot be opened.
	pub fn connect(socket_path: &str) -> Result<Self, PodmanError> {
		let docker = Docker::connect_with_socket(
			socket_path,
			REQUEST_TIMEOUT_SECS,
			bollard::API_DEFAULT_VERSION,
		)?;
		Ok(Self::new(docker).with_socket(socket_path))
	}

	/// The underlying bollard client.
	#[must_use]
	pub fn docker(&self) -> &Docker {
		&self.docker
	}

	/// Podman's reported version.
	///
	/// # Errors
	/// Podman is unreachable.
	pub async fn version(&self) -> Result<String, PodmanError> {
		Ok(self.docker.version().await?.version.unwrap_or_default())
	}

	/// Whether Podman runs rootless, from the security options its `/info` lists.
	///
	/// # Errors
	/// Podman is unreachable.
	pub async fn rootless(&self) -> Result<bool, PodmanError> {
		let options = self
			.docker
			.info()
			.await?
			.security_options
			.unwrap_or_default();
		Ok(lists_rootless(&options))
	}

	/// [`Self::rootless`] and the OCI runtime Podman uses when none is named, from one `/info`.
	///
	/// # Errors
	/// Podman is unreachable.
	pub async fn host_facts(&self) -> Result<(bool, Option<String>), PodmanError> {
		let info = self.docker.info().await?;
		Ok((
			lists_rootless(&info.security_options.unwrap_or_default()),
			info.default_runtime.filter(|r| !r.is_empty()),
		))
	}

	/// Podman's storage root (images and volumes live below it), when it says.
	///
	/// # Errors
	/// Podman is unreachable.
	pub async fn graph_root(&self) -> Result<Option<String>, PodmanError> {
		Ok(self.docker.info().await?.docker_root_dir)
	}

	/// The container events `since`..`until` (unix seconds) that the charts mark: `die`,
	/// `oom` and `restart`. Podman's compat API names a death either `die` or `died`, so
	/// both are asked for. With `until` set the API answers with the past and closes, so
	/// nothing stays subscribed.
	///
	/// # Errors
	/// Podman is unreachable.
	pub async fn events_between(
		&self,
		since: i64,
		until: i64,
	) -> Result<Vec<EventMessage>, PodmanError> {
		let filters = HashMap::from([
			("type".to_string(), vec!["container".to_string()]),
			(
				"event".to_string(),
				["die", "died", "oom", "restart"].map(String::from).to_vec(),
			),
		]);
		let mut stream = std::pin::pin!(self.docker.events(Some(EventsOptions {
			since: Some(since.to_string()),
			until: Some(until.to_string()),
			filters: Some(filters),
		})));
		let mut out = Vec::new();
		while let Some(item) = stream.next().await {
			out.push(item?);
		}
		Ok(out)
	}

	/// Container `die`/`died` events. Podman's compat API may name the event
	/// either way, so both are subscribed.
	pub fn die_events(&self) -> impl Stream<Item = Result<EventMessage, PodmanError>> + '_ {
		let filters = HashMap::from([
			("type".to_string(), vec!["container".to_string()]),
			(
				"event".to_string(),
				vec!["die".to_string(), "died".to_string()],
			),
		]);
		self.docker
			.events(Some(EventsOptions {
				filters: Some(filters),
				..Default::default()
			}))
			.map(|item| item.map_err(PodmanError::from))
	}
}

/// Resolves the current user's default rootless podman socket path
/// (`$XDG_RUNTIME_DIR/podman/podman.sock`, falling back to
/// `/run/user/<uid>/podman/podman.sock`). Does not verify the socket exists.
#[must_use]
pub fn local_socket_path() -> String {
	format!("{}/podman/podman.sock", runtime_dir())
}

/// The current user's runtime directory: `$XDG_RUNTIME_DIR`, else `/run/user/<uid>`.
pub(crate) fn runtime_dir() -> String {
	std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| format!("/run/user/{}", current_uid()))
}

fn current_uid() -> u32 {
	unsafe extern "C" {
		fn getuid() -> u32;
	}
	unsafe { getuid() }
}

/// Whether `/info`'s security options mark a rootless Podman: it lists `name=rootless`
/// (alone or with more `key=value` pairs, comma separated).
fn lists_rootless(options: &[String]) -> bool {
	options
		.iter()
		.any(|o| o.split(',').any(|kv| kv.trim() == "name=rootless"))
}

#[cfg(test)]
mod tests;
