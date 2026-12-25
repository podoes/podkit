//! OCI runtime classes: containers run by a class other than Podman's default, and the probe
//! that finds which classes this host can start.
//!
//! Podman's Docker-compatible API ignores `HostConfig.Runtime`, so a container with a class is
//! created through the libpod API over the same socket. Everything after the create (start, exec,
//! files, removal) goes through `bollard` as for any container.

use proto::names;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use bollard::query_parameters::{CreateImageOptions, WaitContainerOptions};
use futures_util::StreamExt as _;
use reqwest::Method;
use serde_json::{Map, Value, json};
use tracing::{debug, info, warn};

use crate::podman::{self, ContainerSpec, Podman, PodmanError};

/// The classes the agent looks for, in the order [`started`] lists them. `krun` is not one: podkit
/// has no use for a class without `exec`, and on a host without working virtualization its probe
/// hangs and keeps Podman from answering.
const CLASSES: [&str; 3] = ["crun", "runc", "runsc"];
/// An image with an empty filesystem, made on the host: probing never needs a registry.
const PROBE_IMAGE: &str = "localhost/podkit-runtime-probe";
const PROBE_LABEL: &str = "podkit.runtime-probe";
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);
/// The CPU period a CPU limit is measured against, in microseconds (the cgroup default).
const CPU_PERIOD: u64 = 100_000;
const LOG_BYTES: i64 = 10 << 20;

static STARTED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// The classes a probe container has started with so far.
#[must_use]
pub fn started() -> Vec<String> {
	STARTED
		.lock()
		.unwrap_or_else(PoisonError::into_inner)
		.clone()
}

/// A container run by a chosen OCI runtime class. Capabilities (`options.cap_drop`, `ALL` for
/// none), the user (`options.user`), tmpfs and `no_network` are set on `container`.
#[derive(Debug, Clone, Default)]
pub struct ClassSpec {
	/// The container, as for [`Podman::create_container`]. A setting the class create does not
	/// carry is refused, not dropped.
	pub container: ContainerSpec,
	/// The OCI runtime, such as `runsc`. There is no fallback to another one.
	pub runtime: String,
	/// Processes cannot gain privileges through setuid binaries or file capabilities.
	pub no_new_privileges: bool,
	/// Most processes and threads at once.
	pub pids_limit: Option<i64>,
	/// No swap beyond the memory limit; needs one.
	pub no_swap: bool,
	/// Seconds after the start at which the container monitor on the host kills the container.
	/// It holds with the agent and the Podman API stopped.
	pub timeout_s: Option<u64>,
	/// No IPv6 addresses inside, so no link-local way to the host.
	pub disable_ipv6: bool,
	/// The `/etc/passwd` and `/etc/group` lines of the container's user. Without them Podman
	/// makes some up from the account it runs under, name included.
	pub account: Option<(String, String)>,
}

