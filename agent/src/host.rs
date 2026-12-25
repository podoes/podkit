//! Every container, image and volume of the host (`/v1/host/...`): listing, the inside of a
//! container podkit did not make, actions on it, and removing what nothing uses.
//!
//! What is podkit's is decided by [`crate::managed`]. Every operation on one container goes
//! through [`unmanaged`], which refuses those, whatever the caller asks.

use proto::names;
use std::collections::{HashMap, HashSet};
use std::os::unix::fs::MetadataExt as _;
use std::sync::Mutex;
use std::time::Duration;

use bollard::models::{
	ContainerInspectResponse, ContainerStateStatusEnum, ContainerSummary,
	ContainerSummaryStateEnum, ImageSummary, PortSummary, Volume,
};
use bollard::query_parameters::{
	ListContainersOptions, ListImagesOptions, ListVolumesOptions, RemoveContainerOptions,
	RestartContainerOptions, StartContainerOptions, StopContainerOptions,
};
use proto::ContainerState;
use proto::host::{
	HostAction, HostContainer, HostContainers, HostImage, HostInspect, HostMount, HostSecrets,
	HostVolume, Managed, PruneRequest, Pruned, Reclaimable, is_full_id,
};
use reqwest::Method;

use crate::Ctx;
use crate::managed::{self, Host};
use crate::podman::{Podman, PodmanError, summary_name};
use crate::stats::{self, CgroupCpu};

/// How long Podman has to measure the volumes; it walks every file.
const SIZE_TIMEOUT: Duration = Duration::from_secs(10);
const FIRST_SAMPLE_WAIT: Duration = Duration::from_millis(250);

static PREV_CPU: Mutex<Vec<(String, CgroupCpu)>> = Mutex::new(Vec::new());

