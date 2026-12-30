use super::{Deserialize, Egress, Ingress, Routing, Serialize, Source};

/// How long one `PUT /v1/lease` keeps the named services running on the agent's own clock.
/// The control plane renews it every sweep (30 s) and reschedules only after this and a margin
/// have passed since the last renewal it saw answered.
pub const LEASE_TTL_S: u32 = 120;

/// Service-name prefix of the Tailscale sidecars podkit runs next to an application.
pub const TAILSCALE_SERVICE_PREFIX: &str = "ts-";

/// The least CPU a container limit may name, in cores: one hundredth. The kernel needs a CFS
/// quota of at least 1 ms per 100 ms, so a smaller limit is accepted by Podman but the
/// container then fails to start with `crun: write to cpu.max: Invalid argument`.
pub const MIN_CPU_CORES: f64 = 0.01;

/// Whether `cores` reaches [`MIN_CPU_CORES`]. A limit kept as a 32-bit float reads back a hair
/// under what was typed (0.01 comes back as 0.009999999776), so both sides are compared as the
/// float it is kept as. NaN reaches nothing.
#[must_use]
#[allow(
	clippy::cast_possible_truncation,
	reason = "compared at the width it is stored at"
)]
pub fn cpu_meets_floor(cores: f64) -> bool {
	cores as f32 >= MIN_CPU_CORES as f32
}

/// The most CPU a container limit may name, in cores.
pub const MAX_CPU_CORES: f64 = 65_536.0;

/// The podkit resource a container belongs to, from its `podkit.service` label.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceRef {
	/// `application`, `database`, `model` or `stack`.
	pub kind: String,
	/// The resource's id.
	pub id: i64,
	/// The compose service, for a stack.
	pub service: Option<String>,
}

/// `POST /v1/deploy` body.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeploySpec {
	/// `app-{application_id}` or `db-{database_id}`.
	pub service: String,
	/// Container name suffix: deployment id for apps, job id for databases.
	pub instance_id: i64,
	/// Where the image comes from.
	pub source: Source,
	/// Container environment.
	pub env: Vec<(String, String)>,
	/// Overrides the image command.
	pub command: Option<Vec<String>>,
	/// Port Traefik routes to.
	pub container_port: Option<u16>,
	/// Traefik routing; `None` keeps the container off the ingress.
	pub routing: Option<Routing>,
	/// Extra DNS names on the `podkit` network.
	pub network_aliases: Vec<String>,
	/// Named volumes to mount.
	pub volumes: Vec<VolumeMount>,
	/// Ports published on the host.
	pub published_ports: Vec<PublishedPort>,
	/// Memory limit in bytes.
	pub memory_bytes: Option<i64>,
	/// CPU limit in cores.
	pub cpu_cores: Option<f64>,
	/// How the new container replaces old ones.
	pub strategy: Strategy,
	/// Traefik settings for the server.
	pub ingress: Ingress,
	/// GPUs to hand to the container; `None` for none. Absent in older payloads.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub gpus: Option<GpuRequest>,
	/// Replaces the image entrypoint. Absent in older payloads.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub entrypoint: Option<Vec<String>>,
	/// Size of `/dev/shm` in bytes; `None` keeps the runtime default.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub shm_bytes: Option<i64>,
	/// Seconds between SIGTERM and SIGKILL when the container is stopped.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub stop_timeout_s: Option<u32>,
	/// Extra networks to join, created when missing: the per-stack networks of
	/// compose stacks. Absent in older payloads.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub networks: Vec<String>,
	/// Container settings only compose stacks use. Absent in older payloads.
	#[serde(default, skip_serializing_if = "ContainerOptions::is_default")]
	pub options: ContainerOptions,
	/// The environment and user networks the container joins, the first one
	/// being where it lives and where Traefik reaches it. Empty (older
	/// payloads) keeps the container on the shared `podkit` network.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub attach: Vec<NetworkAttach>,
	/// Gates the swap on the new container being healthy. `None` keeps the plain
	/// "stays running" check. Absent in older payloads.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub health: Option<HealthGate>,
	/// Several copies of the container behind one route. `None` is a single container.
	/// Absent in older payloads.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub replicas: Option<Replicas>,
	/// The control plane checks the image's tag and redeploys when it moves (image
	/// auto-update); the container is labelled `podkit.autoupdate=registry` to say so.
	/// Absent in older payloads.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub auto_update: bool,
	/// Stop the container when podgate sees no request for a while and start it on the next
	/// one (`podgate.scale_to_zero.*`). Only podgate can hold a request while the container
	/// wakes. Absent in older payloads.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub sleep: Option<Sleep>,
	/// Roll the new revision out beside the old one and promote it only while it stays healthy
	/// (`podgate.canary`). Only podgate splits traffic by revision. Absent in older payloads.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub canary: Option<Canary>,
	/// Outbound limits of a limited team's container; `None` for any other team. Set by the
	/// control plane's quota guard. Absent in older payloads.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub egress: Option<Egress>,
	/// A command to run once in the new image before any new container starts. Gated on
	/// [`FEATURE_PREDEPLOY`]: an older agent would ignore it and deploy unmigrated. Absent in
	/// older payloads.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub predeploy: Option<PreDeploy>,
	/// A command, run as `sh -c` in the new container, that succeeds once the service answers. The
	/// agent reports the deploy as done only then, or after two minutes, with a line in the log: a
	/// database that recovers for longer is not a failed deploy. An older agent does not wait.
	/// Absent in older payloads.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub ready: Option<String>,
}