/// The `SpecGenerator` body of `POST /libpod/containers/create`.
///
/// Both structs are taken apart without `..`, so a new setting does not compile until it is
/// carried or refused here.
#[allow(clippy::too_many_lines, reason = "one block per container setting")]
fn spec_body(spec: ClassSpec, image: &str) -> Result<Value, String> {
	let ClassSpec {
		container,
		runtime,
		no_new_privileges,
		pids_limit,
		no_swap,
		timeout_s,
		disable_ipv6,
		account,
	} = spec;
	let ContainerSpec {
		name,
		image: _,
		command,
		env,
		published_ports,
		network,
		aliases,
		ipv4,
		labels,
		binds,
		memory_bytes,
		cpu_cores,
		gpus,
		entrypoint,
		shm_bytes,
		privileged,
		stop_timeout_s,
		extra_networks,
		no_network,
		network_of,
		egress,
		options,
		tmpfs,
	} = container;
	let proto::ContainerOptions {
		user,
		working_dir,
		hostname,
		healthcheck,
		restart: _,
		extra_hosts,
		cap_add,
		cap_drop,
		read_only,
		init,
		tmpfs: option_tmpfs,
		labels: option_labels,
		dns,
		group_add,
		sysctls,
		ulimits,
		isolated: _,
		net_aliases: _,
		files: _,
		mcp_bridge: _,
	} = options;

	let unsupported: Vec<&str> = [
		("published ports", !published_ports.is_empty()),
		("a fixed address", ipv4.is_some()),
		("GPUs", gpus.is_some()),
		("a shm size", shm_bytes.is_some()),
		("privileged", privileged),
		("another container's network", network_of.is_some()),
		("a hostname", hostname.is_some()),
		("a health check", healthcheck.is_some()),
		("extra hosts", !extra_hosts.is_empty()),
		("added capabilities", !cap_add.is_empty()),
		("DNS servers", !dns.is_empty()),
		("extra groups", !group_add.is_empty()),
		("sysctls", !sysctls.is_empty()),
		("ulimits", !ulimits.is_empty()),
	]
	.into_iter()
	.filter_map(|(what, set)| set.then_some(what))
	.collect();
	if !unsupported.is_empty() {
		return Err(format!(
			"a container with a runtime class cannot have {}",
			unsupported.join(", ")
		));
	}
	// An empty name would be Podman's default class.
	if runtime.is_empty() {
		return Err("a runtime class must be named".to_owned());
	}
	if pids_limit.is_some_and(|p| p <= 0) {
		return Err("a process limit must be more than 0".to_owned());
	}
	if no_swap && memory_bytes.is_none() {
		return Err("swap can only be switched off next to a memory limit".to_owned());
	}

	let mut mounts = Vec::new();
	let mut volumes = Vec::new();
	for bind in &binds {
		let mut parts = bind.splitn(3, ':');
		let (Some(source), Some(destination)) = (parts.next(), parts.next()) else {
			return Err(format!("invalid mount {bind:?}"));
		};
		let mut flags: Vec<&str> = parts
			.next()
			.map_or_else(Vec::new, |o| o.split(',').collect());
		if source.starts_with('/') {
			flags.push("rbind");
			mounts.push(
				json!({"type": "bind", "source": source, "destination": destination, "options": flags}),
			);
		} else {
			volumes.push(json!({"Name": source, "Dest": destination, "Options": flags}));
		}
	}
	let tmpfs_mount = |path: &str, flags: Vec<String>| json!({"type": "tmpfs", "source": "tmpfs", "destination": path, "options": flags});
	mounts.extend(
		option_tmpfs
			.iter()
			.map(|path| tmpfs_mount(path, Vec::new())),
	);
	mounts.extend(
		tmpfs
			.iter()
			.map(|(path, mb)| tmpfs_mount(path, vec![format!("size={mb}m")])),
	);

	let mut limits = Map::new();
	if let Some(limit) = memory_bytes {
		let mut memory = json!({ "limit": limit });
		if no_swap {
			memory["swap"] = json!(limit);
		}
		limits.insert("memory".to_owned(), memory);
	}
	if let Some(cores) = cpu_cores {
		#[allow(
			clippy::cast_possible_truncation,
			clippy::cast_sign_loss,
			reason = "checked positive and far below u64::MAX"
		)]
		let quota = (cores * CPU_PERIOD as f64).ceil() as u64;
		limits.insert(
			"cpu".to_owned(),
			json!({"quota": quota, "period": CPU_PERIOD}),
		);
	}
	if let Some(limit) = pids_limit {
		limits.insert("pids".to_owned(), json!({ "limit": limit }));
	}

	let limited = egress.is_some();
	let labels: BTreeMap<String, String> = labels
		.into_iter()
		.chain(option_labels)
		.chain(limited.then(|| ("podkit.egress".to_owned(), "limited".to_owned())))
		.collect();
	let mut sysctls = podman::container_sysctls(&[], no_network);
	if disable_ipv6 {
		for key in [
			"net.ipv6.conf.all.disable_ipv6",
			"net.ipv6.conf.default.disable_ipv6",
		] {
			sysctls.insert(key.to_owned(), "1".to_owned());
		}
	}

	let mut body = json!({
		"name": name,
		"image": image,
		"oci_runtime": runtime,
		"env": env.into_iter().collect::<HashMap<_, _>>(),
		"labels": labels,
		"mounts": mounts,
		"volumes": volumes,
		"resource_limits": limits,
		"cap_drop": podman::cap_drop(limited, &cap_drop).unwrap_or_default(),
		"no_new_privileges": no_new_privileges,
		"read_only_filesystem": read_only,
		"init": init,
		"sysctl": sysctls,
		"restart_policy": "no",
		"log_configuration": {"driver": "k8s-file", "size": LOG_BYTES},
		"netns": {"nsmode": if no_network { "none" } else { "bridge" }},
		// The image's own health check would run at a pace the image picks, started by
		// processes outside the container's limits.
		"healthconfig": {"Test": ["NONE"]},
	});
	let networks: BTreeMap<String, Value> = (!network.is_empty())
		.then_some((network, aliases))
		.into_iter()
		.chain(extra_networks)
		.map(|(network, aliases)| (network, json!({ "aliases": aliases })))
		.collect();
	if no_network && !networks.is_empty() {
		return Err("a container without a network cannot join one".to_owned());
	}
	let optional = [
		("Networks", (!networks.is_empty()).then(|| json!(networks))),
		("command", command.map(Value::from)),
		("entrypoint", entrypoint.map(Value::from)),
		("user", user.map(Value::from)),
		("work_dir", working_dir.map(Value::from)),
		("stop_timeout", stop_timeout_s.map(Value::from)),
		("timeout", timeout_s.map(Value::from)),
		(
			"oom_score_adj",
			podman::own_oom_score_adj().map(Value::from),
		),
	];
	if let Some((passwd, group)) = account {
		body["passwd_entry"] = json!(passwd);
		body["group_entry"] = json!(group);
	}
	for (key, value) in optional {
		if let Some(value) = value {
			body[key] = value;
		}
	}
	Ok(body)
}

