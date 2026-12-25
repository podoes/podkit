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

/// Per-request timeout of the Podman client. It bounds the wait for response
/// headers only; streamed bodies (builds, logs, events) run untimed.
pub(crate) const REQUEST_TIMEOUT_SECS: u64 = 900;

/// The CPU period the build's quota is measured against, in microseconds (the cgroup default).
const BUILD_CPU_PERIOD: i64 = 100_000;

/// The query of `POST /build` for one build: tag, Dockerfile and what `build` allows.
///
/// A cap goes to Podman's Docker-compatible build endpoint as `memory`, `memswap`,
/// `cpuperiod` and `cpuquota` (the query parameters of `ImageBuild` in
/// <https://docs.podman.io/en/latest/_static/api.html#tag/images/operation/ImageBuildLibpod>).
/// Swap is the same size as memory, i.e. none on top of it.
#[must_use]
#[allow(
	clippy::cast_possible_truncation,
	reason = "the quota is a positive float far below i64::MAX"
)]
pub fn build_query(tag: &str, dockerfile: &str, build: &proto::BuildOptions) -> BuildImageOptions {
	let memory = build.memory_bytes.filter(|b| *b > 0);
	let cpuquota = build
		.cpu_cores
		.filter(|c| *c > 0.0)
		.map(|c| (c * BUILD_CPU_PERIOD as f64).round().max(1000.0) as i64);
	BuildImageOptions {
		dockerfile: dockerfile.to_string(),
		t: Some(tag.to_string()),
		rm: true,
		forcerm: true,
		nocache: !build.cache,
		memory,
		memswap: memory,
		cpuperiod: cpuquota.map(|_| BUILD_CPU_PERIOD),
		cpuquota,
		..Default::default()
	}
}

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

/// Everything needed to create a container. Restart policy is always `no`
/// (the supervisor owns restarts) and logs always go to a capped `k8s-file`.
#[derive(Debug, Clone, Default)]
pub struct ContainerSpec {
	/// Unique container name.
	pub name: String,
	/// Image reference or id.
	pub image: String,
	/// Overrides the image command.
	pub command: Option<Vec<String>>,
	/// Environment.
	pub env: Vec<(String, String)>,
	/// Ports published on the host.
	pub published_ports: Vec<proto::PublishedPort>,
	/// Network to join; empty for the default one.
	pub network: String,
	/// DNS aliases on `network`.
	pub aliases: Vec<String>,
	/// A fixed IPv4 address on `network`.
	pub ipv4: Option<String>,
	/// Container labels.
	pub labels: Vec<(String, String)>,
	/// Volume or bind mounts as `source:destination`.
	pub binds: Vec<String>,
	/// Memory limit in bytes.
	pub memory_bytes: Option<i64>,
	/// CPU limit in cores.
	pub cpu_cores: Option<f64>,
	/// GPUs to pass through.
	pub gpus: Option<GpuRequest>,
	/// Replaces the image entrypoint.
	pub entrypoint: Option<Vec<String>>,
	/// `/dev/shm` size in bytes.
	pub shm_bytes: Option<i64>,
	/// All capabilities and devices (`--privileged`). Only the agent's own build containers
	/// ask for it; nothing a user writes reaches this field.
	pub privileged: bool,
	/// Seconds between SIGTERM and SIGKILL on stop.
	pub stop_timeout_s: Option<u32>,
	/// Networks joined after creation, with their DNS aliases.
	pub extra_networks: Vec<(String, Vec<String>)>,
	/// No network at all, loopback only (`--network none`); `network` and
	/// `extra_networks` must then be empty.
	pub no_network: bool,
	/// Shares the network of this container (`--network container:NAME`); `network` and
	/// `extra_networks` must then be empty.
	pub network_of: Option<String>,
	/// Outbound limits of a limited team's container; see [`crate::egress`].
	pub egress: Option<proto::Egress>,
	/// Settings only compose stacks use. `restart`, `isolated`, `net_aliases`
	/// and `files` are the deployer's business, not applied here.
	pub options: proto::ContainerOptions,
	/// Size-capped tmpfs volumes: path and size in MiB.
	pub tmpfs: Vec<(String, u32)>,
}

/// The capabilities a container drops: its own list, and for a limited container also the two
/// that let it pick another source address, whatever the engine's default set is.
pub(crate) fn cap_drop(limited: bool, own: &[String]) -> Option<Vec<String>> {
	let mut drop = own.to_vec();
	if limited {
		for cap in ["NET_RAW", "NET_ADMIN"] {
			if !drop.iter().any(|c| c == cap || c == "ALL") {
				drop.push(cap.to_owned());
			}
		}
	}
	(!drop.is_empty()).then_some(drop)
}

/// Podman reads a zero limit as none, so a zero, negative or non-finite one is an error here,
/// whatever the control plane meant by it.
///
/// # Errors
/// What is wrong with the limit.
pub fn check_limits(memory_bytes: Option<i64>, cpu_cores: Option<f64>) -> Result<(), String> {
	if memory_bytes.is_some_and(|b| b <= 0)
		|| cpu_cores.is_some_and(|c| !proto::cpu_meets_floor(c) || c > proto::MAX_CPU_CORES)
	{
		return Err(format!(
			"a memory limit must be more than 0 and a CPU limit between {} and {} cores; leave it out for none",
			proto::MIN_CPU_CORES,
			proto::MAX_CPU_CORES
		));
	}
	Ok(())
}

/// Device mappings for a GPU request: the CDI-name variant for NVIDIA
/// (`docs/spikes/gpu-cdi.md`), `/dev/kfd` plus `/dev/dri` for AMD.
///
/// # Errors
/// The request is empty or not expressible for the vendor.
pub fn gpu_devices(request: &GpuRequest) -> Result<Vec<DeviceMapping>, String> {
	let device = |path: String| DeviceMapping {
		path_on_host: Some(path),
		..Default::default()
	};
	let check_ids = |ids: &[String]| -> Result<(), String> {
		if ids.is_empty() {
			return Err("gpu id list is empty".to_string());
		}
		match ids.iter().find(|id| !valid_gpu_id(id)) {
			Some(bad) => Err(format!("invalid gpu id {bad:?}")),
			None => Ok(()),
		}
	};
	match (request.vendor, &request.devices) {
		(GpuVendor::Nvidia, GpuDevices::All) => Ok(vec![device("nvidia.com/gpu=all".to_string())]),
		(GpuVendor::Nvidia, GpuDevices::Count(0)) => {
			Err("gpu count must be at least 1".to_string())
		}
		(GpuVendor::Nvidia, GpuDevices::Count(n)) => Ok((0..*n)
			.map(|i| device(format!("nvidia.com/gpu={i}")))
			.collect()),
		(GpuVendor::Nvidia, GpuDevices::Ids(ids)) => {
			check_ids(ids)?;
			Ok(ids
				.iter()
				.map(|id| device(format!("nvidia.com/gpu={id}")))
				.collect())
		}
		(GpuVendor::Amd, GpuDevices::All) => Ok(vec![
			device("/dev/kfd".to_string()),
			device("/dev/dri".to_string()),
		]),
		(GpuVendor::Amd, GpuDevices::Ids(ids)) => {
			check_ids(ids)?;
			let mut devices = vec![device("/dev/kfd".to_string())];
			devices.extend(ids.iter().map(|id| device(format!("/dev/dri/{id}"))));
			Ok(devices)
		}
		(GpuVendor::Amd, GpuDevices::Count(_)) => {
			Err("AMD gpus are requested as all or by render node id".to_string())
		}
	}
}