impl DeploySpec {
	/// One container with nothing optional set: no volume, no port, no domain, and no limit on
	/// memory or CPU. Set the rest with `DeploySpec { memory_bytes: …, ..DeploySpec::new(…) }`.
	#[must_use]
	pub fn new(
		service: impl Into<String>,
		instance_id: i64,
		source: Source,
		strategy: Strategy,
	) -> Self {
		Self {
			service: service.into(),
			instance_id,
			source,
			env: Vec::new(),
			command: None,
			container_port: None,
			routing: None,
			network_aliases: Vec::new(),
			volumes: Vec::new(),
			published_ports: Vec::new(),
			memory_bytes: None,
			cpu_cores: None,
			strategy,
			ingress: Ingress::default(),
			gpus: None,
			entrypoint: None,
			shm_bytes: None,
			stop_timeout_s: None,
			networks: Vec::new(),
			options: ContainerOptions::default(),
			attach: Vec::new(),
			health: None,
			replicas: None,
			auto_update: false,
			sleep: None,
			canary: None,
			egress: None,
			predeploy: None,
			ready: None,
		}
	}
}

/// The one-off command of [`DeploySpec::predeploy`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreDeploy {
	/// Run as `sh -c`.
	pub command: String,
	/// Seconds it may run before it is killed and the deploy fails.
	pub timeout_secs: u32,
}

/// How a canary rollout ramps up and when it is pulled back. The fields are podgate's own
/// (`podgate.canary`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Canary {
	/// Percent of new sessions the canary gets first, and what is added each interval, `1..=100`.
	pub step_percent: u32,
	/// Seconds between two judgments, at least `1`.
	pub interval_secs: u32,
	/// Pulled back when its `5xx` per thousand requests reach this, `1..=1000`.
	pub max_error_permille: u32,
}

/// When an idle application sleeps and how long a request waits for it to wake.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sleep {
	/// Seconds without a request after which the container is stopped.
	pub idle_secs: u32,
	/// Seconds a request waits for the container to start before it gets a `503`.
	pub wake_timeout_secs: u32,
}

/// How many copies of a service run, and how a deploy replaces them. The copies are
/// distinct containers (`podkit-{service}-{instance_id}`, then `-r2`, `-r3`, ...) with
/// identical Traefik labels, so Traefik balances over them round robin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Replicas {
	/// Containers to run, 1 to 10.
	pub count: u32,
	/// Containers a rolling update may start on top of the old ones at one time.
	pub max_surge: u32,
	/// Old containers a rolling update may take away before their replacements are healthy.
	/// Only used when `max_surge` is 0.
	pub max_unavailable: u32,
	/// Pin a client to one replica with a cookie.
	pub sticky: bool,
}