/// Why the created container `made` is not run by `class`, if it is not.
fn other_class(class: &str, made: &Value) -> Option<String> {
	let used = made["OCIRuntime"].as_str().unwrap_or("an unknown runtime");
	(used != class).then(|| {
		format!(
			"the runtime {class} cannot be used: this server's Podman picked {used} instead \
			(choosing a runtime needs Podman 6)"
		)
	})
}

impl Podman {
	/// Creates a container run by `spec.runtime`, without starting it, and returns its id.
	/// Limits, labels and egress admission are those of [`Podman::create_container`].
	///
	/// # Errors
	/// The host does not have the runtime or its Podman cannot choose one (the message names the
	/// runtime), the spec has a setting this create does not carry, or Podman rejects it.
	pub async fn create_in_class(&self, spec: ClassSpec) -> Result<String, PodmanError> {
		crate::aardvark::clear_stale(self).await;
		let container = &spec.container;
		let image = self.checked_image(container).await?;
		podman::check_limits(container.memory_bytes, container.cpu_cores)
			.map_err(PodmanError::Invalid)?;
		let (name, egress) = (container.name.clone(), container.egress.clone());
		let class = spec.runtime.clone();
		let body = spec_body(spec, &image).map_err(PodmanError::Invalid)?;
		let _admitted = crate::egress::admit(egress.as_ref(), &name)
			.await
			.map_err(PodmanError::Build)?;
		let id = self.libpod_create(&body).await?;
		// Podman before 6.0 ignores `oci_runtime` and uses its default without an error.
		let refused = match self
			.libpod(Method::GET, &format!("containers/{id}/json"), None)
			.await
		{
			Ok(made) => match other_class(&class, &made) {
				None => return Ok(id),
				Some(why) => PodmanError::Invalid(why),
			},
			Err(e) => e,
		};
		self.remove(&id).await?;
		Err(refused)
	}

	/// Sets a created container up, its network included, without running anything in it.
	///
	/// # Errors
	/// Podman rejects it.
	pub async fn init(&self, name: &str) -> Result<(), PodmanError> {
		self.libpod(Method::POST, &format!("containers/{name}/init"), None)
			.await?;
		Ok(())
	}