fn valid_gpu_id(id: &str) -> bool {
	!id.is_empty()
		&& id
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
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

	/// Creates the network unless it exists.
	///
	/// # Errors
	/// Podman rejects the request.
	pub async fn ensure_network(&self, name: &str) -> Result<(), PodmanError> {
		match self
			.docker
			.create_network(NetworkCreateRequest {
				name: name.to_string(),
				..Default::default()
			})
			.await
		{
			Ok(_)
			| Err(bollard::errors::Error::DockerResponseServerError {
				status_code: 409, ..
			}) => Ok(()),
			Err(e) => Err(e.into()),
		}
	}

	/// Creates the network, without outbound access when `internal`, unless
	/// it exists (it is then left as it is).
	///
	/// # Errors
	/// Podman rejects the request.
	pub async fn create_network(&self, name: &str, internal: bool) -> Result<(), PodmanError> {
		match self
			.docker
			.create_network(NetworkCreateRequest {
				name: name.to_string(),
				internal: internal.then_some(true),
				..Default::default()
			})
			.await
		{
			Ok(_)
			| Err(bollard::errors::Error::DockerResponseServerError {
				status_code: 409, ..
			}) => Ok(()),
			Err(e) => Err(e.into()),
		}
	}

	/// Every network of the server, with the names of its containers.
	///
	/// # Errors
	/// Podman is unreachable.
	pub async fn list_networks(&self) -> Result<Vec<proto::NetworkInfo>, PodmanError> {
		let all = self
			.docker
			.list_networks(None::<bollard::query_parameters::ListNetworksOptions>)
			.await?;
		let mut out = Vec::new();
		for network in all {
			let Some(name) = network.name else { continue };
			// The list call does not carry the members; inspect for them.
			let members = self.inspect_network(&name).await?;
			out.push(proto::NetworkInfo {
				internal: network.internal.unwrap_or(false),
				driver: network.driver.unwrap_or_default(),
				containers: members.map(|m| m.containers).unwrap_or_default(),
				name,
			});
		}
		out.sort_by(|a, b| a.name.cmp(&b.name));
		Ok(out)
	}

	/// One network; `None` when it does not exist.
	///
	/// # Errors
	/// Podman is unreachable.
	pub async fn inspect_network(
		&self,
		name: &str,
	) -> Result<Option<proto::NetworkInfo>, PodmanError> {
		match self
			.docker
			.inspect_network(
				name,
				None::<bollard::query_parameters::InspectNetworkOptions>,
			)
			.await
		{
			Ok(n) => {
				let mut containers: Vec<String> = n
					.containers
					.unwrap_or_default()
					.into_values()
					.filter_map(|c| c.name)
					.collect();
				containers.sort();
				Ok(Some(proto::NetworkInfo {
					name: n.name.unwrap_or_else(|| name.to_string()),
					internal: n.internal.unwrap_or(false),
					driver: n.driver.unwrap_or_default(),
					containers,
				}))
			}
			Err(bollard::errors::Error::DockerResponseServerError {
				status_code: 404, ..
			}) => Ok(None),
			Err(e) => Err(e.into()),
		}
	}

	/// The names of every container on `network`, stopped and created ones too. Podman's
	/// network inspect lists only the running ones, yet removing the network is refused for all
	/// of them.
	///
	/// # Errors
	/// Podman is unreachable.
	pub async fn network_members(&self, network: &str) -> Result<Vec<String>, PodmanError> {
		let filters = HashMap::from([("network".to_string(), vec![network.to_string()])]);
		let all = self
			.docker
			.list_containers(Some(ListContainersOptions {
				all: true,
				filters: Some(filters),
				..Default::default()
			}))
			.await?;
		let mut names: Vec<String> = all
			.iter()
			.filter_map(summary_name)
			.map(str::to_owned)
			.collect();
		names.sort();
		Ok(names)
	}

	/// The IPv4 subnet of a network (`10.89.0.0/24`); `None` when it does not exist or has none.
	///
	/// # Errors
	/// Podman is unreachable.
	pub async fn network_subnet(&self, name: &str) -> Result<Option<String>, PodmanError> {
		match self
			.docker
			.inspect_network(
				name,
				None::<bollard::query_parameters::InspectNetworkOptions>,
			)
			.await
		{
			Ok(n) => Ok(n
				.ipam
				.and_then(|ipam| ipam.config)
				.into_iter()
				.flatten()
				.filter_map(|c| c.subnet)
				.find(|subnet| !subnet.contains(':'))),
			Err(bollard::errors::Error::DockerResponseServerError {
				status_code: 404, ..
			}) => Ok(None),
			Err(e) => Err(e.into()),
		}
	}

	/// Joins a running or stopped container to a network. Already being on it
	/// is fine.
	///
	/// # Errors
	/// Podman rejects the request.
	pub async fn connect_network(
		&self,
		network: &str,
		container: &str,
		aliases: &[String],
	) -> Result<(), PodmanError> {
		match self
			.docker
			.connect_network(
				network,
				NetworkConnectRequest {
					container: container.to_string(),
					endpoint_config: Some(EndpointSettings {
						aliases: (!aliases.is_empty()).then(|| aliases.to_vec()),
						..Default::default()
					}),
				},
			)
			.await
		{
			Ok(())
			| Err(bollard::errors::Error::DockerResponseServerError {
				status_code: 409, ..
			}) => Ok(()),
			Err(bollard::errors::Error::DockerResponseServerError { message, .. })
				if message.contains("already") =>
			{
				Ok(())
			}
			Err(e) => Err(e.into()),
		}
	}

	/// Takes a container off a network. Not being on it is fine.
	///
	/// # Errors
	/// Podman rejects the request.
	pub async fn disconnect_network(
		&self,
		network: &str,
		container: &str,
	) -> Result<(), PodmanError> {
		match self
			.docker
			.disconnect_network(
				network,
				bollard::models::NetworkDisconnectRequest {
					container: container.to_string(),
					force: Some(true),
				},
			)
			.await
		{
			Ok(()) => Ok(()),
			Err(bollard::errors::Error::DockerResponseServerError {
				status_code: 404 | 409 | 500,
				message,
			}) if message.contains("not connected")
				|| message.contains("no such")
				|| message.contains("not found")
				|| message.contains("No such") =>
			{
				Ok(())
			}
			Err(e) => Err(e.into()),
		}
	}

	/// Removes a network. Podman answers 409 while containers are on it and
	/// 404 when it does not exist; a missing one is fine here.
	///
	/// # Errors
	/// Podman rejects the request.
	pub async fn remove_network(&self, name: &str) -> Result<(), PodmanError> {
		match self.docker.remove_network(name).await {
			Ok(())
			| Err(bollard::errors::Error::DockerResponseServerError {
				status_code: 404, ..
			}) => Ok(()),
			Err(e) => Err(e.into()),
		}
	}

	/// Creates the volume unless it exists.
	///
	/// # Errors
	/// Podman rejects the request.
	pub async fn ensure_volume(&self, name: &str) -> Result<(), PodmanError> {
		match self.docker.inspect_volume(name).await {
			Ok(_) => Ok(()),
			Err(bollard::errors::Error::DockerResponseServerError {
				status_code: 404, ..
			}) => {
				self.docker
					.create_volume(VolumeCreateRequest {
						name: Some(name.to_string()),
						..Default::default()
					})
					.await?;
				Ok(())
			}
			Err(e) => Err(e.into()),
		}
	}

	/// Removes a volume. Podman answers 409 while a container uses it and 404
	/// when it does not exist; callers decide what those mean.
	///
	/// # Errors
	/// Podman rejects the request.
	pub async fn remove_volume(&self, name: &str) -> Result<(), PodmanError> {
		self.docker
			.remove_volume(name, None::<bollard::query_parameters::RemoveVolumeOptions>)
			.await?;
		Ok(())
	}

	/// Builds an image from the tar at `context_tar`, streamed from disk. Items
	/// are raw build output chunks; a build error ends the stream with `Err`.
	///
	/// # Errors
	/// The tar cannot be opened.
	pub async fn build_image(
		&self,
		tag: &str,
		dockerfile: &str,
		context_tar: &Path,
		build: &proto::BuildOptions,
	) -> Result<impl Stream<Item = Result<String, PodmanError>> + '_, PodmanError> {
		let file = tokio::fs::File::open(context_tar).await?;
		let body = bollard::body_try_stream(tokio_util::io::ReaderStream::new(file));
		let options = build_query(tag, dockerfile, build);
		Ok(self
			.docker
			.build_image(options, None, Some(body))
			.filter_map(|item| async move {
				match item {
					Ok(info) => match info.error_detail {
						Some(err) => Some(Err(PodmanError::Build(
							err.message
								.unwrap_or_else(|| "image build failed".to_string()),
						))),
						None => info.stream.map(Ok),
					},
					Err(e) => Some(Err(e.into())),
				}
			}))
	}

	/// The image as a tar archive (`podman save`), streamed as Podman produces it. The stream
	/// owns its connection, so it can outlive the caller; dropping it stops the export.
	pub fn export_image_owned(
		&self,
		reference: String,
	) -> impl Stream<Item = Result<bytes::Bytes, PodmanError>> + Send + 'static {
		let docker = self.docker.clone();
		let (tx, rx) = tokio::sync::mpsc::channel(4);
		tokio::spawn(async move {
			let mut chunks =
				std::pin::pin!(docker.export_image(&reference, None::<ExportImageOptions>));
			while let Some(chunk) = chunks.next().await {
				if tx.send(chunk.map_err(PodmanError::from)).await.is_err() {
					break;
				}
			}
		});
		stream::unfold(rx, |mut rx| async move {
			rx.recv().await.map(|item| (item, rx))
		})
	}

	/// Loads an image archive (`podman load`) from a stream of its bytes.
	///
	/// # Errors
	/// The archive is not an image, or the stream fails halfway.
	pub async fn import_image<S, E>(&self, archive: S) -> Result<(), PodmanError>
	where
		S: Stream<Item = Result<bytes::Bytes, E>> + Send + 'static,
		E: Into<Box<dyn std::error::Error + Send + Sync>> + 'static,
	{
		let mut loaded = std::pin::pin!(self.docker.import_image_stream(
			bollard::query_parameters::ImportImageOptions::default(),
			archive,
			None,
		));
		while let Some(item) = loaded.next().await {
			item?;
		}
		Ok(())
	}

	/// Every image, intermediate layers included.
	///
	/// # Errors
	/// Podman is unreachable.
	pub async fn all_images(&self) -> Result<Vec<ImageSummary>, PodmanError> {
		Ok(self
			.docker
			.list_images(Some(ListImagesOptions {
				all: true,
				..Default::default()
			}))
			.await?)
	}

	/// Pulls an image, streaming Podman's progress records.
	pub fn pull_image(
		&self,
		reference: &str,
	) -> impl Stream<Item = Result<CreateImageInfo, PodmanError>> + '_ {
		self.pull_image_as(reference, None)
	}

	/// [`Self::pull_image`] with registry credentials, for private images.
	pub fn pull_image_as(
		&self,
		reference: &str,
		auth: Option<&RegistryAuth>,
	) -> impl Stream<Item = Result<CreateImageInfo, PodmanError>> + '_ {
		let (from_image, tag) = split_reference(reference);
		let credentials = auth.map(|a| DockerCredentials {
			username: Some(a.username.clone()),
			password: Some(a.password.clone()),
			serveraddress: Some(
				a.server
					.clone()
					.unwrap_or_else(|| registry_host(reference).to_string()),
			),
			..Default::default()
		});
		self.docker
			.create_image(
				Some(CreateImageOptions {
					from_image: Some(from_image),
					tag,
					..Default::default()
				}),
				None,
				credentials,
			)
			.map(|item| item.map_err(PodmanError::from))
	}

	/// Inspects an image; `None` when it does not exist.
	///
	/// # Errors
	/// Podman is unreachable.
	pub async fn inspect_image(
		&self,
		reference: &str,
	) -> Result<Option<ImageInspect>, PodmanError> {
		match self
			.docker
			.inspect_image(reference, None::<InspectImageOptions>)
			.await
		{
			Ok(image) => Ok(Some(image)),
			Err(bollard::errors::Error::DockerResponseServerError {
				status_code: 404, ..
			}) => Ok(None),
			Err(e) => Err(e.into()),
		}
	}

	/// Images tagged `podkit-{service}:*`, newest first.
	///
	/// # Errors
	/// Podman is unreachable.
	pub async fn service_images(&self, service: &str) -> Result<Vec<ImageSummary>, PodmanError> {
		let prefix = format!("podkit-{service}:");
		let filters = HashMap::from([("reference".to_string(), vec![format!("{prefix}*")])]);
		let mut images: Vec<ImageSummary> = self
			.docker
			.list_images(Some(ListImagesOptions {
				filters: Some(filters),
				..Default::default()
			}))
			.await?
			.into_iter()
			.filter(|i| i.repo_tags.iter().any(|t| t.starts_with(&prefix)))
			.collect();
		images.sort_by_key(|i| std::cmp::Reverse(i.created));
		Ok(images)
	}

	/// Removes an image reference (tag or id); a missing image is fine.
	///
	/// # Errors
	/// Podman rejects the removal, e.g. because a container uses the image.
	pub async fn remove_image(&self, reference: &str) -> Result<(), PodmanError> {
		match self
			.docker
			.remove_image(reference, None::<RemoveImageOptions>, None)
			.await
		{
			Ok(_)
			| Err(bollard::errors::Error::DockerResponseServerError {
				status_code: 404, ..
			}) => Ok(()),
			Err(e) => Err(e.into()),
		}
	}

	/// Refuses a container whose image carries labels in a reserved namespace that the spec does
	/// not set itself; see [`crate::labels`]. Returns what the create call must name as the image:
	/// the id this inspect saw, so a tag that moves between the check and the create cannot swap
	/// in an image that was never checked. An image Podman does not have keeps its name, and the
	/// create call fails on it.
	pub(crate) async fn checked_image(&self, spec: &ContainerSpec) -> Result<String, PodmanError> {
		let Some(image) = self.inspect_image(&spec.image).await? else {
			return Ok(spec.image.clone());
		};
		let labels = image.config.and_then(|c| c.labels).unwrap_or_default();
		let egress = spec.egress.is_some().then_some("podkit.egress");
		let own: Vec<&str> = spec
			.labels
			.iter()
			.chain(&spec.options.labels)
			.map(|(k, _)| k.as_str())
			.chain(egress)
			.collect();
		let keys = crate::labels::unsafe_image_keys(labels.keys(), &own);
		if !keys.is_empty() {
			return Err(PodmanError::Invalid(crate::labels::refusal(
				&spec.image,
				&keys,
			)));
		}
		Ok(image.id.unwrap_or_else(|| spec.image.clone()))
	}

	/// Creates a container without starting it and returns its id.
	///
	/// # Errors
	/// Podman rejects the spec (name conflict, missing image, ...).
	#[allow(clippy::too_many_lines, reason = "one block per container setting")]
	pub async fn create_container(&self, spec: ContainerSpec) -> Result<String, PodmanError> {
		crate::aardvark::clear_stale(self).await;
		let exposed_ports = (!spec.published_ports.is_empty()).then(|| {
			spec.published_ports
				.iter()
				.map(|p| format!("{}/{}", p.container, p.protocol.as_str()))
				.collect::<Vec<_>>()
		});
		let port_bindings = (!spec.published_ports.is_empty()).then(|| {
			spec.published_ports
				.iter()
				.map(|p| {
					(
						format!("{}/{}", p.container, p.protocol.as_str()),
						Some(vec![PortBinding {
							host_ip: Some(
								p.host_ip.clone().unwrap_or_else(|| "0.0.0.0".to_string()),
							),
							host_port: Some(p.host.to_string()),
						}]),
					)
				})
				.collect()
		});
		let networking_config = (!spec.network.is_empty()).then(|| NetworkingConfig {
			endpoints_config: Some(HashMap::from([(
				spec.network.clone(),
				EndpointSettings {
					aliases: (!spec.aliases.is_empty()).then(|| spec.aliases.clone()),
					ipam_config: spec.ipv4.clone().map(|ip| EndpointIpamConfig {
						ipv4_address: Some(ip),
						..Default::default()
					}),
					..Default::default()
				},
			)])),
		});
		let image = self.checked_image(&spec).await?;
		check_limits(spec.memory_bytes, spec.cpu_cores).map_err(PodmanError::Build)?;
		let _admitted = crate::egress::admit(spec.egress.as_ref(), &spec.name)
			.await
			.map_err(PodmanError::Build)?;
		// podman only accepts whole nano-cpus, so truncation is exact enough.
		#[allow(clippy::cast_possible_truncation)]
		let nano_cpus = spec
			.cpu_cores
			.map(|cores| (cores * 1_000_000_000.0).ceil() as i64);

		let devices = spec
			.gpus
			.as_ref()
			.map(gpu_devices)
			.transpose()
			.map_err(PodmanError::Build)?;

		let o = &spec.options;
		let non_empty = |v: &[String]| (!v.is_empty()).then(|| v.to_vec());
		let response = self
			.docker
			.create_container(
				Some(CreateContainerOptions {
					name: Some(spec.name.clone()),
					..Default::default()
				}),
				ContainerCreateBody {
					image: Some(image),
					cmd: spec.command,
					entrypoint: spec.entrypoint,
					stop_timeout: spec.stop_timeout_s.map(i64::from),
					user: o.user.clone(),
					working_dir: o.working_dir.clone(),
					hostname: o.hostname.clone(),
					healthcheck: o.healthcheck.as_ref().map(health_config),
					env: (!spec.env.is_empty())
						.then(|| spec.env.iter().map(|(k, v)| format!("{k}={v}")).collect()),
					exposed_ports,
					labels: (!spec.labels.is_empty()
						|| !o.labels.is_empty()
						|| spec.egress.is_some())
					.then(|| {
						spec.labels
							.iter()
							.chain(&o.labels)
							.cloned()
							.chain(
								spec.egress
									.iter()
									.map(|_| ("podkit.egress".to_owned(), "limited".to_owned())),
							)
							.collect::<HashMap<_, _>>()
					}),
					networking_config,
					host_config: Some(HostConfig {
						devices,
						shm_size: spec.shm_bytes,
						privileged: spec.privileged.then_some(true),
						port_bindings,
						binds: (!spec.binds.is_empty()).then_some(spec.binds),
						memory: spec.memory_bytes,
						nano_cpus,
						network_mode: spec
							.network_of
							.map(|other| format!("container:{other}"))
							.or_else(|| spec.no_network.then(|| "none".to_string())),
						readonly_rootfs: o.read_only.then_some(true),
						init: o.init.then_some(true),
						tmpfs: (!o.tmpfs.is_empty() || !spec.tmpfs.is_empty()).then(|| {
							o.tmpfs
								.iter()
								.map(|path| (path.clone(), String::new()))
								.chain(
									spec.tmpfs
										.iter()
										.map(|(path, mb)| (path.clone(), format!("size={mb}m"))),
								)
								.collect()
						}),
						extra_hosts: non_empty(&o.extra_hosts),
						cap_add: non_empty(&o.cap_add),
						cap_drop: cap_drop(spec.egress.is_some(), &o.cap_drop),
						dns: non_empty(&o.dns),
						group_add: non_empty(&o.group_add),
						sysctls: Some(container_sysctls(&o.sysctls, spec.no_network))
							.filter(|s| !s.is_empty()),
						ulimits: (!o.ulimits.is_empty()).then(|| {
							o.ulimits
								.iter()
								.map(|u| ResourcesUlimits {
									name: Some(u.name.clone()),
									soft: Some(u.soft),
									hard: Some(u.hard),
								})
								.collect()
						}),
						oom_score_adj: own_oom_score_adj(),
						restart_policy: Some(RestartPolicy {
							name: Some(RestartPolicyNameEnum::NO),
							maximum_retry_count: None,
						}),
						log_config: Some(HostConfigLogConfig {
							typ: Some("k8s-file".to_string()),
							config: Some(HashMap::from([(
								"max-size".to_string(),
								"10m".to_string(),
							)])),
						}),
						..Default::default()
					}),
					..Default::default()
				},
			)
			.await?;
		for (network, aliases) in spec.extra_networks {
			let connected = self
				.docker
				.connect_network(
					&network,
					NetworkConnectRequest {
						container: response.id.clone(),
						endpoint_config: Some(EndpointSettings {
							aliases: (!aliases.is_empty()).then_some(aliases),
							..Default::default()
						}),
					},
				)
				.await;
			if let Err(e) = connected {
				// Do not leave a half-networked container behind.
				let _ = self.remove(&spec.name).await;
				return Err(e.into());
			}
		}
		Ok(response.id)
	}

	/// Starts a container by name or id.
	///
	/// # Errors
	/// Podman rejects the request.
	pub async fn start(&self, name: &str) -> Result<(), PodmanError> {
		match self
			.docker
			.start_container(name, None::<StartContainerOptions>)
			.await
		{
			// 304: it runs already.
			Ok(_)
			| Err(bollard::errors::Error::DockerResponseServerError {
				status_code: 304, ..
			}) => {}
			Err(e) => return Err(e.into()),
		}
		if let Err(message) = crate::egress::after_start(self, name).await {
			let _ = self.stop(name).await;
			return Err(PodmanError::Build(message));
		}
		Ok(())
	}

	/// Stops a container by name or id.
	///
	/// # Errors
	/// Podman rejects the request.
	pub async fn stop(&self, name: &str) -> Result<(), PodmanError> {
		self.docker
			.stop_container(name, None::<StopContainerOptions>)
			.await?;
		Ok(())
	}

	/// Stops a container, giving it `seconds` to end by itself before it is killed. One that
	/// is already stopped or gone is fine.
	///
	/// # Errors
	/// Podman rejects the request.
	pub async fn stop_within(&self, name: &str, seconds: i32) -> Result<(), PodmanError> {
		let options = StopContainerOptions {
			t: Some(seconds),
			..StopContainerOptions::default()
		};
		match self.docker.stop_container(name, Some(options)).await {
			Ok(_)
			| Err(bollard::errors::Error::DockerResponseServerError {
				status_code: 304 | 404,
				..
			}) => Ok(()),
			Err(e) => Err(e.into()),
		}
	}

	/// Whether a volume of this name exists.
	///
	/// # Errors
	/// Podman rejects the request.
	pub async fn volume_exists(&self, name: &str) -> Result<bool, PodmanError> {
		match self.docker.inspect_volume(name).await {
			Ok(_) => Ok(true),
			Err(bollard::errors::Error::DockerResponseServerError {
				status_code: 404, ..
			}) => Ok(false),
			Err(e) => Err(e.into()),
		}
	}

	/// Force-removes a container; a missing one is fine. Removals of containers that share a
	/// network run one at a time (see [`crate::aardvark`]).
	///
	/// # Errors
	/// Podman rejects the removal.
	pub async fn remove(&self, name: &str) -> Result<(), PodmanError> {
		let networks = match self.inspect(name).await {
			Ok(Some(info)) => info
				.network_settings
				.and_then(|n| n.networks)
				.map(|n| n.into_keys().collect())
				.unwrap_or_default(),
			_ => Vec::<String>::new(),
		};
		let _held = crate::aardvark::hold(networks).await;
		match self
			.docker
			.remove_container(
				name,
				Some(RemoveContainerOptions {
					v: true,
					force: true,
					link: false,
				}),
			)
			.await
		{
			Ok(())
			| Err(bollard::errors::Error::DockerResponseServerError {
				status_code: 404, ..
			}) => {
				crate::egress::forget(name).await;
				Ok(())
			}
			Err(e) => Err(e.into()),
		}
	}

	/// One resource-usage sample of a container; `None` when it is gone or
	/// not running.
	///
	/// # Errors
	/// Podman is unreachable.
	pub async fn stats_once(
		&self,
		id: &str,
	) -> Result<Option<bollard::models::ContainerStatsResponse>, PodmanError> {
		let options = bollard::query_parameters::StatsOptionsBuilder::default()
			.stream(false)
			.one_shot(true)
			.build();
		match self.docker.stats(id, Some(options)).next().await {
			Some(Ok(stats)) => Ok(Some(stats)),
			Some(Err(bollard::errors::Error::DockerResponseServerError {
				status_code: 404 | 409,
				..
			}))
			| None => Ok(None),
			Some(Err(e)) => Err(e.into()),
		}
	}

	/// Inspects a container; `None` when it does not exist.
	///
	/// # Errors
	/// Podman is unreachable.
	pub async fn inspect(
		&self,
		name: &str,
	) -> Result<Option<ContainerInspectResponse>, PodmanError> {
		match self
			.docker
			.inspect_container(name, None::<InspectContainerOptions>)
			.await
		{
			Ok(info) => Ok(Some(info)),
			Err(bollard::errors::Error::DockerResponseServerError {
				status_code: 404, ..
			}) => Ok(None),
			Err(e) => Err(e.into()),
		}
	}

	/// All containers (any state) whose name starts with `prefix`.
	///
	/// # Errors
	/// Podman is unreachable.
	pub async fn list(&self, prefix: &str) -> Result<Vec<ContainerSummary>, PodmanError> {
		let filters = HashMap::from([("name".to_string(), vec![prefix.to_string()])]);
		let all = self
			.docker
			.list_containers(Some(ListContainersOptions {
				all: true,
				filters: Some(filters),
				..Default::default()
			}))
			.await?;
		Ok(all
			.into_iter()
			.filter(|c| summary_name(c).is_some_and(|n| n.starts_with(prefix)))
			.collect())
	}

	/// Running containers carrying the label `key=value`.
	///
	/// # Errors
	/// Podman is unreachable.
	pub async fn labeled_containers(
		&self,
		label: &str,
	) -> Result<Vec<ContainerSummary>, PodmanError> {
		let filters = HashMap::from([("label".to_string(), vec![label.to_string()])]);
		Ok(self
			.docker
			.list_containers(Some(ListContainersOptions {
				all: false,
				filters: Some(filters),
				..Default::default()
			}))
			.await?)
	}

	/// Containers in any state carrying every one of `labels` (`key` or `key=value`).
	///
	/// # Errors
	/// Podman is unreachable.
	pub async fn containers_with_labels(
		&self,
		labels: &[String],
	) -> Result<Vec<ContainerSummary>, PodmanError> {
		let filters = HashMap::from([("label".to_string(), labels.to_vec())]);
		Ok(self
			.docker
			.list_containers(Some(ListContainersOptions {
				all: true,
				filters: Some(filters),
				..Default::default()
			}))
			.await?)
	}

	/// Containers named `podkit-{service}-{instance_id}`, or `…-r{n}` for the replicas after
	/// the first.
	///
	/// # Errors
	/// Podman is unreachable.
	pub async fn service_containers(
		&self,
		service: &str,
	) -> Result<Vec<ContainerSummary>, PodmanError> {
		let prefix = format!("podkit-{service}-");
		Ok(self
			.list(&prefix)
			.await?
			.into_iter()
			.filter(|c| {
				summary_name(c).is_some_and(|n| crate::replicas::is_instance(&n[prefix.len()..]))
			})
			.collect())
	}

	/// Container logs. `tail: None` returns everything.
	pub fn logs(
		&self,
		name: &str,
		tail: Option<u32>,
		follow: bool,
	) -> impl Stream<Item = Result<LogOutput, PodmanError>> + '_ {
		self.docker
			.logs(
				name,
				Some(LogsOptions {
					follow,
					stdout: true,
					stderr: true,
					tail: tail.map_or_else(|| "all".to_string(), |n| n.to_string()),
					..Default::default()
				}),
			)
			.map(|item| item.map_err(PodmanError::from))
	}

	/// Container logs with Podman's own timestamp in front of every line, from `since` (unix
	/// seconds; 0 for the beginning) on, following new output when `follow`. The stream ends
	/// when the container stops, or at the end of what is stored when not following.
	pub fn logs_stamped(
		&self,
		name: &str,
		since: i64,
		follow: bool,
	) -> impl Stream<Item = Result<LogOutput, PodmanError>> + '_ {
		self.docker
			.logs(
				name,
				Some(LogsOptions {
					follow,
					stdout: true,
					stderr: true,
					timestamps: true,
					since: i32::try_from(since).unwrap_or(i32::MAX),
					tail: "all".to_string(),
					..Default::default()
				}),
			)
			.map(|item| item.map_err(PodmanError::from))
	}

	/// Starts `cmd` in a running container and hands back its stdin and output, for a command
	/// that is talked to for as long as it runs.
	///
	/// # Errors
	/// Podman is unreachable or refuses the exec.
	pub async fn exec_duplex(
		&self,
		container: &str,
		cmd: &[&str],
	) -> Result<bollard::exec::StartExecResults, PodmanError> {
		let created = self
			.docker
			.create_exec(
				container,
				bollard::exec::CreateExecOptions::<String> {
					attach_stdin: Some(true),
					attach_stdout: Some(true),
					cmd: Some(cmd.iter().map(|c| (*c).to_owned()).collect()),
					..Default::default()
				},
			)
			.await?;
		Ok(self.docker.start_exec(&created.id, None).await?)
	}

	/// Runs `cmd` in a running container and returns its exit status and stdout. Stderr is
	/// dropped. Nothing is written to the command's stdin.
	///
	/// # Errors
	/// Podman is unreachable or refuses the exec (no such container, not running), or the
	/// command writes more than [`EXEC_OUTPUT_MAX`] bytes to stdout.
	pub async fn exec_output(
		&self,
		container: &str,
		cmd: &[&str],
	) -> Result<(i64, String), PodmanError> {
		let created = self
			.docker
			.create_exec(
				container,
				bollard::exec::CreateExecOptions::<String> {
					attach_stdout: Some(true),
					attach_stderr: Some(true),
					cmd: Some(cmd.iter().map(|c| (*c).to_owned()).collect()),
					..Default::default()
				},
			)
			.await?;
		let stdout = match self.docker.start_exec(&created.id, None).await? {
			bollard::exec::StartExecResults::Attached { output, .. } => {
				collect_stdout(output).await?
			}
			bollard::exec::StartExecResults::Detached => Vec::new(),
		};
		// Podman can report the exec as still running for a moment after its output closed.
		for _ in 0..20 {
			let info = self.docker.inspect_exec(&created.id).await?;
			if info.running != Some(true) {
				return Ok((
					info.exit_code.unwrap_or(-1),
					String::from_utf8_lossy(&stdout).into_owned(),
				));
			}
			tokio::time::sleep(std::time::Duration::from_millis(50)).await;
		}
		Ok((-1, String::from_utf8_lossy(&stdout).into_owned()))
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

/// The kernel setting below which a port needs privileges.
const UNPRIVILEGED_PORT_START: &str = "net.ipv4.ip_unprivileged_port_start";

/// The sysctls a container is created with: the spec's own, plus the unprivileged port floor
/// at 0 unless the spec sets it. Docker lowers that floor in every container, so images
/// built for it run a non-root server on port 80 or 443; rootless podman leaves it at the
/// host's 1024, where those images fail to start (`Permission denied` binding the port). The
/// setting is per network namespace and stops nothing else, so it cannot reach the host. A
/// container without a network has no ports to bind.
pub(crate) fn container_sysctls(
	requested: &[(String, String)],
	no_network: bool,
) -> HashMap<String, String> {
	let mut sysctls: HashMap<String, String> = requested.iter().cloned().collect();
	if !no_network {
		sysctls
			.entry(UNPRIVILEGED_PORT_START.to_string())
			.or_insert_with(|| "0".to_string());
	}
	sysctls
}

/// Docker's `HealthConfig`: durations are nanoseconds.
fn health_config(check: &proto::Healthcheck) -> HealthConfig {
	let ns = |ms: u64| i64::try_from(ms.saturating_mul(1_000_000)).unwrap_or(i64::MAX);
	HealthConfig {
		test: Some(check.test.clone()),
		interval: check.interval_ms.map(ns),
		timeout: check.timeout_ms.map(ns),
		retries: check.retries.map(i64::from),
		start_period: check.start_period_ms.map(ns),
		start_interval: None,
	}
}

/// The health verdict in an inspect response; `None` without a health check.
#[must_use]
pub fn health_of(info: &ContainerInspectResponse) -> Option<proto::HealthStatus> {
	use bollard::models::HealthStatusEnum as Status;
	match info.state.as_ref()?.health.as_ref()?.status? {
		Status::STARTING => Some(proto::HealthStatus::Starting),
		Status::HEALTHY => Some(proto::HealthStatus::Healthy),
		Status::UNHEALTHY => Some(proto::HealthStatus::Unhealthy),
		Status::EMPTY | Status::NONE => None,
	}
}

/// The container name of a listing entry, without Docker's leading `/`.
#[must_use]
pub fn summary_name(summary: &ContainerSummary) -> Option<&str> {
	summary
		.names
		.as_ref()?
		.first()
		.map(|n| n.trim_start_matches('/'))
}

/// The registry host of an image reference: the first path segment when it
/// looks like a host (has a `.` or `:`, or is `localhost`), else Docker Hub.
fn registry_host(reference: &str) -> &str {
	match reference.split_once('/') {
		Some((first, _)) if first.contains('.') || first.contains(':') || first == "localhost" => {
			first
		}
		_ => "docker.io",
	}
}

/// Splits `registry:5000/img:tag` into `(image, Some(tag))`. Digest
/// references and untagged names keep the whole string; untagged names pull `latest`.
fn split_reference(reference: &str) -> (String, Option<String>) {
	if reference.contains('@') {
		return (reference.to_string(), None);
	}
	match reference.rsplit_once(':') {
		Some((image, tag)) if !tag.contains('/') => (image.to_string(), Some(tag.to_string())),
		_ => (reference.to_string(), Some("latest".to_string())),
	}
}

/// The agent's own `oom_score_adj`, or `None` when unreadable.
///
/// Podman's Docker-compatible create writes `oomScoreAdj: 0` into every container's spec
/// when none is given. Its healthcheck timer runs under the systemd user manager, whose
/// services start higher (200 here), so the check's exec tries to lower the score to 0 and
/// crun fails with `write to /proc/self/oom_score_adj: permission denied`. An agent that
/// runs as a user service inherits the timer's value, so passing it on avoids the write.
// shortcut: remove once the oldest podman we support has podman-container-tools/podman#30243 (#30245).
pub(crate) fn own_oom_score_adj() -> Option<i64> {
	std::fs::read_to_string("/proc/self/oom_score_adj")
		.ok()?
		.trim()
		.parse()
		.ok()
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

/// The most of a command's stdout [`Podman::exec_output`] keeps: what runs in a container
/// decides how much it writes, and the agent's memory is every team's.
pub const EXEC_OUTPUT_MAX: usize = 16 << 20;

async fn collect_stdout(
	output: impl Stream<Item = Result<LogOutput, bollard::errors::Error>>,
) -> Result<Vec<u8>, PodmanError> {
	let mut output = std::pin::pin!(output);
	let mut stdout = Vec::new();
	while let Some(item) = output.next().await {
		if let LogOutput::StdOut { message } | LogOutput::Console { message } = item? {
			if message.len() > EXEC_OUTPUT_MAX - stdout.len() {
				return Err(PodmanError::Invalid(format!(
					"the command wrote more than {} MB",
					EXEC_OUTPUT_MAX >> 20
				)));
			}
			stdout.extend_from_slice(&message);
		}
	}
	Ok(stdout)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[tokio::test]
	async fn an_endless_output_without_a_newline_is_refused_at_the_cap() {
		let chunk = bytes::Bytes::from(vec![b'x'; 64 << 10]);
		let endless = stream::repeat_with(move || {
			Ok(LogOutput::StdOut {
				message: chunk.clone(),
			})
		});
		let refused = collect_stdout(endless).await.unwrap_err();
		assert_eq!(refused.to_string(), "the command wrote more than 16 MB");
	}

	#[test]
	fn a_limited_container_drops_the_capabilities_that_change_its_address() {
		assert_eq!(cap_drop(false, &[]), None);
		assert_eq!(
			cap_drop(false, &["MKNOD".to_owned()]),
			Some(vec!["MKNOD".to_owned()])
		);
		assert_eq!(
			cap_drop(true, &["NET_RAW".to_owned()]),
			Some(vec!["NET_RAW".to_owned(), "NET_ADMIN".to_owned()])
		);
	}

	#[test]
	fn a_zero_negative_or_non_finite_limit_is_an_error_and_none_is_fine() {
		assert!(check_limits(None, None).is_ok());
		assert!(check_limits(Some(1 << 20), Some(0.5)).is_ok());
		assert!(check_limits(None, Some(0.01)).is_ok());
		assert!(check_limits(None, Some(f64::from(0.01_f32))).is_ok());
		assert!(check_limits(None, Some(65_536.0)).is_ok());
		for (memory, cpu) in [
			(Some(0), None),
			(Some(-1), None),
			(None, Some(0.0)),
			(None, Some(-1.0)),
			(None, Some(1e-30)),
			(None, Some(1e-6)),
			(None, Some(0.0004)),
			(None, Some(0.0009)),
			(None, Some(0.001)),
			(None, Some(0.0099)),
			(None, Some(70_000.0)),
			(None, Some(f64::NAN)),
			(None, Some(f64::INFINITY)),
		] {
			assert!(check_limits(memory, cpu).is_err(), "{memory:?} {cpu:?}");
		}
	}

	fn paths(request: &GpuRequest) -> Result<Vec<String>, String> {
		gpu_devices(request).map(|d| d.into_iter().map(|m| m.path_on_host.unwrap()).collect())
	}

	fn req(vendor: GpuVendor, devices: GpuDevices) -> GpuRequest {
		GpuRequest { vendor, devices }
	}

	#[test]
	fn gpu_nvidia_maps_to_cdi_names() {
		assert_eq!(
			paths(&req(GpuVendor::Nvidia, GpuDevices::All)).unwrap(),
			["nvidia.com/gpu=all"]
		);
		assert_eq!(
			paths(&req(GpuVendor::Nvidia, GpuDevices::Count(2))).unwrap(),
			["nvidia.com/gpu=0", "nvidia.com/gpu=1"]
		);
		assert_eq!(
			paths(&req(
				GpuVendor::Nvidia,
				GpuDevices::Ids(vec!["1".into(), "GPU-abc-123".into()])
			))
			.unwrap(),
			["nvidia.com/gpu=1", "nvidia.com/gpu=GPU-abc-123"]
		);
	}

	#[test]
	fn container_sysctls_lower_the_unprivileged_port_floor_unless_told_otherwise() {
		let key = "net.ipv4.ip_unprivileged_port_start";
		assert_eq!(
			container_sysctls(&[], false),
			HashMap::from([(key.to_string(), "0".to_string())])
		);
		let own = [(key.to_string(), "1024".to_string())];
		assert_eq!(
			container_sysctls(&own, false),
			HashMap::from([(key.to_string(), "1024".to_string())]),
			"a value the spec sets wins"
		);
		let other = [("net.core.somaxconn".to_string(), "1024".to_string())];
		assert_eq!(
			container_sysctls(&other, false),
			HashMap::from([
				("net.core.somaxconn".to_string(), "1024".to_string()),
				(key.to_string(), "0".to_string()),
			])
		);
		assert!(
			!container_sysctls(&other, true).contains_key(key),
			"a container with no network keeps the host's floor"
		);
	}

	#[test]
	fn gpu_amd_maps_to_kfd_and_dri() {
		assert_eq!(
			paths(&req(GpuVendor::Amd, GpuDevices::All)).unwrap(),
			["/dev/kfd", "/dev/dri"]
		);
		assert_eq!(
			paths(&req(
				GpuVendor::Amd,
				GpuDevices::Ids(vec!["renderD128".into()])
			))
			.unwrap(),
			["/dev/kfd", "/dev/dri/renderD128"]
		);
		assert!(paths(&req(GpuVendor::Amd, GpuDevices::Count(1))).is_err());
	}

	#[test]
	fn gpu_rejects_empty_and_hostile_requests() {
		assert!(paths(&req(GpuVendor::Nvidia, GpuDevices::Count(0))).is_err());
		assert!(paths(&req(GpuVendor::Nvidia, GpuDevices::Ids(vec![]))).is_err());
		for bad in ["", "../x", "a=b", "0 /dev/mem"] {
			for vendor in [GpuVendor::Nvidia, GpuVendor::Amd] {
				assert!(
					paths(&req(vendor, GpuDevices::Ids(vec![bad.into()]))).is_err(),
					"{bad:?}"
				);
			}
		}
	}

	#[test]
	fn registry_host_cases() {
		for (input, host) in [
			("alpine:3", "docker.io"),
			("traefik/whoami", "docker.io"),
			("ghcr.io/me/app:1", "ghcr.io"),
			("localhost:5000/app", "localhost:5000"),
			("localhost/app", "localhost"),
		] {
			assert_eq!(registry_host(input), host, "{input}");
		}
	}

	#[test]
	fn stack_health_checks_are_sent_in_nanoseconds() {
		let config = health_config(&proto::Healthcheck {
			test: vec!["CMD-SHELL".into(), "true".into()],
			interval_ms: Some(2_000),
			timeout_ms: Some(500),
			retries: Some(4),
			start_period_ms: None,
		});
		assert_eq!(config.test, Some(vec!["CMD-SHELL".into(), "true".into()]));
		assert_eq!(config.interval, Some(2_000_000_000));
		assert_eq!(config.timeout, Some(500_000_000));
		assert_eq!(config.retries, Some(4));
		assert_eq!(config.start_period, None);
	}

	#[test]
	fn stack_health_status_comes_from_the_inspect_state() {
		use bollard::models::{ContainerState, Health, HealthStatusEnum};
		let inspect = |health: Option<HealthStatusEnum>| ContainerInspectResponse {
			state: Some(ContainerState {
				health: health.map(|status| Health {
					status: Some(status),
					..Default::default()
				}),
				..Default::default()
			}),
			..Default::default()
		};
		assert_eq!(health_of(&inspect(None)), None, "no health check");
		assert_eq!(health_of(&inspect(Some(HealthStatusEnum::NONE))), None);
		assert_eq!(
			health_of(&inspect(Some(HealthStatusEnum::STARTING))),
			Some(proto::HealthStatus::Starting)
		);
		assert_eq!(
			health_of(&inspect(Some(HealthStatusEnum::HEALTHY))),
			Some(proto::HealthStatus::Healthy)
		);
		assert_eq!(
			health_of(&inspect(Some(HealthStatusEnum::UNHEALTHY))),
			Some(proto::HealthStatus::Unhealthy)
		);
		assert_eq!(health_of(&ContainerInspectResponse::default()), None);
	}

	#[test]
	fn split_reference_cases() {
		let cases = [
			("alpine:3.21", ("alpine", Some("3.21"))),
			("alpine", ("alpine", Some("latest"))),
			("localhost:5000/app", ("localhost:5000/app", Some("latest"))),
			("localhost:5000/app:v1", ("localhost:5000/app", Some("v1"))),
			(
				"docker.io/library/alpine@sha256:abc",
				("docker.io/library/alpine@sha256:abc", None),
			),
		];
		for (input, (image, tag)) in cases {
			assert_eq!(
				split_reference(input),
				(image.to_string(), tag.map(str::to_string)),
				"{input}"
			);
		}
	}

	#[test]
	fn rootless_is_read_from_the_security_options() {
		let opts = |o: &[&str]| o.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
		assert!(lists_rootless(&opts(&[
			"name=seccomp,profile=default",
			"name=rootless"
		])));
		assert!(lists_rootless(&opts(&["name=seccomp,name=rootless"])));
		assert!(!lists_rootless(&opts(&[
			"name=seccomp,profile=default",
			"name=selinux"
		])));
		assert!(!lists_rootless(&[]));
	}
}