/// What makes a container healthy, and how long a deploy waits for it. The agent turns the
/// check into a Podman healthcheck, so Traefik (which skips containers that are not
/// `healthy`) sends no traffic to the new container before it passes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthGate {
	/// The check itself.
	pub check: HealthCheck,
	/// Time between checks, in milliseconds.
	pub interval_ms: u64,
	/// Time one check may take, in milliseconds.
	pub timeout_ms: u64,
	/// Consecutive failures after the start period that make the container unhealthy.
	pub retries: u32,
	/// Time after start during which failures do not count, in milliseconds.
	pub start_period_ms: u64,
	/// Seconds a deploy waits for the container to become healthy before it fails.
	pub gate_timeout_s: u32,
	/// Seconds the old container keeps running once the new one is healthy.
	pub drain_s: u32,
}

/// One health check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HealthCheck {
	/// `GET path` on the container's own port, from inside the container, and the status
	/// that counts as healthy. Needs nothing from the image: the agent binary does the request.
	Http {
		/// Path and query, starting with `/`.
		path: String,
		/// The status that means healthy.
		status: u16,
		/// The port the application listens on.
		port: u16,
	},
	/// A shell command run in the container; exit 0 is healthy.
	Command {
		/// The command line, run with `sh -c`.
		command: String,
	},
}

/// A stdio MCP server run behind `podkit-agent --mcp-bridge`: the agent binary is
/// mounted into the container and replaces its entrypoint, so the server answers
/// streamable HTTP on `port` at `path`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpBridge {
	/// Port the bridge listens on.
	pub port: u16,
	/// Path of the endpoint.
	pub path: String,
	/// The server's command line. Empty: the image's own entrypoint and command.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub command: Vec<String>,
}

/// A network a container joins, with the DNS aliases it has there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkAttach {
	/// Podman network name.
	pub name: String,
	/// DNS aliases on this network.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub aliases: Vec<String>,
	/// Created without outbound access when missing.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub internal: bool,
}

/// What the agent does when a supervised container exits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Restart {
	/// Restart it with backoff (the default for everything podkit runs).
	#[default]
	Always,
	/// Leave it stopped after it exits.
	Never,
}

/// Transport of a published port.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Protocol {
	/// TCP.
	#[default]
	Tcp,
	/// UDP.
	Udp,
}

impl Protocol {
	/// Serde's `skip_serializing_if` hands over a reference.
	#[allow(clippy::trivially_copy_pass_by_ref)]
	fn is_tcp(&self) -> bool {
		*self == Self::Tcp
	}

	/// `tcp` or `udp`, as Podman spells it in port keys.
	#[must_use]
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Tcp => "tcp",
			Self::Udp => "udp",
		}
	}
}

/// A container health check, in Docker's `Test` form.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Healthcheck {
	/// `["CMD", arg...]`, `["CMD-SHELL", "cmd"]` or `["NONE"]`.
	pub test: Vec<String>,
	/// Time between checks, in milliseconds.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub interval_ms: Option<u64>,
	/// Time a check may take, in milliseconds.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub timeout_ms: Option<u64>,
	/// Consecutive failures that make the container unhealthy.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub retries: Option<u32>,
	/// Time after start during which failures do not count, in milliseconds.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub start_period_ms: Option<u64>,
}

/// `ulimit` of a container.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ulimit {
	/// Limit name, e.g. `nofile`.
	pub name: String,
	/// Soft limit.
	pub soft: i64,
	/// Hard limit.
	pub hard: i64,
}

/// A file the agent writes on the host and mounts read-only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileMount {
	/// Absolute path in the container.
	pub path: String,
	/// File content.
	pub content: String,
}