	pub(crate) async fn libpod(
		&self,
		method: Method,
		path: &str,
		body: Option<&Value>,
	) -> Result<Value, PodmanError> {
		let socket = self.socket().ok_or_else(|| {
			PodmanError::Invalid("no Podman socket for the libpod API".to_owned())
		})?;
		let transport = |e: reqwest::Error| PodmanError::Io(std::io::Error::other(e));
		let mut request = reqwest::Client::builder()
			.unix_socket(socket.strip_prefix("unix://").unwrap_or(socket))
			.timeout(Duration::from_secs(podman::REQUEST_TIMEOUT_SECS))
			.build()
			.map_err(transport)?
			.request(method, format!("http://podman/v4.0.0/libpod/{path}"));
		if let Some(body) = body {
			request = request.json(body);
		}
		let response = request.send().await.map_err(transport)?;
		let status = response.status();
		let text = response.bytes().await.map_err(transport)?;
		let answer: Value = serde_json::from_slice(&text).unwrap_or_default();
		if !status.is_success() {
			return Err(PodmanError::Api(
				bollard::errors::Error::DockerResponseServerError {
					status_code: status.as_u16(),
					message: answer["message"]
						.as_str()
						.unwrap_or("Podman refused the request")
						.to_owned(),
				},
			));
		}
		Ok(answer)
	}

	async fn libpod_create(&self, body: &Value) -> Result<String, PodmanError> {
		let mut answer = self
			.libpod(Method::POST, "containers/create", Some(body))
			.await?;
		match answer["Id"].take() {
			Value::String(id) => Ok(id),
			_ => Err(PodmanError::Build(
				"Podman created a container without an id".to_owned(),
			)),
		}
	}

	/// Makes the empty probe image; an existing one is replaced.
	async fn import_probe_image(&self) -> Result<(), PodmanError> {
		// Two zero blocks are a tar archive with nothing in it.
		let empty = bytes::Bytes::from_static(&[0; 1024]);
		let mut imported = std::pin::pin!(self.docker().create_image(
			Some(CreateImageOptions {
				from_src: Some("-".to_owned()),
				repo: Some(PROBE_IMAGE.to_owned()),
				tag: Some("latest".to_owned()),
				..Default::default()
			}),
			Some(bollard::body_full(empty)),
			None,
		));
		while let Some(item) = imported.next().await {
			item?;
		}
		Ok(())
	}

	/// Runs `exe --version` in a container of `class` and removes the container.
	async fn probe_class(&self, class: &str, exe: &Path) -> Result<(), String> {
		let name = names::Helper::RuntimeProbe(class).name();
		let mut binds = vec![format!("{0}:{0}:ro", exe.display())];
		if crate::gateway::sidecar::needs_nix_store(exe) {
			binds.push("/nix/store:/nix/store:ro".to_owned());
		}
		let spec = ClassSpec {
			container: ContainerSpec {
				name: name.clone(),
				image: PROBE_IMAGE.to_owned(),
				entrypoint: Some(vec![exe.display().to_string()]),
				command: Some(vec!["--version".to_owned()]),
				labels: vec![(PROBE_LABEL.to_owned(), class.to_owned())],
				binds,
				no_network: true,
				..Default::default()
			},
			runtime: class.to_owned(),
			..Default::default()
		};
		// Left over from an agent that stopped halfway.
		self.remove(&name).await.map_err(|e| e.to_string())?;
		let ran = tokio::time::timeout(PROBE_TIMEOUT, async {
			self.create_in_class(spec).await?;
			self.start(&name).await?;
			let mut wait = self
				.docker()
				.wait_container(&name, None::<WaitContainerOptions>);
			while let Some(exit) = wait.next().await {
				exit?;
			}
			Ok::<_, PodmanError>(())
		})
		.await;
		match tokio::time::timeout(PROBE_TIMEOUT, self.remove(&name)).await {
			Ok(Ok(())) => {}
			Ok(Err(e)) => warn!(container = name, error = %e, "removing a probe container failed"),
			Err(_) => warn!(container = name, "removing a probe container timed out"),
		}
		match ran {
			Ok(result) => result.map_err(|e| e.to_string()),
			Err(_) => Err("the probe container did not finish in time".to_owned()),
		}
	}
}

