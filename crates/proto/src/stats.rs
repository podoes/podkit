use super::{Deserialize, ResourceRef, Serialize};

/// `GET /v1/hardware` response: a snapshot of what the host offers.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Hardware {
	/// Processor.
	pub cpu: Cpu,
	/// RAM.
	pub memory: Memory,
	/// The Podman graph root and the agent data dir (one entry each, when they differ).
	pub disks: Vec<Disk>,
	/// Detected GPUs, NVIDIA first.
	pub gpus: Vec<Gpu>,
	/// CDI specs on the host.
	pub cdi: Cdi,
}

/// Processor.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Cpu {
	/// Model name as the kernel reports it.
	pub model: String,
	/// Logical CPUs.
	pub threads: u32,
}

/// RAM.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Memory {
	/// Total, in MB.
	pub total_mb: u64,
	/// Available without swapping, in MB.
	pub available_mb: u64,
}

/// Space on the filesystem holding `path`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Disk {
	/// Directory the figures are for.
	pub path: String,
	/// Free to unprivileged users, in MB.
	pub free_mb: u64,
	/// Total, in MB.
	pub total_mb: u64,
}

/// One GPU.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Gpu {
	/// `nvidia` or `amd`.
	pub vendor: String,
	/// Marketing name.
	pub name: String,
	/// Total VRAM, in MB.
	pub vram_mb: u64,
	/// `None` when the source cannot tell (AMD sysfs without `mem_info_vram_used`).
	pub vram_used_mb: Option<u64>,
}

/// Container Device Interface specs found on the host.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Cdi {
	/// True when `/etc/cdi` or `/var/run/cdi` hold at least one spec file.
	pub available: bool,
	/// The spec files' `kind`s, e.g. `nvidia.com/gpu`.
	pub devices: Vec<String>,
}

/// `GET /v1/stats` response: one live sample of the host and its containers.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Stats {
	/// The host as a whole.
	pub host: HostStats,
	/// Running containers that belong to a podkit resource.
	pub containers: Vec<ContainerStats>,
	/// Traefik's counters per routed service. Empty without ingress or metrics. Absent from
	/// agents older than the HTTP charts.
	#[serde(default)]
	pub http: Vec<HttpStats>,
	/// Disk used by the volumes of each resource.
	#[serde(default)]
	pub volumes: Vec<VolumeStats>,
	/// GPU memory held by the containers of each resource (NVIDIA only).
	#[serde(default)]
	pub vram: Vec<VramStats>,
}

/// Cumulative request counters of one routed service, read from Traefik's Prometheus
/// metrics. Counters only grow (until Traefik restarts), so the reader works with the
/// difference of two samples.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HttpStats {
	/// The resource behind the Traefik service (`app-7`, `stack-3-web`).
	pub resource: Option<ResourceRef>,
	/// Requests answered with a 2xx status.
	pub r2xx: f64,
	/// Requests answered with a 3xx status.
	pub r3xx: f64,
	/// Requests answered with a 4xx status.
	pub r4xx: f64,
	/// Requests answered with a 5xx status.
	pub r5xx: f64,
	/// Request body bytes received.
	pub bytes_in: f64,
	/// Response body bytes sent.
	pub bytes_out: f64,
	/// Cumulative latency histogram over all statuses, `le` ascending; `None` is `+Inf`.
	pub buckets: Vec<HistogramBucket>,
}

/// One cumulative bucket of a latency histogram.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct HistogramBucket {
	/// Upper bound in seconds; `None` is `+Inf`.
	pub le: Option<f64>,
	/// Observations at or under `le`.
	pub count: f64,
}

/// Bytes on disk used by the volumes of one resource.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeStats {
	/// The owner of the volumes.
	pub resource: ResourceRef,
	/// Bytes used.
	pub used: u64,
}

/// GPU memory in use by one resource.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VramStats {
	/// The owner of the processes.
	pub resource: ResourceRef,
	/// Bytes of VRAM.
	pub used: u64,
}

/// Host-wide figures. Sizes are bytes; `net_*` are counters since boot.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HostStats {
	/// CPU busy share since the previous sample, 0 to 100.
	pub cpu_percent: Option<f64>,
	/// Memory in use (total minus available).
	pub mem_used: u64,
	/// Physical memory.
	pub mem_total: u64,
	/// The filesystems holding the Podman storage and the agent data dir.
	pub disks: Vec<DiskStats>,
	/// Bytes received on the physical interfaces since boot.
	pub net_rx: u64,
	/// Bytes sent on the physical interfaces since boot.
	pub net_tx: u64,
	/// Utilisation of the busiest NVIDIA GPU, 0 to 100. `None` without `nvidia-smi`.
	pub gpu_util: Option<f64>,
	/// VRAM in use over all NVIDIA GPUs. `None` without `nvidia-smi`.
	pub vram_used: Option<u64>,
}

/// Space on the filesystem holding `path`, in bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskStats {
	/// Directory the figures are for.
	pub path: String,
	/// Bytes in use.
	pub used: u64,
	/// Bytes free to unprivileged users.
	pub free: u64,
	/// Size of the filesystem.
	pub total: u64,
}

/// One container's resource use.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContainerStats {
	/// Container name.
	pub name: String,
	/// What the container is part of.
	pub resource: ResourceRef,
	/// Share of the whole host's CPU, 0 to 100. `None` until a second sample exists.
	pub cpu_percent: Option<f64>,
	/// Memory without page cache, in bytes.
	pub mem_used: u64,
}