/// Container settings beyond what apps, databases and models need. Every
/// field is optional on the wire.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerOptions {
	/// Run the container's stdio MCP server behind the agent's own bridge.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub mcp_bridge: Option<McpBridge>,
	/// Restart behaviour.
	#[serde(default, skip_serializing_if = "is_default")]
	pub restart: Restart,
	/// Skip the shared `podkit` network and live only on `networks`.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub isolated: bool,
	/// DNS aliases on each of `networks` (`network_aliases` are for `podkit`).
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub net_aliases: Vec<String>,
	/// Health check run by Podman.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub healthcheck: Option<Healthcheck>,
	/// `user[:group]` to run as.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub user: Option<String>,
	/// Working directory.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub working_dir: Option<String>,
	/// Container hostname.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub hostname: Option<String>,
	/// Read-only root filesystem.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub read_only: bool,
	/// Run an init process as PID 1.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub init: bool,
	/// tmpfs mount paths.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub tmpfs: Vec<String>,
	/// `host:ip` entries for `/etc/hosts`.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub extra_hosts: Vec<String>,
	/// Resource limits.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub ulimits: Vec<Ulimit>,
	/// Capabilities to add.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub cap_add: Vec<String>,
	/// Capabilities to drop.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub cap_drop: Vec<String>,
	/// Namespaced kernel parameters.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub sysctls: Vec<(String, String)>,
	/// DNS servers.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub dns: Vec<String>,
	/// Extra groups of the container user.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub group_add: Vec<String>,
	/// Extra container labels (never `traefik.*` or `podgate.*`).
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub labels: Vec<(String, String)>,
	/// Files written on the host and mounted read-only.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub files: Vec<FileMount>,
}

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
	*value == T::default()
}

impl ContainerOptions {
	fn is_default(&self) -> bool {
		*self == Self::default()
	}
}

/// GPUs a container asks for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuRequest {
	/// Whose GPUs.
	pub vendor: GpuVendor,
	/// Which of them.
	pub devices: GpuDevices,
}

/// GPU vendor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum GpuVendor {
	/// NVIDIA, through CDI (`nvidia.com/gpu=...`).
	Nvidia,
	/// AMD, through `/dev/kfd` and `/dev/dri`.
	Amd,
}

/// Which GPUs of a vendor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GpuDevices {
	/// Every GPU.
	All,
	/// The first `n` GPUs (NVIDIA only).
	Count(u32),
	/// Specific devices: indices or UUIDs for NVIDIA, render node names
	/// (`renderD128`) for AMD.
	Ids(Vec<String>),
}

/// Where the storage of a [`VolumeMount`] comes from.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum VolumeSource {
	/// The Podman volume [`VolumeMount::name`]. Absent in older payloads.
	#[default]
	Named,
	/// The folder `subpath` under `root`, a directory an administrator registered. The agent
	/// refuses one that reaches it through a symlink, or that another container could swap.
	HostPath {
		/// Absolute path on the server.
		root: String,
		/// Relative to `root`; empty for the root itself.
		subpath: String,
		/// Relabel for `SELinux` (`:z`).
		#[serde(default)]
		relabel: bool,
	},
	/// Memory that dies with the container.
	Tmpfs {
		/// Size cap in MiB.
		size_mb: u32,
	},
}

impl VolumeSource {
	/// Whether this is a plain Podman volume, which every agent can mount.
	#[must_use]
	pub fn is_named(&self) -> bool {
		*self == Self::Named
	}
}

/// A volume mount.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VolumeMount {
	/// Podman volume name. For another source a name no Podman volume can have, so that an
	/// agent which does not know the field refuses it instead of creating a volume.
	pub name: String,
	/// Absolute mount path in the container.
	pub path: String,
	/// Mount read-only. Absent in older payloads.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub read_only: bool,
	/// What is mounted there.
	#[serde(default, skip_serializing_if = "VolumeSource::is_named")]
	pub source: VolumeSource,
}

/// `POST /v1/volume-sources/probe`: whether the agent's user can read `root`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProbeSourceRequest {
	/// Absolute path on the server.
	pub root: String,
}

/// A host port mapping.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishedPort {
	/// Host port.
	pub host: u16,
	/// Container port.
	pub container: u16,
	/// TCP unless said otherwise. Absent in older payloads.
	#[serde(default, skip_serializing_if = "Protocol::is_tcp")]
	pub protocol: Protocol,
	/// Host address to bind; all addresses when absent.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub host_ip: Option<String>,
}

impl PublishedPort {
	/// A TCP port on every host address.
	#[must_use]
	pub fn tcp(host: u16, container: u16) -> Self {
		Self {
			host,
			container,
			protocol: Protocol::Tcp,
			host_ip: None,
		}
	}
}

/// Replacement strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Strategy {
	/// Start the new container, then retire the old ones.
	Rolling,
	/// Retire the old containers first (required with volumes).
	Recreate,
}