/// Why the host view would not do something.
#[derive(Debug, thiserror::Error)]
pub enum HostError {
	/// A name or a short id where the full id is needed.
	#[error("a full 64-digit id is needed")]
	NotAnId,
	/// Nothing has that id.
	#[error("no such container")]
	NotFound,
	/// It is podkit's.
	#[error("podkit manages this container; act on it through its resource")]
	Managed,
	/// Podman failed.
	#[error(transparent)]
	Podman(#[from] PodmanError),
}

impl From<bollard::errors::Error> for HostError {
	fn from(e: bollard::errors::Error) -> Self {
		Self::Podman(e.into())
	}
}

/// What the agent knows about itself, for [`crate::managed`].
#[must_use]
pub fn host_of(ctx: &Ctx) -> Host {
	Host {
		own_id: std::fs::read_to_string("/run/.containerenv")
			.ok()
			.and_then(|c| managed::own_container(&c)),
		data_dir: ctx.data_dir.clone(),
	}
}

async fn all_containers(podman: &Podman) -> Result<Vec<ContainerSummary>, HostError> {
	Ok(podman
		.docker()
		.list_containers(Some(ListContainersOptions {
			all: true,
			..Default::default()
		}))
		.await?)
}

fn is_managed(host: &Host, c: &ContainerSummary) -> bool {
	host.container(
		c.id.as_deref().unwrap_or_default(),
		summary_name(c).unwrap_or_default(),
		c.image.as_deref().unwrap_or_default(),
		c.labels.as_ref(),
		c.mounts.as_deref().unwrap_or_default(),
	)
}

fn state_of(state: Option<ContainerSummaryStateEnum>) -> ContainerState {
	match state {
		Some(ContainerSummaryStateEnum::CREATED) => ContainerState::Created,
		Some(ContainerSummaryStateEnum::RUNNING) => ContainerState::Running,
		Some(ContainerSummaryStateEnum::PAUSED) => ContainerState::Paused,
		Some(ContainerSummaryStateEnum::RESTARTING) => ContainerState::Restarting,
		Some(ContainerSummaryStateEnum::EXITED) => ContainerState::Exited,
		Some(ContainerSummaryStateEnum::DEAD) => ContainerState::Dead,
		_ => ContainerState::Unknown,
	}
}

fn port(ip: Option<&str>, public: Option<&str>, private: &str) -> String {
	match public {
		Some(public) => {
			let ip = ip.filter(|ip| !ip.is_empty()).unwrap_or("0.0.0.0");
			format!("{ip}:{public}->{private}")
		}
		None => private.to_owned(),
	}
}

fn summary_ports(ports: &[PortSummary]) -> Vec<String> {
	let mut out: Vec<String> = ports
		.iter()
		.map(|p| {
			let proto = p.typ.map(|t| t.to_string()).filter(|t| !t.is_empty());
			let private = format!("{}/{}", p.private_port, proto.as_deref().unwrap_or("tcp"));
			let public = p.public_port.map(|n| n.to_string());
			port(p.ip.as_deref(), public.as_deref(), &private)
		})
		.collect();
	out.sort_unstable();
	out.dedup();
	out
}

/// The user whose Podman `socket` is, as a name, else as `uid N`.
fn socket_user(socket: &str) -> Option<String> {
	let path = socket.strip_prefix("unix://").unwrap_or(socket);
	let uid = std::fs::metadata(path).ok()?.uid();
	let passwd = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
	Some(
		passwd
			.lines()
			.find_map(|line| {
				let mut fields = line.split(':');
				let name = fields.next()?;
				(fields.nth(1)?.parse() == Ok(uid)).then(|| name.to_owned())
			})
			.unwrap_or_else(|| format!("uid {uid}")),
	)
}

/// [`stats::resource_of`], and the database behind a pooler and the application behind a
/// tailnet sidecar, so their team is known.
fn resource_of(service: &str) -> Option<proto::ResourceRef> {
	let belonging = [
		("pooler-", "database"),
		(proto::TAILSCALE_SERVICE_PREFIX, "application"),
	];
	belonging
		.into_iter()
		.find_map(|(prefix, kind)| {
			let id = service.strip_prefix(prefix)?;
			Some(proto::ResourceRef {
				kind: kind.to_owned(),
				id: id.strip_prefix("app-").unwrap_or(id).parse().ok()?,
				service: None,
			})
		})
		.or_else(|| stats::resource_of(service))
}

/// Every container of the host, with what runs ones use now.
///
/// # Errors
/// Podman is unreachable.
pub async fn list(podman: &Podman, host: &Host) -> Result<HostContainers, HostError> {
	let summaries = all_containers(podman).await?;
	let running: Vec<String> = summaries
		.iter()
		.filter(|c| c.state == Some(ContainerSummaryStateEnum::RUNNING))
		.filter_map(|c| c.id.clone())
		.collect();
	let mut sampled = stats::sample(podman, running.clone(), &PREV_CPU).await;
	if sampled.values().any(|(cpu, _)| cpu.is_none()) {
		tokio::time::sleep(FIRST_SAMPLE_WAIT).await;
		sampled = stats::sample(podman, running, &PREV_CPU).await;
	}
	let mut containers: Vec<HostContainer> = summaries
		.iter()
		.filter_map(|c| {
			let id = c.id.clone()?;
			let sample = sampled.get(&id);
			Some(HostContainer {
				name: summary_name(c)?.to_owned(),
				image: c.image.clone().unwrap_or_default(),
				state: state_of(c.state),
				ports: summary_ports(c.ports.as_deref().unwrap_or_default()),
				created: c.created.unwrap_or_default(),
				cpu_percent: sample.and_then(|s| s.0),
				mem_used: sample.map(|s| s.1),
				managed: is_managed(host, c).then(|| Managed {
					resource: c
						.labels
						.as_ref()
						.and_then(|l| l.get(names::SERVICE_LABEL))
						.and_then(|s| resource_of(s)),
				}),
				id,
			})
		})
		.collect();
	containers.sort_by(|a, b| a.name.cmp(&b.name));
	Ok(HostContainers {
		user: podman.socket().and_then(socket_user),
		rootless: podman.rootless().await.ok(),
		containers,
	})
}

/// The container `id` names, only if podkit did not make it. Read at the moment of the action,
/// so what was checked is what is acted on.
///
/// # Errors
/// [`HostError::NotAnId`], [`HostError::NotFound`], [`HostError::Managed`], or Podman.
pub async fn unmanaged(
	podman: &Podman,
	host: &Host,
	id: &str,
) -> Result<ContainerInspectResponse, HostError> {
	if !is_full_id(id) {
		return Err(HostError::NotAnId);
	}
	let info = podman.inspect(id).await?.ok_or(HostError::NotFound)?;
	// A container may be *named* like an id.
	if info.id.as_deref() != Some(id) {
		return Err(HostError::NotFound);
	}
	let config = info.config.as_ref();
	if host.container(
		id,
		info.name
			.as_deref()
			.unwrap_or_default()
			.trim_start_matches('/'),
		config.and_then(|c| c.image.as_deref()).unwrap_or_default(),
		config.and_then(|c| c.labels.as_ref()),
		info.mounts.as_deref().unwrap_or_default(),
	) {
		return Err(HostError::Managed);
	}
	Ok(info)
}

/// One container podkit did not make. `reveal` adds what can carry a secret.
///
/// # Errors
/// As [`unmanaged`].
pub async fn inspect(
	podman: &Podman,
	host: &Host,
	id: &str,
	reveal: bool,
) -> Result<HostInspect, HostError> {
	let info = unmanaged(podman, host, id).await?;
	let config = info.config.unwrap_or_default();
	let env = config.env.unwrap_or_default();
	let labels = config.labels.unwrap_or_default();
	let mut env_names: Vec<String> = env
		.iter()
		.map(|e| e.split_once('=').map_or(e.as_str(), |(k, _)| k).to_owned())
		.collect();
	env_names.sort_unstable();
	let mut label_names: Vec<String> = labels.keys().cloned().collect();
	label_names.sort_unstable();
	let state = info.state.unwrap_or_default();
	let network = info.network_settings.unwrap_or_default();
	let mut ports: Vec<String> = network
		.ports
		.unwrap_or_default()
		.into_iter()
		.flat_map(|(private, bindings)| match bindings {
			Some(bindings) if !bindings.is_empty() => bindings
				.into_iter()
				.map(|b| port(b.host_ip.as_deref(), b.host_port.as_deref(), &private))
				.collect(),
			_ => vec![private],
		})
		.collect();
	ports.sort_unstable();
	ports.dedup();
	let mut networks: Vec<String> = network.networks.unwrap_or_default().into_keys().collect();
	networks.sort_unstable();
	let secrets = reveal.then(|| {
		let mut labels: Vec<String> = labels.iter().map(|(k, v)| format!("{k}={v}")).collect();
		labels.sort_unstable();
		HostSecrets {
			env,
			entrypoint: config.entrypoint.unwrap_or_default(),
			command: config.cmd.unwrap_or_default(),
			healthcheck: config.healthcheck.and_then(|h| h.test).unwrap_or_default(),
			labels,
		}
	});
	Ok(HostInspect {
		id: id.to_owned(),
		name: info
			.name
			.unwrap_or_default()
			.trim_start_matches('/')
			.to_owned(),
		image: config.image.unwrap_or_default(),
		image_id: info.image.unwrap_or_default(),
		state: match state.status {
			Some(ContainerStateStatusEnum::CREATED) => ContainerState::Created,
			Some(ContainerStateStatusEnum::RUNNING) => ContainerState::Running,
			Some(ContainerStateStatusEnum::PAUSED) => ContainerState::Paused,
			Some(ContainerStateStatusEnum::RESTARTING) => ContainerState::Restarting,
			Some(ContainerStateStatusEnum::EXITED) => ContainerState::Exited,
			Some(ContainerStateStatusEnum::DEAD) => ContainerState::Dead,
			_ => ContainerState::Unknown,
		},
		exit_code: state.exit_code,
		restart_policy: info
			.host_config
			.and_then(|h| h.restart_policy)
			.and_then(|p| p.name)
			.map(|n| n.to_string())
			.unwrap_or_default(),
		ports,
		networks,
		mounts: info
			.mounts
			.unwrap_or_default()
			.into_iter()
			.map(|m| {
				let kind = m.typ.unwrap_or_default();
				HostMount {
					source: if kind == "volume" { m.name } else { m.source }.unwrap_or_default(),
					destination: m.destination.unwrap_or_default(),
					read_only: m.rw == Some(false),
					kind,
				}
			})
			.collect(),
		env_names,
		label_names,
		secrets,
	})
}

/// Podman answers 304 when a container already is as asked.
fn done<T>(result: Result<T, bollard::errors::Error>) -> Result<(), HostError> {
	match result {
		Ok(_)
		| Err(bollard::errors::Error::DockerResponseServerError {
			status_code: 304, ..
		}) => Ok(()),
		Err(e) => Err(e.into()),
	}
}

/// Starts, stops, restarts or removes a container podkit did not make, by its full id.
///
/// # Errors
/// As [`unmanaged`], or Podman refuses.
pub async fn act(
	podman: &Podman,
	host: &Host,
	id: &str,
	action: HostAction,
) -> Result<(), HostError> {
	let info = unmanaged(podman, host, id).await?;
	let docker = podman.docker();
	match action {
		HostAction::Start => done(
			docker
				.start_container(id, None::<StartContainerOptions>)
				.await,
		),
		HostAction::Stop => done(
			docker
				.stop_container(id, None::<StopContainerOptions>)
				.await,
		),
		HostAction::Restart => done(
			docker
				.restart_container(id, None::<RestartContainerOptions>)
				.await,
		),
		HostAction::Remove => {
			let networks: Vec<String> = info
				.network_settings
				.and_then(|n| n.networks)
				.map(|n| n.into_keys().collect())
				.unwrap_or_default();
			let _held = crate::aardvark::hold(networks).await;
			// No `v`: the volumes, anonymous ones too, stay until someone prunes them.
			done(
				docker
					.remove_container(
						id,
						Some(RemoveContainerOptions {
							force: true,
							v: false,
							link: false,
						}),
					)
					.await,
			)
		}
	}
}

fn bare(id: &str) -> &str {
	id.strip_prefix("sha256:").unwrap_or(id)
}

/// A reference written out in full, as Podman lists it.
fn normalized(reference: &str) -> String {
	let (first, rest) = reference.split_once('/').unwrap_or((reference, ""));
	let mut full = if rest.is_empty() {
		format!("docker.io/library/{reference}")
	} else if first.contains(['.', ':']) || first == "localhost" {
		reference.to_owned()
	} else {
		format!("docker.io/{reference}")
	};
	if !full.contains('@') && !full.rsplit('/').next().is_some_and(|l| l.contains(':')) {
		full.push_str(":latest");
	}
	full
}

/// What the control plane may still deploy from: by tag, or by the digest or id a reference
/// carries.
struct Keep {
	refs: HashSet<String>,
	digests: HashSet<String>,
}

impl Keep {
	fn new(references: &[String]) -> Self {
		Self {
			refs: references.iter().map(|r| normalized(r)).collect(),
			digests: references
				.iter()
				.filter_map(|r| r.rsplit_once("sha256:").map(|(_, hex)| hex.to_owned()))
				.collect(),
		}
	}