/// Finds which classes start a container, running `exe` (a `podkit-agent`) in each, and adds
/// each to [`started`] as it succeeds. A host that cannot be probed has none.
pub async fn probe(podman: &Podman, exe: &Path) {
	match tokio::time::timeout(PROBE_TIMEOUT, podman.import_probe_image()).await {
		Ok(Ok(())) => {}
		Ok(Err(e)) => return warn!(error = %e, "cannot probe runtime classes"),
		Err(_) => return warn!("cannot probe runtime classes: making the probe image timed out"),
	}
	for class in CLASSES {
		match podman.probe_class(class, exe).await {
			Ok(()) => {
				info!(class, "runtime class available");
				let mut started = STARTED.lock().unwrap_or_else(PoisonError::into_inner);
				if !started.iter().any(|c| c == class) {
					started.push(class.to_owned());
					started.sort();
				}
			}
			Err(error) => debug!(class, error, "runtime class not available"),
		}
	}
	if let Err(e) = podman.remove_image(PROBE_IMAGE).await {
		warn!(error = %e, "removing the probe image failed");
	}
	info!("runtime classes probed");
}

/// Probes in the background, so that the agent answers meanwhile.
pub fn spawn(podman: Podman) {
	tokio::spawn(async move {
		match crate::gateway::sidecar::current_exe() {
			Ok((exe, _)) => probe(&podman, &exe).await,
			Err(error) => warn!(error, "cannot probe runtime classes"),
		}
	});
}

#[cfg(test)]
mod tests {
	use super::*;

	fn spec() -> ClassSpec {
		ClassSpec {
			container: ContainerSpec {
				name: "box".to_owned(),
				image: "img".to_owned(),
				no_network: true,
				memory_bytes: Some(1 << 26),
				..Default::default()
			},
			runtime: "runsc".to_owned(),
			..Default::default()
		}
	}

	#[test]
	fn what_the_class_create_cannot_carry_is_refused_not_dropped() {
		let mut with = spec();
		with.container.privileged = true;
		with.container.options.cap_add = vec!["SYS_ADMIN".to_owned()];
		assert_eq!(
			spec_body(with, "img").unwrap_err(),
			"a container with a runtime class cannot have privileged, added capabilities"
		);
		let mut unnamed = spec();
		unnamed.runtime.clear();
		assert_eq!(
			spec_body(unnamed, "img").unwrap_err(),
			"a runtime class must be named"
		);
	}

	#[test]
	fn a_container_in_another_class_than_the_asked_one_is_refused() {
		assert_eq!(
			other_class("runsc", &json!({ "OCIRuntime": "runsc" })),
			None
		);
		let why = other_class("runsc", &json!({ "OCIRuntime": "crun" })).unwrap();
		assert!(why.contains("runsc") && why.contains("crun"), "{why}");
		assert!(other_class("runsc", &json!({})).is_some());
	}

	#[test]
	fn hardening_and_limits_reach_the_create_body() {
		let mut hard = spec();
		hard.container.options.cap_drop = vec!["ALL".to_owned()];
		hard.container.options.user = Some("65534".to_owned());
		hard.container.cpu_cores = Some(0.5);
		hard.no_new_privileges = true;
		hard.pids_limit = Some(32);
		hard.no_swap = true;
		let body = spec_body(hard, "img").unwrap();
		assert_eq!(body["oci_runtime"], "runsc");
		assert_eq!(body["cap_drop"], json!(["ALL"]));
		assert_eq!(body["user"], "65534");
		assert_eq!(body["no_new_privileges"], true);
		assert_eq!(body["netns"]["nsmode"], "none");
		assert_eq!(body["healthconfig"], json!({"Test": ["NONE"]}));
		assert_eq!(
			body["resource_limits"],
			json!({
				"memory": {"limit": 67_108_864, "swap": 67_108_864},
				"cpu": {"quota": 50_000, "period": 100_000},
				"pids": {"limit": 32},
			})
		);
	}
}
