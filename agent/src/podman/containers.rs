use super::{
	ContainerCreateBody, ContainerInspectResponse, ContainerSummary, CreateContainerOptions,
	DeviceMapping, EndpointIpamConfig, EndpointSettings, GpuDevices, GpuRequest, GpuVendor,
	HashMap, HealthConfig, HostConfig, HostConfigLogConfig, InspectContainerOptions,
	ListContainersOptions, NetworkConnectRequest, NetworkingConfig, Podman, PodmanError,
	PortBinding, RemoveContainerOptions, ResourcesUlimits, RestartPolicy, RestartPolicyNameEnum,
	StartContainerOptions, StopContainerOptions, StreamExt,
};
use proto::names;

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
pub(super) fn health_config(check: &proto::Healthcheck) -> HealthConfig {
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

impl Podman {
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
		let prefix = names::replica_prefix(service);
		Ok(self
			.list(&prefix)
			.await?
			.into_iter()
			.filter(|c| {
				summary_name(c).is_some_and(|n| crate::replicas::is_instance(&n[prefix.len()..]))
			})
			.collect())
	}
}