	fn holds(&self, image: &ImageSummary) -> bool {
		self.digests.contains(bare(&image.id))
			|| image.repo_tags.iter().any(|t| self.refs.contains(t))
			|| image.repo_digests.iter().any(|d| {
				d.rsplit_once("sha256:")
					.is_some_and(|(_, hex)| self.digests.contains(hex))
			})
	}
}

fn tags(image: &ImageSummary) -> impl Iterator<Item = &String> {
	image.repo_tags.iter().filter(|t| !t.starts_with("<none>"))
}

/// The images that no container uses, that are not podkit's and that nothing may deploy from.
fn unused_images<'a>(
	images: &'a [ImageSummary],
	containers: &[ContainerSummary],
	keep: &[String],
) -> Vec<&'a ImageSummary> {
	let used: HashSet<&str> = containers
		.iter()
		.filter_map(|c| c.image_id.as_deref())
		.map(bare)
		.collect();
	let parents: HashSet<&str> = images.iter().map(|i| bare(&i.parent_id)).collect();
	let keep = Keep::new(keep);
	images
		.iter()
		.filter(|i| {
			!used.contains(bare(&i.id))
				&& !parents.contains(bare(&i.id))
				&& !managed::image(tags(i).chain(&i.repo_digests), Some(&i.labels))
				&& !keep.holds(i)
		})
		.collect()
}

/// The volumes that no container, running or not, mounts and that are not podkit's.
fn dangling_volumes<'a>(volumes: &'a [Volume], containers: &[ContainerSummary]) -> Vec<&'a Volume> {
	let used: HashSet<&str> = containers
		.iter()
		.flat_map(|c| c.mounts.iter().flatten())
		.filter_map(|m| m.name.as_deref())
		.collect();
	volumes
		.iter()
		.filter(|v| !used.contains(v.name.as_str()) && !managed::volume(&v.name, Some(&v.labels)))
		.collect()
}

/// Bytes per volume name; empty when Podman does not answer in time.
async fn volume_sizes(podman: &Podman) -> HashMap<String, u64> {
	let answer =
		tokio::time::timeout(SIZE_TIMEOUT, podman.libpod(Method::GET, "system/df", None)).await;
	let Ok(Ok(answer)) = answer else {
		return HashMap::new();
	};
	answer["Volumes"]
		.as_array()
		.into_iter()
		.flatten()
		.filter_map(|v| Some((v["VolumeName"].as_str()?.to_owned(), v["Size"].as_u64()?)))
		.collect()
}

/// What a prune would remove now.
///
/// # Errors
/// Podman is unreachable.
pub async fn reclaimable(podman: &Podman, keep: &[String]) -> Result<Reclaimable, HostError> {
	let containers = all_containers(podman).await?;
	let images = podman
		.docker()
		.list_images(None::<ListImagesOptions>)
		.await?;
	let volumes = podman
		.docker()
		.list_volumes(None::<ListVolumesOptions>)
		.await?
		.volumes
		.unwrap_or_default();
	let dangling = dangling_volumes(&volumes, &containers);
	let sizes = if dangling.is_empty() {
		HashMap::new()
	} else {
		volume_sizes(podman).await
	};
	Ok(Reclaimable {
		images: unused_images(&images, &containers, keep)
			.into_iter()
			.map(|i| {
				let mut refs: Vec<String> = tags(i).cloned().collect();
				if refs.is_empty() {
					refs.clone_from(&i.repo_digests);
				}
				HostImage {
					id: bare(&i.id).to_owned(),
					refs,
					size: u64::try_from(i.size).unwrap_or_default(),
				}
			})
			.collect(),
		volumes: dangling
			.into_iter()
			.map(|v| HostVolume {
				name: v.name.clone(),
				size: sizes.get(&v.name).copied(),
			})
			.collect(),
	})
}

/// Removes those of the named images and volumes that a preview would still list, and nothing
/// else. Nothing is forced, so Podman refuses one that came into use meanwhile.
///
/// # Errors
/// Podman is unreachable; a single refusal is a `skipped` entry.
pub async fn prune(podman: &Podman, req: &PruneRequest) -> Result<Pruned, HostError> {
	let now = reclaimable(podman, &req.keep_images).await?;
	let mut out = Pruned::default();
	for id in &req.images {
		let Some(image) = now.images.iter().find(|i| i.id == *id) else {
			out.skipped.push(id.clone());
			continue;
		};
		match remove_image(podman, image).await {
			Ok(()) => out.images.push(image.clone()),
			Err(e) => {
				tracing::warn!(error = %e, image = %id, "prune left an image");
				out.skipped.push(id.clone());
			}
		}
	}
	for name in &req.volumes {
		let Some(volume) = now.volumes.iter().find(|v| v.name == *name) else {
			out.skipped.push(name.clone());
			continue;
		};
		match podman.remove_volume(name).await {
			Ok(()) => out.volumes.push(volume.clone()),
			Err(e) => {
				tracing::warn!(error = %e, volume = %name, "prune left a volume");
				out.skipped.push(name.clone());
			}
		}
	}
	Ok(out)
}

/// Podman refuses an id that has several tags unless forced, so the tags go first. The last tag
/// takes the image with it; the id is written with `sha256:`, since Podman answers 500, not 404,
/// for a bare id that is gone.
async fn remove_image(podman: &Podman, image: &HostImage) -> Result<(), PodmanError> {
	for tag in image.refs.iter().filter(|r| !r.contains('@')) {
		podman.remove_image(tag).await?;
	}
	podman.remove_image(&format!("sha256:{}", image.id)).await
}

#[cfg(test)]
mod tests;
