//! `POST /v1/deploy`: build or pull an image, start it, wait for it to stay up,
//! then retire the previous containers of the service.
//!
//! Cancellation is dropping the future (the route does that when the client
//! disconnects), so everything created along the way is undone by [`Cleanup`]'s
//! `Drop` as well as by its explicit [`Cleanup::run`] on failure.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use bollard::models::ImageSummary;
use futures_util::StreamExt;
use proto::{
	Cdi, DeploySpec, Event, GpuRequest, GpuVendor, Phase, RegistryAuth, Restart, Source, Strategy,
	Stream,
};
use tokio::sync::mpsc;
use tracing::warn;

use crate::Ctx;
use crate::ingress::{self, NETWORK};
use crate::podman::{self, ContainerSpec, Podman};
use crate::railpack;
use crate::replicas;
use crate::source;
use crate::supervisor::Supervisor;

const HEALTH_CHECK_ATTEMPTS: u32 = 3;
const HEALTH_CHECK_INTERVAL: Duration = Duration::from_secs(1);
/// Traefik's docker provider polls; give it time to pick the new container up.
const SWAP_DELAY: Duration = Duration::from_secs(3);
const KEEP_IMAGES: usize = 3;
const FAILURE_LOG_TAIL: u32 = 20;

/// Runs a deploy, sending progress on `tx` and exactly one terminal event
/// ([`Event::Deployed`] or [`Event::Failed`]) unless the client went away.
pub async fn run(ctx: Arc<Ctx>, spec: DeploySpec, tx: mpsc::Sender<Event>) {
	failed_tails().remove(&spec.service);
	let mut cleanup = Cleanup::new(&ctx);
	let terminal = match Box::pin(execute(&ctx, &spec, &tx, &mut cleanup)).await {
		Ok(deployed) => deployed,
		Err(message) => {
			cleanup.run().await;
			Event::Failed { message }
		}
	};
	let _ = tx.send(terminal).await;
}

/// Removes the containers this deploy created unless they were swapped in.
struct Cleanup {
	podman: Podman,
	supervisor: Supervisor,
	containers: Vec<String>,
}

impl Cleanup {
	fn new(ctx: &Ctx) -> Self {
		Self {
			podman: ctx.podman(),
			supervisor: ctx.supervisor.clone(),
			containers: Vec::new(),
		}
	}

	fn arm(&mut self, name: String) {
		self.containers.push(name);
	}

	fn disarm(&mut self) {
		self.containers.clear();
	}

	async fn run(&mut self) {
		for name in std::mem::take(&mut self.containers) {
			retire(&self.podman, &self.supervisor, &name, false).await;
		}
	}
}

impl Drop for Cleanup {
	fn drop(&mut self) {
		let names = std::mem::take(&mut self.containers);
		if names.is_empty() {
			return;
		}
		let (podman, supervisor) = (self.podman.clone(), self.supervisor.clone());
		tokio::spawn(async move {
			for name in names {
				retire(&podman, &supervisor, &name, false).await;
			}
		});
	}
}

/// Stops supervising a container, optionally stops it gracefully, and removes it.
async fn retire(podman: &Podman, supervisor: &Supervisor, name: &str, graceful: bool) {
	supervisor.remove(name).await;
	if graceful && let Err(e) = podman.stop(name).await {
		warn!(container = %name, error = %e, "stop failed, removing anyway");
	}
	if let Err(e) = podman.remove(name).await {
		warn!(container = %name, error = %e, "remove failed");
	}
}

/// Retires `names` one at a time. With routing, the next one waits until Traefik has dropped
/// this one and then for [`ingress::retry_span`]: a stopped replica stays in Traefik's servers
/// for a moment, a request sent to it times out, and the retry of that request goes on to the
/// next server. If that one dies a moment later too, and the one after it, all attempts of one
/// request land on dead replicas and it fails; spacing the deaths by a whole retry span means a
/// request that met one dying replica has finished before the next one goes.
async fn retire_in_turns(
	podman: &Podman,
	supervisor: &Supervisor,
	service: &str,
	routed: bool,
	names: &[String],
) {
	for (turn, name) in names.iter().enumerate() {
		let addresses = if routed && turn + 1 < names.len() {
			ingress::addresses_of(podman, name).await
		} else {
			Vec::new()
		};
		retire(podman, supervisor, name, true).await;
		if !addresses.is_empty() {
			ingress::await_unrouted(podman, service, &addresses).await;
			tokio::time::sleep(ingress::retry_span()).await;
		}
	}
}

async fn emit(tx: &mpsc::Sender<Event>, event: Event) -> Result<(), String> {
	tx.send(event)
		.await
		.map_err(|_| "client disconnected".to_string())
}

pub(crate) async fn log(
	tx: &mpsc::Sender<Event>,
	stream: Stream,
	line: impl Into<String>,
) -> Result<(), String> {
	emit(
		tx,
		Event::Log {
			stream,
			line: line.into(),
		},
	)
	.await
}

pub(crate) async fn phase(tx: &mpsc::Sender<Event>, phase: Phase) -> Result<(), String> {
	emit(tx, Event::Phase { phase }).await
}

/// Keeps the proxy on the networks of the routed containers. A failure only
/// delays routing until the next deploy, so it is logged and not fatal.
pub(crate) async fn sync_ingress_networks(podman: &Podman) {
	if let Err(e) = ingress::sync_networks(podman).await {
		tracing::warn!(error = %e, "syncing the proxy's networks failed");
	}
}

async fn ensure_networks(podman: &Podman, spec: &DeploySpec) -> Result<(), String> {
	if !spec.options.isolated && spec.attach.is_empty() {
		podman
			.ensure_network(NETWORK)
			.await
			.map_err(|e| format!("network setup failed: {e}"))?;
	}
	for attach in &spec.attach {
		podman
			.create_network(&attach.name, attach.internal)
			.await
			.map_err(|e| format!("network {} setup failed: {e}", attach.name))?;
	}
	for network in &spec.networks {
		podman
			.ensure_network(network)
			.await
			.map_err(|e| format!("network {network} setup failed: {e}"))?;
	}
	Ok(())
}

#[allow(
	clippy::too_many_lines,
	reason = "one deploy is one flow: create, start, wait, swap, clean up"
)]
async fn execute(
	ctx: &Ctx,
	spec: &DeploySpec,
	tx: &mpsc::Sender<Event>,
	cleanup: &mut Cleanup,
) -> Result<Event, String> {
	validate(spec)?;
	if let Some(gpus) = &spec.gpus {
		let kfd = std::path::Path::new("/dev/kfd").exists();
		check_gpu_support(gpus, &crate::hardware::host_cdi(), kfd)?;
	}
	let podman = ctx.podman();

	let (image, commit_sha) = match &spec.source {
		Source::Git { .. } | Source::Upload { .. } => {
			build_from_code(ctx, &podman, spec, tx).await?
		}
		Source::Image {
			reference,
			pull,
			auth,
		} => {
			let image = use_image(&podman, reference, *pull, auth.as_ref(), tx).await?;
			(image, None)
		}
	};

	let resolved;
	let spec = if let Some(with_command) = with_bridge_command(&podman, spec, &image).await? {
		resolved = with_command;
		&resolved
	} else {
		spec
	};
	// Before anything is retired or started: a command that fails leaves the running
	// containers as they are.
	if let Some(predeploy) = &spec.predeploy {
		crate::predeploy::run(&podman, spec, &image, predeploy, tx).await?;
	}
	let service = &spec.service;
	let count = spec.replicas.map_or(1, |r| r.count as usize);
	let names: Vec<String> = (0..count)
		.map(|i| replicas::name(service, spec.instance_id, i))
		.collect();

	phase(tx, Phase::Starting).await?;
	ensure_networks(&podman, spec).await?;
	if spec
		.routing
		.as_ref()
		.is_some_and(|r| !r.tunnel_hosts.is_empty())
		&& !crate::tunnel::present(&ctx.data_dir)
			.await
			.map_err(|e| format!("cannot read the tunnel: {e}"))?
	{
		return Err("this server holds no Cloudflare Tunnel for the tunnel hosts".to_string());
	}
	let proxy_started = if spec.routing.is_some() {
		Box::pin(ingress::ensure(
			&podman,
			&ctx.supervisor,
			&spec.ingress,
			&ctx.podman_socket,
			&ctx.data_dir,
		))
		.await
		.map_err(|e| format!("ingress setup failed: {e}"))?
	} else {
		false
	};
	for volume in spec.volumes.iter().filter(|v| v.source.is_named()) {
		podman
			.ensure_volume(&volume.name)
			.await
			.map_err(|e| format!("volume {} setup failed: {e}", volume.name))?;
	}
	let mut file_binds = write_files(&ctx.data_dir, spec).await?;
	if let Some(gate) = &spec.health {
		file_binds.extend(crate::health::binds(gate, &crate::health::agent_exe()?));
	}

	let mut old = Vec::new();
	let existing = podman
		.service_containers(service)
		.await
		.map_err(|e| format!("listing containers failed: {e}"))?;
	// Before anything is retired: a refused folder must leave the running containers serving.
	let replaced: Vec<String> = existing
		.iter()
		.filter_map(crate::podman::summary_name)
		.filter(|name| names.iter().any(|n| retires_first(spec.strategy, name, n)))
		.map(str::to_owned)
		.collect();
	crate::sources::preflight(&podman, &spec.volumes, &replaced).await?;
	// Before anything is retired or started: a volume that serves unrecorded could be deleted.
	crate::upgrade::mark_served(&ctx.data_dir, &spec.volumes)
		.await
		.map_err(|e| format!("cannot record the data volume: {e}"))?;
	for name in existing.iter().filter_map(crate::podman::summary_name) {
		if names.iter().any(|n| retires_first(spec.strategy, name, n)) {
			retire(&podman, &ctx.supervisor, name, true).await;
		} else {
			old.push(name.to_string());
		}
	}
	// Oldest first: a rolling update replaces them in that order.
	let prefix = format!("podkit-{service}-");
	old.sort_by_key(|n| n.strip_prefix(&prefix).and_then(replicas::order_key));
	let mut old: VecDeque<String> = old.into();

	if let Some(canary) = &spec.canary {
		if old.is_empty() {
			log(
				tx,
				Stream::System,
				"nothing runs yet, so there is no earlier revision to roll out beside",
			)
			.await?;
		} else {
			return Box::pin(rollout(
				ctx,
				spec,
				canary,
				Image {
					reference: image,
					commit_sha,
				},
				&names,
				old,
				&file_binds,
				proxy_started,
				(tx, cleanup),
			))
			.await;
		}
	}

	let (surge, unavailable) = spec.replicas.map_or((1, 0), |r| {
		(r.max_surge as usize, r.max_unavailable as usize)
	});
	let mut container_id = None;
	for step in replicas::plan(old.len(), count, surge, unavailable) {
		for _ in 0..step.retire_before {
			if let Some(name) = old.pop_front() {
				log(tx, Stream::System, format!("replacing {name}")).await?;
				retire(&podman, &ctx.supervisor, &name, true).await;
			}
		}
		for &index in &step.start {
			let name = &names[index];
			if count > 1 {
				log(
					tx,
					Stream::System,
					format!("starting replica {} of {count}", index + 1),
				)
				.await?;
			}
			let id = crate::sources::create(
				&podman,
				container_spec(spec, &image, name, &file_binds),
				&spec.volumes,
			)
			.await?;
			if index == 0 {
				container_id = Some(id);
			}
			cleanup.arm(name.clone());
			podman
				.start(name)
				.await
				.map_err(|e| format!("container start failed: {e}"))?;
			if spec.options.restart == Restart::Always {
				ctx.supervisor.add(name).await;
			}
		}

		phase(tx, Phase::HealthCheck).await?;
		let started: Vec<&String> = step.start.iter().map(|&i| &names[i]).collect();
		let verdict = check_started(&podman, spec, &started, proxy_started, tx).await;
		if let Some(message) = verdict {
			if let Some(name) = started.first() {
				report_container_tail(&podman, &spec.service, name, tx).await;
			}
			if !old.is_empty() {
				log(
					tx,
					Stream::System,
					if count > 1 {
						"the previous replicas are still serving"
					} else {
						"the previous container is still serving"
					},
				)
				.await?;
			}
			return Err(message);
		}

		if spec.strategy == Strategy::Rolling {
			phase(tx, Phase::Swapping).await?;
			if spec.routing.is_some() {
				sync_ingress_networks(&podman).await;
			}
			if step.retire_after > 0 && !old.is_empty() {
				if spec.routing.is_some() {
					tokio::time::sleep(drain_delay(spec)).await;
				}
				let turns: Vec<String> = (0..step.retire_after)
					.map_while(|_| old.pop_front())
					.collect();
				retire_in_turns(
					&podman,
					&ctx.supervisor,
					service,
					spec.routing.is_some(),
					&turns,
				)
				.await;
			}
		}
		// What is healthy now stays, even when a later round fails.
		cleanup.disarm();
	}
	let container_id = container_id.ok_or_else(|| "no container was started".to_string())?;
	if spec.routing.is_some() {
		sync_ingress_networks(&podman).await;
	}

	if matches!(spec.source, Source::Git { .. } | Source::Upload { .. }) {
		prune_images(&podman, service).await;
	}

	Ok(Event::Deployed {
		container_id,
		image,
		commit_sha,
	})
}

/// One new container's verdict: the health gate when the spec has one, otherwise that it
/// stays running.
async fn wait_healthy(
	podman: &Podman,
	spec: &DeploySpec,
	name: &str,
	tx: &mpsc::Sender<Event>,
) -> Result<(), String> {
	match &spec.health {
		Some(gate) => crate::health::wait_healthy(podman, name, gate, tx)
			.await
			.map_err(|why| format!("the new container did not become healthy: {why}")),
		None => health_check(podman, name).await,
	}
}

/// The health verdict of containers just started: the first message of one that did not stay
/// up, or that the proxy does not route.
async fn check_started(
	podman: &Podman,
	spec: &DeploySpec,
	started: &[&String],
	proxy_started: bool,
	tx: &mpsc::Sender<Event>,
) -> Option<String> {
	let verdicts = futures_util::future::join_all(
		started
			.iter()
			.map(|name| wait_healthy(podman, spec, name, tx)),
	)
	.await;
	let mut verdict = verdicts.into_iter().find_map(Result::err);
	// A proxy this deploy started may have missed the containers that started while it
	// connected. Not routed yet is not served: find out before an old container goes, and
	// fail the deploy, which leaves it serving, when the proxy never routes the new one.
	if verdict.is_none() && proxy_started && spec.container_port.is_some() {
		sync_ingress_networks(podman).await;
		let network = spec.attach.first().map_or(NETWORK, |a| a.name.as_str());
		let names: Vec<&str> = started.iter().map(|n| n.as_str()).collect();
		verdict = ingress::await_routes(podman, &spec.service, network, &names)
			.await
			.err();
	}
	verdict
}

/// The image a deploy runs, and the commit it was built from.
struct Image {
	reference: String,
	commit_sha: Option<String>,
}

/// Creates and starts `names`, arming `cleanup` for each. With `canary` they are the canary
/// revision. Returns the id of the first.
async fn start_all(
	ctx: &Ctx,
	spec: &DeploySpec,
	image: &str,
	names: &[String],
	file_binds: &[String],
	canary: Option<&proto::Canary>,
	(tx, cleanup): (&mpsc::Sender<Event>, &mut Cleanup),
) -> Result<String, String> {
	let podman = ctx.podman();
	let mut first = None;
	for (index, name) in names.iter().enumerate() {
		if names.len() > 1 {
			log(
				tx,
				Stream::System,
				format!("starting replica {} of {}", index + 1, names.len()),
			)
			.await?;
		}
		let mut container = container_spec(spec, image, name, file_binds);
		if let Some(policy) = canary {
			crate::canary::relabel(
				&mut container.labels,
				&crate::canary::revision(spec.instance_id),
				policy,
			);
		}
		let id = crate::sources::create(&podman, container, &spec.volumes).await?;
		first.get_or_insert(id);
		cleanup.arm(name.clone());
		podman
			.start(name)
			.await
			.map_err(|e| format!("container start failed: {e}"))?;
		if spec.options.restart == Restart::Always {
			ctx.supervisor.add(name).await;
		}
	}
	first.ok_or_else(|| "no container was started".to_string())
}

/// A deploy with a canary: the new revision starts beside every old container and podgate sends
/// it a growing share of the sessions. When it reaches all of them the final containers start
/// without the canary label (podgate refuses a canary with nothing to share traffic with, so
/// the label must go before the old revision does) and everything else is retired. A canary that
/// regresses, or does not finish in time, is removed and the old containers keep serving.
#[allow(
	clippy::too_many_arguments,
	reason = "one rollout is one flow over the pieces `execute` has already prepared"
)]
async fn rollout(
	ctx: &Ctx,
	spec: &DeploySpec,
	policy: &proto::Canary,
	image: Image,
	names: &[String],
	old: VecDeque<String>,
	file_binds: &[String],
	proxy_started: bool,
	(tx, cleanup): (&mpsc::Sender<Event>, &mut Cleanup),
) -> Result<Event, String> {
	let podman = ctx.podman();
	let revision = crate::canary::revision(spec.instance_id);
	let beside: Vec<String> = (0..names.len())
		.map(|i| crate::canary::name(&spec.service, spec.instance_id, i))
		.collect();
	let mark = crate::canary::mark();
	log(
		tx,
		Stream::System,
		format!(
			"starting canary {revision} beside {} running container(s)",
			old.len()
		),
	)
	.await?;
	start_all(
		ctx,
		spec,
		&image.reference,
		&beside,
		file_binds,
		Some(policy),
		(tx, cleanup),
	)
	.await?;
	phase(tx, Phase::HealthCheck).await?;
	let started: Vec<&String> = beside.iter().collect();
	if let Some(message) = check_started(&podman, spec, &started, proxy_started, tx).await {
		report_container_tail(&podman, &spec.service, &beside[0], tx).await;
		log(
			tx,
			Stream::System,
			"the previous containers are still serving",
		)
		.await?;
		return Err(message);
	}
	sync_ingress_networks(&podman).await;

	phase(tx, Phase::Canary).await?;
	log(tx, Stream::System, crate::canary::summary(policy)).await?;
	if let Err(message) = crate::canary::wait(&ctx.data_dir, spec, policy, mark, tx).await {
		log(
			tx,
			Stream::System,
			"removing the canary: the previous containers keep serving",
		)
		.await?;
		return Err(message);
	}

	log(
		tx,
		Stream::System,
		"the canary serves every new session: promoting it",
	)
	.await?;
	let container_id = start_all(
		ctx,
		spec,
		&image.reference,
		names,
		file_binds,
		None,
		(tx, cleanup),
	)
	.await?;
	phase(tx, Phase::HealthCheck).await?;
	let promoted: Vec<&String> = names.iter().collect();
	if let Some(message) = check_started(&podman, spec, &promoted, proxy_started, tx).await {
		report_container_tail(&podman, &spec.service, &names[0], tx).await;
		return Err(format!("promoting the canary failed: {message}"));
	}
	phase(tx, Phase::Swapping).await?;
	sync_ingress_networks(&podman).await;
	tokio::time::sleep(drain_delay(spec)).await;
	let turns: Vec<String> = beside.iter().chain(&old).cloned().collect();
	retire_in_turns(
		&podman,
		&ctx.supervisor,
		&spec.service,
		spec.routing.is_some(),
		&turns,
	)
	.await;
	cleanup.disarm();
	if matches!(spec.source, Source::Git { .. } | Source::Upload { .. }) {
		prune_images(&podman, &spec.service).await;
	}
	Ok(Event::Deployed {
		container_id,
		image: image.reference,
		commit_sha: image.commit_sha,
	})
}

/// Whether an existing container of the service goes before the new one starts. Recreate
/// frees what only one container can hold (a volume); a container with the new one's name
/// is a leftover of a retried deploy. Everything else is retired after the new one is up.
fn retires_first(strategy: Strategy, existing: &str, new_name: &str) -> bool {
	strategy == Strategy::Recreate || existing == new_name
}

/// How long the old containers keep serving once the new one has taken over.
fn drain_delay(spec: &DeploySpec) -> Duration {
	spec.health.as_ref().map_or(SWAP_DELAY, |gate| {
		Duration::from_secs(u64::from(gate.drain_s))
	})
}

fn valid_name(s: &str, extra: &[u8]) -> bool {
	!s.is_empty()
		&& s.bytes()
			.all(|b| b.is_ascii_alphanumeric() || extra.contains(&b))
}

/// Networks created for stacks; the agent refuses to join or remove any other.
pub const STACK_NETWORK_PREFIX: &str = "podkit-stack-";
/// Capabilities a container may never be given.
const DANGEROUS_CAPS: [&str; 5] = ["ALL", "SYS_ADMIN", "SYS_MODULE", "SYS_PTRACE", "SYS_RAWIO"];
const MAX_FILE_BYTES: usize = 1 << 20;

fn valid_abs_path(path: &str) -> bool {
	path.starts_with('/') && !path.contains(':') && !path.contains('\0')
}

fn validate_options(spec: &DeploySpec) -> Result<(), String> {
	let o = &spec.options;
	for network in &spec.networks {
		if !network.starts_with(STACK_NETWORK_PREFIX) || !valid_name(network, b"_.-") {
			return Err(format!("invalid network name {network:?}"));
		}
	}
	if o.isolated && (spec.networks.is_empty() || spec.routing.is_some()) {
		return Err("an isolated container needs a stack network and no routing".to_string());
	}
	for attach in &spec.attach {
		if !crate::networks::valid_member_network(&attach.name) {
			return Err(format!("invalid network name {:?}", attach.name));
		}
		if let Some(alias) = attach.aliases.iter().find(|a| !valid_name(a, b"_.-")) {
			return Err(format!("invalid network alias {alias:?}"));
		}
	}
	for alias in spec.network_aliases.iter().chain(&o.net_aliases) {
		if !valid_name(alias, b"_.-") {
			return Err(format!("invalid network alias {alias:?}"));
		}
	}
	if let Some(cap) = o.cap_add.iter().find(|c| {
		let upper = c.to_ascii_uppercase();
		DANGEROUS_CAPS.contains(&upper.strip_prefix("CAP_").unwrap_or(&upper))
	}) {
		return Err(format!("capability {cap} is not allowed"));
	}
	if let Some(bad) = o.tmpfs.iter().find(|p| !valid_abs_path(p)) {
		return Err(format!("invalid tmpfs path {bad:?}"));
	}
	if let Some(label) = o.labels.iter().find(|(k, _)| crate::labels::is_reserved(k)) {
		return Err(format!("label {:?} is reserved", label.0));
	}
	for file in &o.files {
		if !valid_abs_path(&file.path) || file.path.ends_with('/') {
			return Err(format!("invalid file mount path {:?}", file.path));
		}
		if file.content.len() > MAX_FILE_BYTES {
			return Err(format!("file mount {:?} is too large", file.path));
		}
	}
	if let Some(bridge) = &o.mcp_bridge {
		if bridge.port == 0
			|| !bridge.path.starts_with('/')
			|| bridge.path.contains(char::is_whitespace)
		{
			return Err("invalid MCP bridge endpoint".to_string());
		}
		if bridge.command.iter().any(|a| a.contains('\0')) {
			return Err("invalid MCP bridge command".to_string());
		}
		if spec.entrypoint.is_some() || spec.command.is_some() {
			return Err("an MCP bridge replaces the entrypoint and the command".to_string());
		}
	}
	Ok(())
}

/// Where the agent binary appears inside a container that runs a bridge.
const BRIDGE_EXE: &str = "/podkit-agent";

/// The spec with the bridge's command filled in from the image's own
/// entrypoint and command when the spec names none. `None` when the container
/// runs no bridge or already has its command.
async fn with_bridge_command(
	podman: &Podman,
	spec: &DeploySpec,
	image: &str,
) -> Result<Option<DeploySpec>, String> {
	let Some(bridge) = spec
		.options
		.mcp_bridge
		.as_ref()
		.filter(|b| b.command.is_empty())
	else {
		return Ok(None);
	};
	let config = podman
		.inspect_image(image)
		.await
		.map_err(|e| format!("cannot read the image's command: {e}"))?
		.and_then(|i| i.config);
	let command: Vec<String> = config
		.iter()
		.flat_map(|c| c.entrypoint.iter().flatten().chain(c.cmd.iter().flatten()))
		.cloned()
		.collect();
	if command.is_empty() {
		return Err(
			"the image has no entrypoint or command to run behind the bridge; \
			give the MCP server a command"
				.to_string(),
		);
	}
	let mut spec = spec.clone();
	spec.options.mcp_bridge = Some(proto::McpBridge {
		command,
		..bridge.clone()
	});
	Ok(Some(spec))
}

/// The container's entrypoint and the mounts for a bridge: the agent binary,
/// and for a dev build linked against the Nix store, the store.
fn bridge_parts(bridge: &proto::McpBridge) -> (Vec<String>, Vec<String>) {
	let mut binds = Vec::new();
	if let Ok((path, _)) = crate::gateway::sidecar::current_exe() {
		binds.push(format!("{}:{BRIDGE_EXE}:ro", path.display()));
		if crate::gateway::sidecar::needs_nix_store(&path) {
			binds.push("/nix/store:/nix/store:ro".to_string());
		}
	}
	let mut entrypoint = vec![
		BRIDGE_EXE.to_string(),
		"--mcp-bridge".to_string(),
		format!("--listen=0.0.0.0:{}", bridge.port),
		format!("--path={}", bridge.path),
		"--".to_string(),
	];
	entrypoint.extend(bridge.command.iter().cloned());
	(entrypoint, binds)
}

/// Writes the spec's file mounts below `<data_dir>/stack-files/<service>/` and
/// returns the read-only binds for them. A file's name carries a hash of its
/// content, so a changed file is a new bind and an unchanged one is reused.
async fn write_files(data_dir: &std::path::Path, spec: &DeploySpec) -> Result<Vec<String>, String> {
	use sha2::{Digest, Sha256};
	use std::fmt::Write as _;

	if spec.options.files.is_empty() {
		return Ok(Vec::new());
	}
	let dir = data_dir.join("stack-files").join(&spec.service);
	tokio::fs::create_dir_all(&dir)
		.await
		.map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
	let mut binds = Vec::new();
	for file in &spec.options.files {
		let digest = Sha256::digest(format!("{}\0{}", file.path, file.content).as_bytes());
		let hash = digest.iter().take(8).fold(String::new(), |mut out, b| {
			let _ = write!(out, "{b:02x}");
			out
		});
		let base = file.path.rsplit('/').next().unwrap_or("file");
		let host = dir.join(format!("{hash}-{base}"));
		tokio::fs::write(&host, &file.content)
			.await
			.map_err(|e| format!("cannot write {}: {e}", host.display()))?;
		binds.push(format!("{}:{}:ro", host.display(), file.path));
	}
	Ok(binds)
}

fn validate(spec: &DeploySpec) -> Result<(), String> {
	if !valid_name(&spec.service, b"-") || spec.service.bytes().any(|b| b.is_ascii_uppercase()) {
		return Err(format!("invalid service name {:?}", spec.service));
	}
	if spec.routing.is_some() && spec.container_port.is_none() {
		return Err("routing requires container_port".to_string());
	}
	ingress::validate_private(&spec.ingress)?;
	if let Some(routing) = &spec.routing {
		if let Some(access) = &routing.access {
			validate_access(&spec.service, access)?;
		}
		validate_www(routing)?;
		if routing
			.paths
			.iter()
			.filter_map(|p| p.upstream_host.as_deref())
			.any(|h| !ingress::valid_host(h, false))
		{
			return Err("invalid upstream host".to_string());
		}
		validate_raw_routers(&spec.service, routing)?;
		validate_edge_hosts(&spec.ingress, routing)?;
		validate_tunnel_hosts(&spec.ingress, routing)?;
		ingress::validate_podgate_dns01(&spec.ingress, routing)?;
	}
	validate_options(spec)?;
	ingress::validate_sleep(spec)?;
	crate::canary::validate(spec)?;
	if let Some(predeploy) = &spec.predeploy {
		crate::predeploy::validate(predeploy)?;
	}
	if let Some(replicas) = &spec.replicas {
		replicas::validate(replicas)?;
		if replicas.sticky && spec.routing.is_none() {
			return Err("sticky sessions need a routed service".to_string());
		}
	}
	if let Some(gate) = &spec.health {
		crate::health::validate(gate)?;
	}
	for volume in &spec.volumes {
		crate::sources::validate(volume)?;
		if volume.source.is_named() && !valid_name(&volume.name, b"_.-") {
			return Err(format!("invalid volume name {:?}", volume.name));
		}
		if !volume.path.starts_with('/') || volume.path.contains(':') {
			return Err(format!("invalid volume path {:?}", volume.path));
		}
	}
	if let Some(gpus) = &spec.gpus {
		podman::gpu_devices(gpus)?;
	}
	Ok(())
}

/// Refuses access rules that would break Traefik's label syntax or fail open: ranges that do
/// not parse, a basic-auth entry that is not `user:hash`, a value with a comma or newline.
pub(crate) fn validate_access(service: &str, access: &proto::AccessRules) -> Result<(), String> {
	proto::cidr::effective_allow(&access.allow, &access.deny)?;
	if access.rate_average == Some(0) || access.max_body_bytes == Some(0) {
		return Err("rate limit and body size must be above 0".to_string());
	}
	validate_headers_and_redirects(service, access)?;
	for entry in &access.basic_auth {
		let ok = entry.split_once(':').is_some_and(|(user, hash)| {
			!user.is_empty()
				&& user
					.bytes()
					.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b'@'))
				&& hash.starts_with("$2")
				&& hash.bytes().all(|b| b.is_ascii_graphic() && b != b',')
		});
		if !ok {
			return Err("basic auth needs `user:bcrypt-hash` entries".to_string());
		}
	}
	Ok(())
}

/// A hand-written `middlewares` label may only be on a router this deploy writes for the
/// service (the plain one when it has hosts, the HTTPS ones and the path ones): one with any
/// other name would be a new router, with the proxy's default rule.
pub(crate) fn validate_raw_routers(service: &str, routing: &proto::Routing) -> Result<(), String> {
	let Some(access) = &routing.access else {
		return Ok(());
	};
	let mut routers = ingress::secure_routers(service, &routing.https_hosts, &routing.dns_hosts);
	routers.extend(ingress::path_routers(service, &routing.paths));
	routers.extend(ingress::tunnel_routers(service, &routing.tunnel_hosts));
	if !routing.http_hosts.is_empty() {
		routers.push(service.to_string());
	}
	for label in &access.raw_labels {
		let (key, _) = proto::access::check_raw_label(service, label)?;
		let router = key
			.strip_prefix("traefik.http.routers.")
			.and_then(|rest| rest.split_once('.'))
			.map(|(router, _)| router);
		if let Some(router) = router
			&& !routers.iter().any(|r| r == router)
		{
			return Err(format!(
				"{key}: the service has no router {router} (it has {})",
				routers.join(", ")
			));
		}
	}
	Ok(())
}

/// The names the `www` redirect takes over must be the other spelling of a custom domain of the
/// service that it is not serving itself, so no router is made for a name that is someone's else.
pub(crate) fn validate_www(routing: &proto::Routing) -> Result<(), String> {
	for w in &routing.www {
		let serves = |host: &String| {
			routing.http_hosts.contains(host)
				|| routing.https_hosts.contains(host)
				|| routing.dns_hosts.iter().any(|d| d.host == *host)
				|| routing.paths.iter().any(|p| p.host == *host)
		};
		if !routing.https_hosts.contains(&w.to)
			|| w.from != proto::access::counterpart(&w.to)
			|| serves(&w.from)
			|| w.from.starts_with("*.")
		{
			return Err(format!(
				"{} is not the other spelling of a custom domain of the service",
				w.from
			));
		}
	}
	Ok(())
}

/// The private routers need the private entrypoint, which only Traefik has, and names a rule
/// can hold.
fn validate_edge_hosts(ingress: &proto::Ingress, routing: &proto::Routing) -> Result<(), String> {
	if routing.edge_hosts.is_empty() {
		return Ok(());
	}
	if ingress.private.is_none() || ingress.proxy != proto::Proxy::Traefik {
		return Err("edge hosts need Traefik with a private entrypoint".to_string());
	}
	for host in &routing.edge_hosts {
		if !ingress::valid_host(host, true) {
			return Err(format!("invalid edge host {host:?}"));
		}
	}
	Ok(())
}

/// The tunnel router needs the tunnel entrypoint, which only Traefik has, and exact names a
/// rule can hold.
fn validate_tunnel_hosts(ingress: &proto::Ingress, routing: &proto::Routing) -> Result<(), String> {
	if routing.tunnel_hosts.is_empty() {
		return Ok(());
	}
	if ingress.proxy != proto::Proxy::Traefik {
		return Err("tunnel hosts need Traefik".to_string());
	}
	for host in &routing.tunnel_hosts {
		if !ingress::valid_host(host, false) {
			return Err(format!("invalid tunnel host {host:?}"));
		}
	}
	Ok(())
}

/// Custom headers, redirects and raw labels: bounded in number, each checked by
/// [`proto::access`], and a redirect expression has to compile.
fn validate_headers_and_redirects(
	service: &str,
	access: &proto::AccessRules,
) -> Result<(), String> {
	use proto::access::{
		MAX_HEADERS, MAX_RAW_LABELS, MAX_REDIRECTS, check_header, check_raw_label, check_redirect,
	};
	for (headers, what) in [
		(&access.request_headers, "request"),
		(&access.response_headers, "response"),
	] {
		if headers.len() > MAX_HEADERS {
			return Err(format!("at most {MAX_HEADERS} {what} headers"));
		}
		for (name, value) in headers {
			check_header(name, value)?;
		}
	}
	if access.redirect_rules.len() > MAX_REDIRECTS {
		return Err(format!("at most {MAX_REDIRECTS} redirects"));
	}
	for redirect in &access.redirect_rules {
		check_redirect(redirect)?;
		regex::Regex::new(&redirect.regex)
			.map_err(|e| format!("redirect expression {:?}: {e}", redirect.regex))?;
	}
	if access.raw_labels.len() > MAX_RAW_LABELS {
		return Err(format!("at most {MAX_RAW_LABELS} raw labels"));
	}
	for label in &access.raw_labels {
		check_raw_label(service, label)?;
	}
	Ok(())
}

const NO_GPU_SUPPORT: &str = "see docs/spikes/gpu-cdi.md";

/// Whether this server can hand `request` to a container: NVIDIA needs a CDI
/// spec of kind `nvidia.com/gpu`, AMD needs `/dev/kfd`.
fn check_gpu_support(request: &GpuRequest, cdi: &Cdi, kfd_present: bool) -> Result<(), String> {
	match request.vendor {
		GpuVendor::Nvidia if !cdi.devices.iter().any(|k| k == "nvidia.com/gpu") => {
			Err(format!("no CDI GPU spec on this server, {NO_GPU_SUPPORT}"))
		}
		GpuVendor::Amd if !kfd_present => Err(format!(
			"no /dev/kfd on this server, cannot pass AMD GPUs through, {NO_GPU_SUPPORT}"
		)),
		_ => Ok(()),
	}
}

/// The Traefik labels of a routed service: the network to reach it on, its routers and the
/// middlewares of its access rules. Nothing for a service that is not routed.
pub(crate) fn traefik_labels(spec: &DeploySpec) -> Vec<(String, String)> {
	let (Some(routing), Some(port)) = (&spec.routing, spec.container_port) else {
		return Vec::new();
	};
	// Traefik reaches the container on the network it lives on.
	let mut labels = vec![(
		ingress::NETWORK_LABEL.to_string(),
		spec.attach
			.first()
			.map_or(NETWORK, |a| a.name.as_str())
			.to_string(),
	)];
	// podgate serves a redeploy from the newest revision while the old one drains; Traefik ignores
	// the label. Replicas group by the Traefik service name (podoes/podgate#17).
	labels.push((
		"podgate.revision".to_string(),
		format!("d-{}", spec.instance_id),
	));
	labels.extend(ingress::routing_labels(
		&spec.service,
		&routing.http_hosts,
		port,
	));
	if spec.replicas.is_some_and(|r| r.sticky) {
		labels.extend(ingress::sticky_labels(&spec.service));
	}
	let podgate = spec.ingress.proxy == proto::Proxy::Podgate;
	// podgate keeps a revision per deployment, so a container that is stopped while it is still
	// listed is the only server of its revision: every routed service retries, and the retry
	// moves to the other revision.
	labels.extend(domain_labels(
		&spec.service,
		routing,
		spec.replicas.is_some() || podgate,
	));
	if podgate {
		labels.push((
			"podgate.dial_timeout_secs".to_string(),
			ingress::PODGATE_DIAL_TIMEOUT_SECS.to_string(),
		));
		ingress::adapt_labels_for_podgate(&mut labels, routing);
		labels.extend(spec.sleep.map(ingress::sleep_labels).into_iter().flatten());
	} else if routing.request_log {
		let logged: Vec<_> = labels
			.iter()
			.filter_map(|(key, _)| key.strip_suffix(".rule"))
			.filter(|router| router.starts_with("traefik.http.routers."))
			.map(|router| {
				(
					format!("{router}.observability.accesslogs"),
					"true".to_string(),
				)
			})
			.collect();
		labels.extend(logged);
	}
	labels
}

/// The labels of the routers of `routing` and of the middlewares in front of them: the custom
/// domains, their redirects, access rules and path routes, and the private routers for another
/// server's proxy. The proxy that is the edge of a service whose containers run elsewhere gets
/// the same ones, minus the routers of `edge_hosts` and the retries, as a file
/// ([`crate::remote_routes`]). `retry` adds the replica retries.
pub(crate) fn domain_labels(
	service: &str,
	routing: &proto::Routing,
	retry: bool,
) -> Vec<(String, String)> {
	let http = !routing.http_hosts.is_empty();
	let mut labels =
		ingress::secure_routing_labels(service, &routing.https_hosts, &routing.dns_hosts);
	let mut secure = ingress::secure_routers(service, &routing.https_hosts, &routing.dns_hosts);
	secure.extend(ingress::path_routers(service, &routing.paths));
	secure.extend(ingress::tunnel_routers(service, &routing.tunnel_hosts));
	labels.extend(ingress::tunnel_labels(service, &routing.tunnel_hosts));
	labels.extend(ingress::edge_labels(service, &routing.edge_hosts));
	// The retry middleware goes before the access chain, so it wraps the whole chain and the
	// service.
	let mut retried = Vec::new();
	if http {
		retried.push(service.to_string());
		retried.extend(secure.iter().cloned());
	}
	retried.extend(ingress::edge_routers(service, &routing.edge_hosts));
	if retry && !retried.is_empty() {
		labels.extend(ingress::retry_labels(service, &retried));
	}
	if routing.access.is_some() {
		labels.extend(ingress::redirect_labels(service, routing));
	}
	if let Some(access) = &routing.access {
		// `validate` already refused rules that do not parse.
		labels.extend(ingress::access_labels(service, access, http, &secure).unwrap_or_default());
	}
	// Last, so the strip middleware ends each chain.
	labels.extend(ingress::path_labels(service, &routing.paths));
	if let Some(access) = &routing.access {
		labels.extend(ingress::raw_labels(service, access).unwrap_or_default());
	}
	merge_router_middlewares(labels)
}

/// The label of a container whose image podkit keeps up to date with its tag.
pub const AUTO_UPDATE_LABEL: &str = "podkit.autoupdate";

/// Two features (replica retries and access rules) each attach middlewares to a router with a
/// `traefik.http.routers.<name>.middlewares` label; a repeated label key would make the last
/// one win and silently drop the other. One label per key, the values chained in the order
/// they were added.
fn merge_router_middlewares(labels: Vec<(String, String)>) -> Vec<(String, String)> {
	let is_chain =
		|key: &str| key.starts_with("traefik.http.routers.") && key.ends_with(".middlewares");
	let mut out: Vec<(String, String)> = Vec::with_capacity(labels.len());
	for (key, value) in labels {
		if is_chain(&key)
			&& let Some(existing) = out.iter_mut().find(|(k, _)| *k == key)
		{
			existing.1 = format!("{},{value}", existing.1);
			continue;
		}
		out.push((key, value));
	}
	out
}

fn container_spec(
	spec: &DeploySpec,
	image: &str,
	name: &str,
	file_binds: &[String],
) -> ContainerSpec {
	let mut labels = vec![("podkit.service".to_string(), spec.service.clone())];
	labels.extend(traefik_labels(spec));
	// Says that podkit watches the image's tag. Not `io.containers.autoupdate`: podman's own
	// `podman auto-update` would then list the container, fail it for having no systemd unit,
	// and mark its service failed; podkit's check, not podman's timer, owns the redeploy.
	if spec.auto_update {
		labels.push((AUTO_UPDATE_LABEL.to_string(), "registry".to_string()));
	}
	// Where the container lives: the stack network alone when isolated,
	// otherwise `podkit` first and the stack networks after it.
	let attached = |skip: usize| {
		spec.attach
			.iter()
			.skip(skip)
			.map(|a| (a.name.clone(), a.aliases.clone()))
			.collect::<Vec<_>>()
	};
	let stack_networks = || {
		spec.networks
			.iter()
			.filter(|n| !spec.attach.iter().any(|a| &a.name == *n))
			.map(|n| (n.clone(), spec.options.net_aliases.clone()))
			.collect::<Vec<_>>()
	};
	let (network, aliases, extra_networks) = if spec.options.isolated {
		let mut networks = spec.networks.iter();
		let first = networks.next().cloned().unwrap_or_default();
		let mut rest: Vec<_> = networks
			.map(|n| (n.clone(), spec.options.net_aliases.clone()))
			.collect();
		// A stack service linked to other resources also sits on their network.
		rest.extend(attached(0));
		(first, spec.options.net_aliases.clone(), rest)
	} else if let Some(first) = spec.attach.first() {
		let mut rest = attached(1);
		rest.extend(stack_networks());
		(first.name.clone(), first.aliases.clone(), rest)
	} else {
		let rest = spec
			.networks
			.iter()
			.map(|n| (n.clone(), spec.options.net_aliases.clone()))
			.collect();
		(NETWORK.to_string(), spec.network_aliases.clone(), rest)
	};
	let bridge = spec.options.mcp_bridge.as_ref().map(bridge_parts);
	ContainerSpec {
		name: name.to_string(),
		image: image.to_string(),
		command: spec.command.clone(),
		env: spec.env.clone(),
		published_ports: spec.published_ports.clone(),
		network,
		aliases,
		ipv4: None,
		network_of: None,
		extra_networks,
		labels,
		binds: spec
			.volumes
			.iter()
			.filter_map(crate::sources::bind)
			.chain(file_binds.iter().cloned())
			.chain(bridge.iter().flat_map(|(_, binds)| binds.iter().cloned()))
			.collect(),
		memory_bytes: spec.memory_bytes,
		cpu_cores: spec.cpu_cores,
		gpus: spec.gpus.clone(),
		entrypoint: bridge
			.map(|(entrypoint, _)| entrypoint)
			.or_else(|| spec.entrypoint.clone()),
		shm_bytes: spec.shm_bytes,
		privileged: false,
		stop_timeout_s: spec.stop_timeout_s,
		no_network: false,
		egress: spec.egress.clone(),
		tmpfs: spec
			.volumes
			.iter()
			.filter_map(crate::sources::tmpfs)
			.collect(),
		options: {
			let mut options = spec.options.clone();
			if let Some(gate) = &spec.health {
				options.healthcheck = Some(crate::health::podman_check(gate));
			}
			options
		},
	}
}

/// Where the code of a build comes from.
pub(crate) enum Code<'a> {
	/// `repo_url` at `git_ref`, or exactly `commit`.
	Git {
		repo_url: &'a str,
		git_ref: &'a str,
		commit: Option<&'a str>,
		auth: &'a proto::GitAuth,
	},
	/// The staged archive of `podkit up`, named by its SHA-256.
	Upload { path: &'a str, sha256: &'a str },
}

/// Fetches and builds a git or upload source; returns the image tag and, for git, the commit.
async fn build_from_code(
	ctx: &Ctx,
	podman: &Podman,
	spec: &DeploySpec,
	tx: &mpsc::Sender<Event>,
) -> Result<(String, Option<String>), String> {
	let (code, build, options) = match &spec.source {
		Source::Git {
			repo_url,
			git_ref,
			commit,
			auth,
			build,
			options,
		} => (
			Code::Git {
				repo_url,
				git_ref,
				commit: commit.as_deref(),
				auth,
			},
			build,
			options,
		),
		Source::Upload {
			path,
			sha256,
			build,
			options,
		} => (Code::Upload { path, sha256 }, build, options),
		Source::Image { .. } => return Err("not a source to build".to_string()),
	};
	let git = matches!(code, Code::Git { .. });
	let (tag, commit_sha) =
		build_image_from(ctx, podman, &spec.service, (code, build), options, tx).await?;
	Ok((tag, git.then_some(commit_sha)))
}

/// Fetches `code` and builds it into `podkit-<service>:<short revision>`; returns the tag and
/// the revision (the commit, or the archive's SHA-256). Shared by a deploy and by a build on a
/// build server.
pub(crate) async fn build_image_from(
	ctx: &Ctx,
	podman: &Podman,
	service: &str,
	(code, build): (Code<'_>, &proto::Build),
	options: &proto::BuildOptions,
	tx: &mpsc::Sender<Event>,
) -> Result<(String, String), String> {
	let work_root = ctx.data_dir.join("work");
	let work = crate::work::create(&work_root)
		.await
		.map_err(|e| format!("cannot create workspace in {}: {e}", work_root.display()))?;

	phase(tx, Phase::Cloning).await?;
	let prepared = match code {
		Code::Git {
			repo_url,
			git_ref,
			commit,
			auth,
		} => {
			log(tx, Stream::System, format!("cloning {git_ref}")).await?;
			source::prepare(
				work.path(),
				&ctx.data_dir,
				repo_url,
				(git_ref, commit),
				auth,
				build,
				options.private_git_allowed(),
			)
			.await
		}
		Code::Upload { path, sha256 } => {
			log(tx, Stream::System, "unpacking the uploaded archive").await?;
			let archive = crate::bundle::staged(ctx, path)?;
			crate::bundle::touch(&archive);
			source::prepare_upload(work.path(), &archive, sha256, build).await
		}
	}
	.map_err(|e| e.to_string())?;
	let short = &prepared.commit_sha[..prepared.commit_sha.len().min(12)];
	log(tx, Stream::System, format!("source {short}")).await?;

	phase(tx, Phase::Building).await?;
	let tag = format!("podkit-{service}:{short}");
	if !options.cache {
		log(tx, Stream::System, "build cache is off for this app").await?;
	}
	if options.cpu_cores.is_some() || options.memory_bytes.is_some() {
		log(
			tx,
			Stream::System,
			format!(
				"build limits: {} CPU, {} memory",
				options
					.cpu_cores
					.map_or_else(|| "no".to_string(), |c| format!("{c}")),
				options
					.memory_bytes
					.map_or_else(|| "no".to_string(), |b| format!("{} MB", b / 1024 / 1024)),
			),
		)
		.await?;
	}
	if prepared.railpack {
		railpack::build(podman, work.path(), &prepared.src, &tag, options, tx).await?;
	} else {
		let build_output = podman
			.build_image(&tag, &prepared.dockerfile, &prepared.context_tar, options)
			.await
			.map_err(|e| format!("image build failed: {e}"))?;
		let mut build_output = std::pin::pin!(build_output);
		while let Some(chunk) = build_output.next().await {
			let chunk = chunk.map_err(|e| format!("image build failed: {e}"))?;
			for line in chunk.lines().map(str::trim_end).filter(|l| !l.is_empty()) {
				log(tx, Stream::Stdout, line).await?;
			}
		}
	}
	if let Some(max) = options.cache_max_bytes {
		match crate::build_cache::prune(podman, max).await {
			Ok(pruned) if pruned.removed > 0 => {
				log(
					tx,
					Stream::System,
					format!(
						"build cache pruned: {} layers, {} MB freed",
						pruned.removed,
						pruned.freed_bytes / 1_000_000
					),
				)
				.await?;
			}
			Ok(_) => {}
			Err(e) => warn!(error = %e, "pruning the build cache failed"),
		}
	}
	Ok((tag, prepared.commit_sha.clone()))
}

/// Makes `reference` available locally and returns the reference to run and
/// record. After a pull that is the immutable `repo@sha256:...` form when
/// podman reports one, so a later rollback runs the bytes that were
/// deployed even if the tag has moved since.
async fn use_image(
	podman: &Podman,
	reference: &str,
	pull: bool,
	auth: Option<&RegistryAuth>,
	tx: &mpsc::Sender<Event>,
) -> Result<String, String> {
	if pull {
		log(tx, Stream::System, format!("pulling {reference}")).await?;
		let mut seen = HashSet::new();
		let mut progress = std::pin::pin!(podman.pull_image_as(reference, auth));
		while let Some(info) = progress.next().await {
			let info = info.map_err(|e| format!("image pull failed: {e}"))?;
			// Progress ticks repeat one status string; log each string once.
			if let Some(status) = info.status
				&& seen.insert(status.clone())
			{
				log(tx, Stream::System, status).await?;
			}
		}
		let digest = podman
			.inspect_image(reference)
			.await
			.ok()
			.flatten()
			.and_then(|i| i.repo_digests)
			.and_then(|d| d.into_iter().next());
		return Ok(digest.unwrap_or_else(|| reference.to_string()));
	}
	match podman.inspect_image(reference).await {
		Ok(Some(_)) => Ok(reference.to_string()),
		Ok(None) => Err(format!("image {reference} no longer exists on this server")),
		Err(e) => Err(format!("image inspect failed: {e}")),
	}
}

/// The container must stay running (and not be restarted behind our back by the
/// supervisor) for every check in the window.
async fn health_check(podman: &Podman, name: &str) -> Result<(), String> {
	let mut first_start = None;
	for attempt in 1..=HEALTH_CHECK_ATTEMPTS {
		tokio::time::sleep(HEALTH_CHECK_INTERVAL).await;
		let info = podman
			.inspect(name)
			.await
			.map_err(|e| format!("inspect failed on health check {attempt}: {e}"))?
			.ok_or_else(|| format!("container disappeared on health check {attempt}"))?;
		let state = info.state.unwrap_or_default();
		if !state.running.unwrap_or(false) {
			let status = state
				.status
				.map_or_else(|| "unknown".to_string(), |s| s.to_string());
			return Err(format!(
				"container state is {status} on health check {attempt} (exit code {})",
				state.exit_code.unwrap_or(-1)
			));
		}
		match &first_start {
			None => first_start = Some(state.started_at),
			Some(started) if *started != state.started_at => {
				return Err(format!(
					"container was restarted during health check {attempt}"
				));
			}
			Some(_) => {}
		}
	}
	Ok(())
}

/// The last log lines of each service whose newest deploy failed its health check. The failed
/// container is removed before the deploy reports, so whoever needs to know why it died (a
/// restore to a time does) reads it here. The next deploy of the service drops the entry.
fn failed_tails() -> MutexGuard<'static, HashMap<String, String>> {
	static TAILS: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Mutex::default);
	TAILS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The log tail of the service's failed deploy, if the newest one failed its health check.
pub(crate) fn failed_tail(service: &str) -> Option<String> {
	failed_tails().get(service).cloned()
}

/// Best effort: show why a container that failed its health check died.
async fn report_container_tail(
	podman: &Podman,
	service: &str,
	name: &str,
	tx: &mpsc::Sender<Event>,
) {
	let logs = podman.logs(name, Some(FAILURE_LOG_TAIL), false);
	let mut logs = std::pin::pin!(logs);
	let mut lines = Vec::new();
	while let Some(Ok(output)) = logs.next().await {
		let stream = match output {
			bollard::container::LogOutput::StdErr { .. } => Stream::Stderr,
			_ => Stream::Stdout,
		};
		for line in String::from_utf8_lossy(output.as_ref()).lines() {
			lines.push((stream, line.to_owned()));
		}
	}
	let tail: Vec<&str> = lines.iter().map(|(_, line)| line.as_str()).collect();
	failed_tails().insert(service.to_owned(), tail.join("\n"));
	for (stream, line) in lines {
		if log(tx, stream, &line).await.is_err() {
			return;
		}
	}
}

/// Removes old images of the service, keeping the newest [`KEEP_IMAGES`] and
/// every image a container still uses. Errors are only logged.
async fn prune_images(podman: &Podman, service: &str) {
	let (images, containers) = match tokio::join!(podman.service_images(service), podman.list("")) {
		(Ok(images), Ok(containers)) => (images, containers),
		(Err(e), _) | (_, Err(e)) => {
			warn!(service, error = %e, "listing images for pruning failed");
			return;
		}
	};
	let used: HashSet<String> = containers
		.iter()
		.filter_map(|c| c.image_id.as_deref())
		.map(|id| strip_digest_prefix(id).to_string())
		.collect();
	for tag in prune_candidates(&images, &used, service) {
		if let Err(e) = podman.remove_image(&tag).await {
			warn!(image = %tag, error = %e, "image prune failed");
		}
	}
}

fn strip_digest_prefix(id: &str) -> &str {
	id.strip_prefix("sha256:").unwrap_or(id)
}

/// Tags to remove from `images` (newest first): everything past the first
/// [`KEEP_IMAGES`] whose id no container uses.
fn prune_candidates(images: &[ImageSummary], used: &HashSet<String>, service: &str) -> Vec<String> {
	let prefix = format!("podkit-{service}:");
	images
		.iter()
		.skip(KEEP_IMAGES)
		.filter(|image| !used.contains(strip_digest_prefix(&image.id)))
		.flat_map(|image| image.repo_tags.iter())
		.filter(|tag| tag.starts_with(&prefix))
		.cloned()
		.collect()
}

#[cfg(test)]
mod tests {
	use super::*;
	use proto::{Ingress, Routing};

	fn spec() -> DeploySpec {
		DeploySpec {
			service: "app-1".to_string(),
			instance_id: 9,
			source: Source::Image {
				reference: "alpine:3".to_string(),
				pull: true,
				auth: None,
			},
			env: vec![("A".to_string(), "b".to_string())],
			command: None,
			container_port: Some(8080),
			routing: Some(Routing {
				http_hosts: vec!["x.example.com".to_string()],
				https_hosts: vec![],
				dns_hosts: vec![],
				paths: vec![],
				www: vec![],
				https_port: None,
				access: None,
				edge_hosts: Vec::new(),
				tunnel_hosts: Vec::new(),
				request_log: false,
			}),
			network_aliases: vec!["db".to_string()],
			volumes: vec![],
			published_ports: vec![],
			memory_bytes: None,
			cpu_cores: None,
			strategy: Strategy::Rolling,
			ingress: Ingress {
				http_port: 80,
				https_port: 443,
				acme_email: None,
				proxy: proto::Proxy::Traefik,
				acme_directory: None,
				acme_ca_file: None,
				dns: Vec::new(),
				private: None,
			},
			gpus: None,
			entrypoint: None,
			shm_bytes: None,
			stop_timeout_s: None,
			networks: Vec::new(),
			options: proto::ContainerOptions::default(),
			attach: Vec::new(),
			health: None,
			replicas: None,
			auto_update: false,
			sleep: None,
			canary: None,
			egress: None,
			predeploy: None,
		}
	}

	#[test]
	fn routed_labels_name_the_podgate_revision_of_a_deployment() {
		let labels = traefik_labels(&spec());
		assert!(labels.contains(&("podgate.revision".to_string(), "d-9".to_string())));
	}

	#[test]
	fn a_routed_service_on_podgate_retries_and_bounds_its_dial() {
		let mut s = spec();
		s.ingress.proxy = proto::Proxy::Podgate;
		let labels = traefik_labels(&s);
		let service = &s.service;
		assert_eq!(label(&labels, "podgate.dial_timeout_secs"), Some("1"));
		assert_eq!(
			label(
				&labels,
				&format!("traefik.http.middlewares.{service}-retry.retry.attempts")
			),
			Some("3")
		);
		assert_eq!(
			label(
				&labels,
				&format!("traefik.http.routers.{service}.middlewares")
			),
			Some(format!("{service}-retry").as_str())
		);

		let traefik = traefik_labels(&spec());
		assert_eq!(label(&traefik, "podgate.dial_timeout_secs"), None);
		assert!(traefik.iter().all(|(k, _)| !k.contains("-retry")));
	}

	fn sleeping_spec() -> DeploySpec {
		let mut s = spec();
		s.ingress.proxy = proto::Proxy::Podgate;
		s.sleep = Some(proto::Sleep {
			idle_secs: 300,
			wake_timeout_secs: 20,
		});
		s
	}

	#[test]
	fn a_sleeping_application_on_podgate_carries_the_scale_to_zero_labels() {
		let labels = traefik_labels(&sleeping_spec());
		assert_eq!(
			label(&labels, "podgate.scale_to_zero.idle_secs"),
			Some("300")
		);
		assert_eq!(
			label(&labels, "podgate.scale_to_zero.wake_timeout_secs"),
			Some("20")
		);
		assert_eq!(validate(&sleeping_spec()), Ok(()));
		let awake = traefik_labels(&spec());
		assert!(awake.iter().all(|(k, _)| !k.contains("scale_to_zero")));
	}

	#[test]
	fn sleeping_is_refused_where_it_cannot_work() {
		let mut traefik = sleeping_spec();
		traefik.ingress.proxy = proto::Proxy::Traefik;
		assert_eq!(
			validate(&traefik),
			Err("Sleeping when idle needs podgate on this server.".to_string())
		);
		let mut copies = sleeping_spec();
		copies.replicas = Some(proto::Replicas {
			count: 2,
			max_surge: 1,
			max_unavailable: 0,
			sticky: false,
		});
		assert_eq!(
			validate(&copies),
			Err("Sleeping when idle needs one replica.".to_string())
		);
		let mut unrouted = sleeping_spec();
		unrouted.routing = None;
		assert_eq!(
			validate(&unrouted),
			Err("Sleeping when idle needs a routed service.".to_string())
		);
		let mut impatient = sleeping_spec();
		impatient.sleep = Some(proto::Sleep {
			idle_secs: 0,
			wake_timeout_secs: 30,
		});
		assert!(validate(&impatient).is_err());
	}

	fn canary_spec() -> DeploySpec {
		let mut s = spec();
		s.ingress.proxy = proto::Proxy::Podgate;
		s.canary = Some(proto::Canary {
			step_percent: 25,
			interval_secs: 10,
			max_error_permille: 30,
		});
		s
	}

	#[test]
	fn a_canary_container_is_its_own_revision_with_the_policy_and_the_final_one_has_neither() {
		let s = canary_spec();
		let policy = s.canary.unwrap();
		let mut beside = container_spec(&s, "img", "podkit-app-1-canary-9", &[]);
		crate::canary::relabel(&mut beside.labels, &crate::canary::revision(9), &policy);
		assert_eq!(label(&beside.labels, "podgate.revision"), Some("d-9c"));
		let policy_json: serde_json::Value =
			serde_json::from_str(label(&beside.labels, "podgate.canary").unwrap()).unwrap();
		assert_eq!(
			policy_json,
			serde_json::json!({
				"revision": "d-9c", "step_percent": 25, "interval_secs": 10, "max_error_permille": 30
			})
		);
		let last = container_spec(&s, "img", "podkit-app-1-9", &[]);
		assert_eq!(label(&last.labels, "podgate.revision"), Some("d-9"));
		assert_eq!(label(&last.labels, "podgate.canary"), None);
		assert_eq!(validate(&s), Ok(()));
	}

	#[test]
	fn a_canary_is_refused_where_it_cannot_work() {
		let mut traefik = canary_spec();
		traefik.ingress.proxy = proto::Proxy::Traefik;
		assert_eq!(
			validate(&traefik),
			Err("Canary rollouts need podgate on this server.".to_string())
		);
		let mut unrouted = canary_spec();
		unrouted.routing = None;
		assert_eq!(
			validate(&unrouted),
			Err("Canary rollouts need a routed service.".to_string())
		);
		let mut recreated = canary_spec();
		recreated.strategy = Strategy::Recreate;
		assert!(validate(&recreated).unwrap_err().contains("side by side"));
		let mut asleep = canary_spec();
		asleep.sleep = Some(proto::Sleep {
			idle_secs: 300,
			wake_timeout_secs: 20,
		});
		assert_eq!(
			validate(&asleep),
			Err("Canary rollouts and sleeping when idle cannot be combined.".to_string())
		);
		for (step_percent, interval_secs, max_error_permille) in [
			(0, 10, 30),
			(101, 10, 30),
			(25, 0, 30),
			(25, 10, 0),
			(25, 10, 1001),
		] {
			let mut bad = canary_spec();
			bad.canary = Some(proto::Canary {
				step_percent,
				interval_secs,
				max_error_permille,
			});
			assert!(
				validate(&bad).is_err(),
				"{step_percent} {interval_secs} {max_error_permille}"
			);
		}
	}

	fn dns_podgate_spec(hosts: &[&str]) -> DeploySpec {
		let mut s = spec();
		s.ingress.proxy = proto::Proxy::Podgate;
		s.ingress.acme_email = Some("a@example.com".to_string());
		s.ingress.dns = vec![proto::DnsResolver {
			id: 5,
			kind: proto::DnsKind::Webhook,
			zones: vec!["example.com".to_string()],
			version: 1,
		}];
		let routing = s.routing.as_mut().unwrap();
		routing.http_hosts.clear();
		routing.dns_hosts = hosts
			.iter()
			.map(|h| proto::DnsHost {
				host: (*h).to_string(),
				provider: 5,
				cert: None,
			})
			.collect();
		s
	}

	#[test]
	fn podgate_is_asked_for_dns01_only_when_a_host_needs_it() {
		let challenge =
			|s: &DeploySpec| label(&traefik_labels(s), "podgate.tls.challenge").map(str::to_string);
		let wildcard = dns_podgate_spec(&["*.example.com"]);
		assert_eq!(challenge(&wildcard).as_deref(), Some("dns-01"));
		let labels = traefik_labels(&wildcard);
		assert!(
			labels.iter().all(|(k, _)| !k.contains(".tls.domains[")),
			"podgate has no equivalent of tls.domains"
		);
		assert_eq!(
			label(&labels, "traefik.http.routers.app-1-secure-dns5-wild.rule"),
			Some("Host(`*.example.com`)"),
			"podgate matches a wildcard with Host, and refuses the regular expression as a catch-all"
		);
		assert_eq!(
			label(&traefik_labels(&wildcard), "podgate.tls"),
			Some("acme")
		);

		let mut http01 = dns_podgate_spec(&[]);
		http01.routing.as_mut().unwrap().https_hosts = vec!["a.example.com".to_string()];
		assert_eq!(challenge(&http01), None);

		let mut path = dns_podgate_spec(&[]);
		path.routing.as_mut().unwrap().paths = vec![proto::PathRoute {
			host: "a.example.com".to_string(),
			prefix: "/api".to_string(),
			strip: false,
			provider: Some(5),
			upstream_host: None,
		}];
		assert_eq!(challenge(&path).as_deref(), Some("dns-01"));

		let mut traefik = dns_podgate_spec(&["*.example.com"]);
		traefik.ingress.proxy = proto::Proxy::Traefik;
		assert_eq!(challenge(&traefik), None);
	}

	#[test]
	fn a_podgate_dns01_application_may_route_only_hosts_inside_the_zones_and_at_most_four() {
		assert_eq!(validate(&dns_podgate_spec(&["*.example.com"])), Ok(()));
		let mut s = dns_podgate_spec(&["*.example.com"]);
		s.routing.as_mut().unwrap().http_hosts = vec!["x.1-2-3-4.sslip.io".to_string()];
		assert_eq!(
			validate(&s),
			Ok(()),
			"the generated address is only claimed over HTTP"
		);
		s.routing.as_mut().unwrap().https_hosts = vec!["x.other.org".to_string()];
		let err = validate(&s).unwrap_err();
		assert!(
			err.contains("x.other.org") && err.contains("outside the zones"),
			"{err}"
		);

		let hosts = ["a", "b", "c", "d", "e"].map(|l| format!("{l}.example.com"));
		let hosts: Vec<&str> = hosts.iter().map(String::as_str).collect();
		assert!(
			validate(&dns_podgate_spec(&hosts))
				.unwrap_err()
				.contains("at most 4")
		);
		assert_eq!(validate(&dns_podgate_spec(&hosts[..4])), Ok(()));

		let mut traefik = dns_podgate_spec(&["*.other.org"]);
		traefik.ingress.proxy = proto::Proxy::Traefik;
		assert_eq!(validate(&traefik), Ok(()));
	}

	#[test]
	fn a_user_label_cannot_claim_a_host_from_podgate() {
		let mut s = spec();
		s.options.labels = vec![("podgate.host".to_string(), "evil.example.com".to_string())];
		assert_eq!(
			validate_options(&s),
			Err(r#"label "podgate.host" is reserved"#.to_string())
		);
	}

	#[test]
	fn replica_retry_and_access_rules_share_one_middleware_chain() {
		let mut s = spec();
		s.replicas = Some(proto::Replicas {
			count: 2,
			max_surge: 1,
			max_unavailable: 0,
			sticky: false,
		});
		s.routing.as_mut().unwrap().access = Some(proto::AccessRules {
			security_headers: true,
			..proto::AccessRules::default()
		});
		let labels = traefik_labels(&s);
		let chains: Vec<&String> = labels
			.iter()
			.filter(|(k, _)| k == "traefik.http.routers.app-1.middlewares")
			.map(|(_, v)| v)
			.collect();
		assert_eq!(chains, vec!["app-1-retry,app-1-headers"]);
	}

	fn edge_spec() -> DeploySpec {
		let mut s = spec();
		s.ingress.private = Some(proto::PrivateEntry {
			host_ip: "10.0.0.7".to_string(),
			port: 8480,
		});
		s.routing.as_mut().unwrap().edge_hosts = vec![
			"shop.example.com".to_string(),
			"*.shop.example.com".to_string(),
		];
		s
	}

	#[test]
	fn every_router_of_a_logging_application_logs_and_no_router_of_another() {
		let logged = |spec: &DeploySpec| {
			traefik_labels(spec)
				.into_iter()
				.filter(|(k, _)| k.contains(".observability."))
				.collect::<Vec<_>>()
		};
		let mut s = spec();
		s.ingress.private = Some(proto::PrivateEntry {
			host_ip: "10.0.0.2".to_string(),
			port: 8480,
		});
		let routing = s.routing.as_mut().unwrap();
		routing.https_hosts = vec!["x.example.com".to_string()];
		routing.edge_hosts = vec!["x.example.com".to_string()];
		assert_eq!(logged(&s), []);
		s.routing.as_mut().unwrap().request_log = true;
		let on = |router: &str| {
			(
				format!("traefik.http.routers.{router}.observability.accesslogs"),
				"true".to_string(),
			)
		};
		let mut got = logged(&s);
		got.sort();
		assert_eq!(got, [on("app-1-edge"), on("app-1-secure"), on("app-1")]);
		s.ingress.proxy = proto::Proxy::Podgate;
		assert_eq!(logged(&s), []);
	}

	#[test]
	fn edge_hosts_get_private_routers_without_tls_and_the_plain_router_stays() {
		let labels = traefik_labels(&edge_spec());
		let get = |k: &str| label(&labels, &format!("traefik.http.routers.app-1-edge{k}"));
		assert_eq!(get(".rule"), Some("Host(`shop.example.com`)"));
		assert_eq!(get(".entrypoints"), Some("private"));
		assert_eq!(get(".service"), Some("app-1"));
		assert_eq!(get(".tls"), None);
		assert_eq!(get(".tls.certresolver"), None);
		assert_eq!(get(".middlewares"), None, "one container, no retries");
		assert_eq!(
			get("-wild.rule"),
			Some("HostRegexp(`^[^.]+\\.shop\\.example\\.com$`)")
		);
		assert_eq!(get("-wild.priority"), Some("1"));
		assert_eq!(get("-wild.entrypoints"), Some("private"));
		assert_eq!(
			label(&labels, "traefik.http.routers.app-1.rule"),
			Some("Host(`x.example.com`)")
		);
		assert_eq!(
			label(
				&labels,
				"traefik.http.services.app-1.loadbalancer.server.port"
			),
			Some("8080")
		);
	}

	#[test]
	fn replicas_retry_on_the_private_routers_with_or_without_a_plain_one() {
		for plain in [true, false] {
			let mut s = edge_spec();
			s.replicas = Some(proto::Replicas {
				count: 2,
				max_surge: 1,
				max_unavailable: 0,
				sticky: false,
			});
			if !plain {
				s.routing.as_mut().unwrap().http_hosts.clear();
			}
			let labels = traefik_labels(&s);
			for router in ["app-1-edge", "app-1-edge-wild"] {
				assert_eq!(
					label(
						&labels,
						&format!("traefik.http.routers.{router}.middlewares")
					),
					Some("app-1-retry"),
					"{router} plain={plain}"
				);
			}
			assert_eq!(
				label(
					&labels,
					"traefik.http.middlewares.app-1-retry.retry.attempts"
				),
				Some("3")
			);
			assert_eq!(
				label(&labels, "traefik.http.routers.app-1.middlewares").is_some(),
				plain
			);
		}
	}

	#[test]
	fn the_private_routers_skip_access_rules_and_redirects_which_the_edge_applies() {
		let mut s = edge_spec();
		let routing = s.routing.as_mut().unwrap();
		routing.https_hosts = vec!["shop.example.com".to_string()];
		routing.access = Some(proto::AccessRules {
			security_headers: true,
			redirect_https: true,
			..proto::AccessRules::default()
		});
		let labels = traefik_labels(&s);
		let options: Vec<&str> = labels
			.iter()
			.filter_map(|(k, _)| k.strip_prefix("traefik.http.routers.app-1-edge"))
			.collect();
		assert!(
			options.iter().all(|k| matches!(
				k.rsplit('.').next(),
				Some("rule" | "entrypoints" | "service" | "priority")
			)),
			"{options:?}"
		);
		assert_eq!(
			label(&labels, "traefik.http.routers.app-1-secure.middlewares"),
			Some("app-1-headers")
		);
	}

	#[test]
	fn validate_refuses_edge_hosts_without_a_private_entrypoint_or_with_a_bad_name() {
		assert!(validate(&edge_spec()).is_ok());
		let mut s = edge_spec();
		s.ingress.private = None;
		assert!(validate(&s).unwrap_err().contains("private entrypoint"));
		let mut s = edge_spec();
		s.ingress.proxy = proto::Proxy::Podgate;
		assert!(validate(&s).unwrap_err().contains("Traefik"));
		for host in ["a`b.example.com", "a b.example.com", "*", "a..b", ""] {
			let mut s = edge_spec();
			s.routing.as_mut().unwrap().edge_hosts = vec![host.to_string()];
			assert!(
				validate(&s).unwrap_err().contains("invalid edge host"),
				"{host:?}"
			);
		}
		let mut s = edge_spec();
		s.ingress.private.as_mut().unwrap().port = 443;
		assert!(validate(&s).unwrap_err().contains("private port"));
	}

	fn tunnel_spec() -> DeploySpec {
		let mut s = spec();
		let routing = s.routing.as_mut().unwrap();
		routing.https_hosts = vec!["shop.example.com".to_string()];
		routing.tunnel_hosts = vec!["tunnel.example.com".to_string()];
		routing.access = Some(proto::AccessRules {
			security_headers: true,
			redirect_https: true,
			..proto::AccessRules::default()
		});
		s
	}

	#[test]
	fn a_tunnel_host_is_a_router_on_the_tunnel_entrypoint_with_no_tls_and_no_redirect() {
		let labels = traefik_labels(&tunnel_spec());
		let tunnel = |k: &str| label(&labels, &format!("traefik.http.routers.app-1-tunnel{k}"));
		assert_eq!(tunnel(".rule"), Some("Host(`tunnel.example.com`)"));
		assert_eq!(tunnel(".entrypoints"), Some("tunnel"));
		assert_eq!(tunnel(".service"), Some("app-1"));
		for tls in [".tls", ".tls.certresolver"] {
			assert_eq!(tunnel(tls), None, "Cloudflare serves https: {tls}");
		}
		assert_eq!(
			tunnel(".middlewares"),
			Some("app-1-headers"),
			"the access rules still apply"
		);
		let redirect = label(&labels, "traefik.http.routers.app-1-redirect-https.rule").unwrap();
		assert!(
			redirect.contains("shop.example.com") && !redirect.contains("tunnel.example.com"),
			"{redirect}"
		);
		assert_eq!(
			label(&labels, "traefik.http.routers.app-1-secure.rule"),
			Some("Host(`shop.example.com`)"),
			"no certificate is ordered for the tunnel host"
		);
	}

	#[test]
	fn validate_refuses_tunnel_hosts_on_podgate_or_with_a_bad_name() {
		assert!(validate(&tunnel_spec()).is_ok());
		let mut s = tunnel_spec();
		s.ingress.proxy = proto::Proxy::Podgate;
		assert!(validate(&s).unwrap_err().contains("Traefik"));
		for host in ["a`b.example.com", "a b.example.com", "*.example.com", ""] {
			let mut s = tunnel_spec();
			s.routing.as_mut().unwrap().tunnel_hosts = vec![host.to_string()];
			assert!(
				validate(&s).unwrap_err().contains("invalid tunnel host"),
				"{host:?}"
			);
		}
	}

	fn nvidia_cdi() -> Cdi {
		Cdi {
			available: true,
			devices: vec!["nvidia.com/gpu".to_string()],
		}
	}

	#[test]
	fn gpu_support_checks() {
		let nvidia = GpuRequest {
			vendor: GpuVendor::Nvidia,
			devices: proto::GpuDevices::All,
		};
		let amd = GpuRequest {
			vendor: GpuVendor::Amd,
			devices: proto::GpuDevices::All,
		};
		assert!(check_gpu_support(&nvidia, &nvidia_cdi(), false).is_ok());
		let err = check_gpu_support(&nvidia, &Cdi::default(), true).unwrap_err();
		assert!(err.contains("no CDI GPU spec on this server"), "{err}");
		assert!(err.contains("docs/spikes/gpu-cdi.md"));
		// An AMD CDI spec does not help NVIDIA.
		let amd_cdi = Cdi {
			available: true,
			devices: vec!["amd.com/gpu".to_string()],
		};
		assert!(check_gpu_support(&nvidia, &amd_cdi, true).is_err());
		assert!(check_gpu_support(&amd, &Cdi::default(), true).is_ok());
		assert!(check_gpu_support(&amd, &nvidia_cdi(), false).is_err());
	}

	#[test]
	fn gpu_request_reaches_the_container_spec_and_is_validated() {
		let mut with_gpu = spec();
		with_gpu.gpus = Some(GpuRequest {
			vendor: GpuVendor::Nvidia,
			devices: proto::GpuDevices::Count(2),
		});
		assert!(validate(&with_gpu).is_ok());
		assert_eq!(
			container_spec(&with_gpu, "img", "c", &[]).gpus,
			with_gpu.gpus,
		);
		assert!(container_spec(&spec(), "img", "c", &[]).gpus.is_none());

		with_gpu.gpus = Some(GpuRequest {
			vendor: GpuVendor::Nvidia,
			devices: proto::GpuDevices::Count(0),
		});
		assert!(validate(&with_gpu).is_err());
	}

	#[test]
	fn validate_rejects_bad_specs() {
		assert!(validate(&spec()).is_ok());

		let mut bad = spec();
		bad.service = "App_1".to_string();
		assert!(validate(&bad).is_err());

		let mut bad = spec();
		bad.container_port = None;
		assert!(validate(&bad).is_err());

		let mut bad = spec();
		bad.volumes = vec![proto::VolumeMount {
			name: "data".to_string(),
			path: "/data:ro".to_string(),
			read_only: false,
			source: proto::VolumeSource::default(),
		}];
		assert!(validate(&bad).is_err());
	}

	fn attach(name: &str, aliases: &[&str]) -> proto::NetworkAttach {
		proto::NetworkAttach {
			name: name.to_string(),
			aliases: aliases.iter().map(|a| (*a).to_string()).collect(),
			internal: false,
		}
	}

	#[test]
	fn a_container_lives_on_its_environment_network_not_podkit() {
		let mut s = spec();
		s.attach = vec![
			attach("podkit-env-A", &["db"]),
			attach("podkit-net-3", &["pg"]),
		];
		let c = container_spec(&s, "alpine:3", "podkit-app-1-9", &[]);
		assert_eq!(c.network, "podkit-env-A");
		assert_eq!(c.aliases, ["db"]);
		assert_eq!(
			c.extra_networks,
			[("podkit-net-3".to_string(), vec!["pg".to_string()])]
		);
		let all: Vec<&str> = std::iter::once(c.network.as_str())
			.chain(c.extra_networks.iter().map(|(n, _)| n.as_str()))
			.collect();
		assert!(!all.contains(&"podkit"));
		assert!(!all.contains(&"podkit-env-B"));
	}

	#[test]
	fn routed_containers_name_the_network_traefik_reaches_them_on() {
		let mut s = spec();
		s.attach = vec![attach("podkit-env-A", &[])];
		let c = container_spec(&s, "alpine:3", "n", &[]);
		assert!(c.labels.contains(&(
			"traefik.docker.network".to_string(),
			"podkit-env-A".to_string()
		)));
		// Without an environment network (older servers) it is the shared one.
		let legacy = container_spec(&spec(), "alpine:3", "n", &[]);
		assert!(
			legacy
				.labels
				.contains(&("traefik.docker.network".to_string(), "podkit".to_string()))
		);
		// No routing, no label.
		s.routing = None;
		assert!(
			container_spec(&s, "alpine:3", "n", &[])
				.labels
				.iter()
				.all(|(k, _)| k != "traefik.docker.network")
		);
	}

	#[test]
	fn a_linked_stack_service_also_joins_the_environment_network() {
		let mut s = stack_spec();
		s.attach = vec![attach("podkit-env-A", &["stack-db"])];
		let c = container_spec(&s, "postgres:17", "n", &[]);
		assert_eq!(c.network, "podkit-stack-7");
		assert_eq!(
			c.extra_networks,
			[("podkit-env-A".to_string(), vec!["stack-db".to_string()])]
		);
	}

	#[test]
	fn attached_networks_are_validated() {
		let bad = |network: &str| {
			let mut s = spec();
			s.attach = vec![attach(network, &[])];
			validate_options(&s).is_err()
		};
		for name in ["podkit", "host", "bridge", "a/b", ""] {
			assert!(bad(name), "{name}");
		}
		assert!(!bad("podkit-env-1"));
		assert!(!bad("imported_net"));
		let mut s = spec();
		s.attach = vec![attach("podkit-env-1", &["bad alias"])];
		assert!(validate_options(&s).is_err());
	}

	#[test]
	fn an_mcp_bridge_replaces_the_entrypoint_and_mounts_the_agent() {
		let mut s = spec();
		s.options.mcp_bridge = Some(proto::McpBridge {
			port: 8080,
			path: "/mcp".to_string(),
			command: vec!["node".to_string(), "server.js".to_string()],
		});
		assert!(validate(&s).is_ok());
		let c = container_spec(&s, "img", "n", &[]);
		let entrypoint = c.entrypoint.unwrap();
		assert_eq!(
			entrypoint,
			[
				"/podkit-agent",
				"--mcp-bridge",
				"--listen=0.0.0.0:8080",
				"--path=/mcp",
				"--",
				"node",
				"server.js"
			]
		);
		assert!(c.command.is_none());
		assert!(c.binds.iter().any(|b| b.ends_with(":/podkit-agent:ro")));

		let mut bad = s.clone();
		bad.entrypoint = Some(vec!["x".to_string()]);
		assert!(validate(&bad).is_err(), "the bridge owns the entrypoint");
		for edit in [
			(|b: &mut proto::McpBridge| b.port = 0) as fn(&mut proto::McpBridge),
			|b| b.path = "mcp".to_string(),
			|b| b.path = "/a b".to_string(),
		] {
			let mut bad = s.clone();
			edit(bad.options.mcp_bridge.as_mut().unwrap());
			assert!(validate(&bad).is_err());
		}
	}

	#[test]
	fn container_spec_carries_routing_and_volumes() {
		let mut s = spec();
		s.volumes = vec![proto::VolumeMount {
			name: "data".to_string(),
			path: "/var/lib/data".to_string(),
			read_only: false,
			source: proto::VolumeSource::default(),
		}];
		let c = container_spec(&s, "alpine:3", "podkit-app-1-9", &[]);
		assert_eq!(c.binds, ["data:/var/lib/data"]);
		assert_eq!(c.network, "podkit");
		assert!(
			c.labels
				.contains(&("podkit.service".to_string(), "app-1".to_string()))
		);
		assert!(
			c.labels
				.iter()
				.any(|(k, _)| k == "traefik.http.routers.app-1.rule")
		);
	}

	#[test]
	fn container_spec_attaches_access_middlewares_and_validate_refuses_bad_rules() {
		let mut s = spec();
		s.routing.as_mut().unwrap().access = Some(proto::AccessRules {
			allow: vec!["10.0.0.0/8".to_string()],
			basic_auth: vec!["ann:$2y$10$abcdefghij".to_string()],
			security_headers: true,
			..Default::default()
		});
		assert!(validate(&s).is_ok());
		let c = container_spec(&s, "alpine:3", "podkit-app-1-9", &[]);
		assert!(c.labels.contains(&(
			"traefik.http.routers.app-1.middlewares".to_string(),
			"app-1-allow,app-1-auth,app-1-headers".to_string()
		)));
		for edit in [
			(|a: &mut proto::AccessRules| a.allow = vec!["nope".to_string()]) as fn(&mut _),
			|a| a.basic_auth = vec!["ann:plain".to_string()],
			|a| a.basic_auth = vec!["a,b:$2y$x".to_string()],
			|a| a.rate_average = Some(0),
		] {
			let mut bad = s.clone();
			edit(bad.routing.as_mut().unwrap().access.as_mut().unwrap());
			assert!(validate(&bad).is_err());
		}
	}

	fn label<'a>(labels: &'a [(String, String)], key: &str) -> Option<&'a str> {
		labels
			.iter()
			.find(|(k, _)| k == key)
			.map(|(_, v)| v.as_str())
	}

	#[test]
	fn redirects_turn_into_regex_scheme_and_www_middlewares_and_routers() {
		let mut s = spec();
		let routing = s.routing.as_mut().unwrap();
		routing.https_hosts = vec![
			"example.com".to_string(),
			"www.shop.example.com".to_string(),
		];
		routing.https_port = Some(8443);
		routing.www = vec![
			proto::WwwRedirect {
				from: "www.example.com".to_string(),
				to: "example.com".to_string(),
			},
			proto::WwwRedirect {
				from: "shop.example.com".to_string(),
				to: "www.shop.example.com".to_string(),
			},
		];
		routing.access = Some(proto::AccessRules {
			redirect_https: true,
			redirect_www: true,
			redirect_permanent: true,
			redirect_rules: vec![proto::RegexRedirect {
				regex: "^https://example.com/old/(.*)".to_string(),
				replacement: "https://example.com/new/${1}".to_string(),
			}],
			..Default::default()
		});
		assert!(validate(&s).is_ok());
		let labels = traefik_labels(&s);
		let key = |k: &str| label(&labels, &format!("traefik.http.{k}"));
		// A regex redirect runs first on every router that serves the application.
		assert_eq!(
			key("middlewares.app-1-redir0.redirectregex.regex"),
			Some("^https://example.com/old/(.*)")
		);
		assert_eq!(
			key("middlewares.app-1-redir0.redirectregex.permanent"),
			Some("true")
		);
		assert_eq!(key("routers.app-1.middlewares"), Some("app-1-redir0"));
		assert_eq!(
			key("routers.app-1-secure.middlewares"),
			Some("app-1-redir0")
		);
		// HTTP goes to HTTPS on the port the ingress listens on, for the hosts and their
		// counterparts.
		assert_eq!(key("routers.app-1-redirect-https.entrypoints"), Some("web"));
		assert_eq!(
			key("routers.app-1-redirect-https.rule"),
			Some(
				"Host(`example.com`) || Host(`www.shop.example.com`) || Host(`www.example.com`) || Host(`shop.example.com`)"
			)
		);
		assert_eq!(
			key("middlewares.app-1-https.redirectscheme.scheme"),
			Some("https")
		);
		assert_eq!(
			key("middlewares.app-1-https.redirectscheme.port"),
			Some("8443")
		);
		// The other spelling of each host is a router that sends to the host.
		assert_eq!(
			key("routers.app-1-secure-alt0.rule"),
			Some("Host(`www.example.com`)")
		);
		assert_eq!(
			key("routers.app-1-secure-alt0.tls.certresolver"),
			Some("le")
		);
		assert_eq!(
			key("middlewares.app-1-alt0.redirectregex.replacement"),
			Some("https://example.com:8443${1}")
		);
		assert_eq!(
			key("routers.app-1-secure-alt1.rule"),
			Some("Host(`shop.example.com`)")
		);
		assert_eq!(
			key("middlewares.app-1-alt1.redirectregex.replacement"),
			Some("https://www.shop.example.com:8443${1}")
		);
		// Without the switches there is none of it, and a temporary redirect says so.
		let routing = s.routing.as_mut().unwrap();
		let access = routing.access.as_mut().unwrap();
		access.redirect_https = false;
		access.redirect_www = false;
		access.redirect_permanent = false;
		let labels = traefik_labels(&s);
		assert!(
			!labels
				.iter()
				.any(|(k, _)| k.contains("-alt") || k.contains("redirect-https"))
		);
		assert_eq!(
			label(
				&labels,
				"traefik.http.middlewares.app-1-redir0.redirectregex.permanent"
			),
			Some("false")
		);
	}

	#[test]
	fn validate_refuses_a_www_name_that_is_not_the_other_spelling_of_a_custom_domain() {
		let www = |from: &str, to: &str| {
			let mut s = spec();
			let routing = s.routing.as_mut().unwrap();
			routing.https_hosts = vec!["example.com".to_string(), "www.other.com".to_string()];
			routing.www = vec![proto::WwwRedirect {
				from: from.to_string(),
				to: to.to_string(),
			}];
			validate(&s)
		};
		assert!(www("www.example.com", "example.com").is_ok());
		assert!(www("other.com", "www.other.com").is_ok());
		// Somebody else's name, a name that is not its spelling, a destination that is not a
		// custom domain, a name the service already serves, and a wildcard.
		assert!(www("victim.example.org", "example.com").is_err());
		assert!(www("www.example.com", "other.org").is_err());
		assert!(www("www.example.com", "x.example.com").is_err());
		assert!(www("x.example.com", "x.example.com").is_err());
		assert!(www("*.example.com", "example.com").is_err());
	}

	#[test]
	fn custom_headers_are_one_middleware_after_the_security_headers() {
		let mut s = spec();
		s.routing.as_mut().unwrap().access = Some(proto::AccessRules {
			security_headers: true,
			request_headers: [("X-Forwarded-Team".to_string(), "blue".to_string())].into(),
			response_headers: [
				("X-Robots-Tag".to_string(), "noindex".to_string()),
				("Server".to_string(), String::new()),
			]
			.into(),
			..Default::default()
		});
		assert!(validate(&s).is_ok());
		let labels = traefik_labels(&s);
		let key = |k: &str| {
			label(
				&labels,
				&format!("traefik.http.middlewares.app-1-custom.headers.{k}"),
			)
		};
		assert_eq!(key("customrequestheaders.X-Forwarded-Team"), Some("blue"));
		assert_eq!(key("customresponseheaders.X-Robots-Tag"), Some("noindex"));
		assert_eq!(
			key("customresponseheaders.Server"),
			Some(""),
			"an empty value removes it"
		);
		assert_eq!(
			label(&labels, "traefik.http.routers.app-1.middlewares"),
			Some("app-1-headers,app-1-custom")
		);
	}

	#[test]
	fn raw_labels_are_added_last_and_the_rules_that_break_out_are_refused() {
		let mut s = spec();
		s.routing.as_mut().unwrap().access = Some(proto::AccessRules {
			security_headers: true,
			raw_labels: vec![
				"traefik.http.middlewares.app-1-raw-cors.headers.accesscontrolalloworiginlist=https://a.example.com".to_string(),
				"traefik.http.routers.app-1.middlewares=app-1-raw-cors".to_string(),
			],
			..Default::default()
		});
		assert!(validate(&s).is_ok());
		let labels = traefik_labels(&s);
		assert_eq!(
			label(
				&labels,
				"traefik.http.middlewares.app-1-raw-cors.headers.accesscontrolalloworiginlist"
			),
			Some("https://a.example.com")
		);
		assert_eq!(
			label(&labels, "traefik.http.routers.app-1.middlewares"),
			Some("app-1-headers,app-1-raw-cors"),
			"joins the chain, after the other middlewares"
		);
		// A router the deploy does not write, here the HTTPS one of a host the service lacks.
		let mut unwritten = s.clone();
		unwritten
			.routing
			.as_mut()
			.unwrap()
			.access
			.as_mut()
			.unwrap()
			.raw_labels
			.push("traefik.http.routers.app-1-secure.middlewares=app-1-raw-cors".to_string());
		assert!(
			validate(&unwritten).is_err(),
			"no https_hosts, so no app-1-secure router"
		);
		for bad in [
			"traefik.http.routers.app-2.middlewares=app-1-raw-cors",
			"traefik.http.routers.app-1.rule=Host(`other.example.com`)",
			"traefik.http.services.app-1.loadbalancer.server.url=http://10.0.0.1",
			"traefik.http.middlewares.app-2-raw-x.headers.frameDeny=true",
		] {
			let mut worse = s.clone();
			worse
				.routing
				.as_mut()
				.unwrap()
				.access
				.as_mut()
				.unwrap()
				.raw_labels
				.push(bad.to_string());
			assert!(validate(&worse).is_err(), "{bad}");
		}
	}

	#[test]
	fn validate_refuses_bad_redirects_and_headers() {
		let base = {
			let mut s = spec();
			s.routing.as_mut().unwrap().access = Some(proto::AccessRules::default());
			s
		};
		let edits: [fn(&mut proto::AccessRules); 6] = [
			|a| {
				a.redirect_rules = vec![proto::RegexRedirect {
					regex: "(".into(),
					replacement: "x".into(),
				}];
			},
			|a| {
				a.redirect_rules = vec![proto::RegexRedirect {
					regex: "a".into(),
					replacement: String::new(),
				}];
			},
			|a| {
				a.redirect_rules = (0..11)
					.map(|i| proto::RegexRedirect {
						regex: format!("^{i}"),
						replacement: "x".into(),
					})
					.collect();
			},
			|a| {
				a.request_headers = [("Host".to_string(), "x".to_string())].into();
			},
			|a| {
				a.response_headers = [("X.A".to_string(), "x".to_string())].into();
			},
			|a| {
				a.response_headers = (0..21)
					.map(|i| (format!("X-{i}"), "v".to_string()))
					.collect();
			},
		];
		for edit in edits {
			let mut bad = base.clone();
			edit(bad.routing.as_mut().unwrap().access.as_mut().unwrap());
			assert!(validate(&bad).is_err());
		}
	}

	fn image(id: &str, tag: &str) -> ImageSummary {
		ImageSummary {
			id: id.to_string(),
			repo_tags: vec![tag.to_string()],
			..Default::default()
		}
	}

	#[test]
	fn prune_keeps_newest_three_and_used() {
		let images: Vec<ImageSummary> = (1..=6)
			.map(|n| image(&format!("sha256:{n}"), &format!("podkit-app-1:{n}")))
			.collect();
		let used = HashSet::from(["5".to_string()]);
		assert_eq!(
			prune_candidates(&images, &used, "app-1"),
			["podkit-app-1:4", "podkit-app-1:6"]
		);
	}

	/// An application that routes `/{prefix}` of `shop.example.com`, and the whole host when
	/// `root`, with HTTP sent to HTTPS.
	fn shared_host_spec(id: u8, prefix: &str, root: bool, proxy: proto::Proxy) -> DeploySpec {
		let mut s = spec();
		s.service = format!("app-{id}");
		s.ingress.proxy = proxy;
		s.ingress.acme_email = Some("a@example.com".to_string());
		let routing = s.routing.as_mut().unwrap();
		routing.http_hosts.clear();
		if root {
			routing.https_hosts = vec!["shop.example.com".to_string()];
		}
		routing.paths = vec![proto::PathRoute {
			host: "shop.example.com".to_string(),
			prefix: prefix.to_string(),
			strip: false,
			provider: None,
			upstream_host: None,
		}];
		routing.access = Some(proto::AccessRules {
			redirect_https: true,
			..proto::AccessRules::default()
		});
		s
	}

	#[test]
	fn applications_sharing_a_host_by_path_have_no_redirect_router_in_common_on_either_proxy() {
		for proxy in [proto::Proxy::Traefik, proto::Proxy::Podgate] {
			let mut web_rules: Vec<String> = Vec::new();
			for s in [
				shared_host_spec(1, "/a", false, proxy),
				shared_host_spec(2, "/b", false, proxy),
				shared_host_spec(3, "/c", true, proxy),
			] {
				assert!(validate(&s).is_ok());
				for (k, v) in traefik_labels(&s) {
					if k.starts_with("traefik.http.routers.")
						&& k.rsplit('.').next() == Some("rule")
						&& k.contains("-redirect-")
					{
						web_rules.push(v);
					}
				}
			}
			assert_eq!(
				web_rules,
				[
					"Host(`shop.example.com`) && (Path(`/a`) || PathPrefix(`/a/`))",
					"Host(`shop.example.com`) && (Path(`/b`) || PathPrefix(`/b/`))",
					"Host(`shop.example.com`)",
					"Host(`shop.example.com`) && (Path(`/c`) || PathPrefix(`/c/`))",
				],
				"{proxy:?}: every path has its own redirect router and the root of the host one, once"
			);
		}
	}

	#[test]
	fn a_path_route_runs_the_retry_and_access_middlewares_before_stripping_the_prefix() {
		let mut s = spec();
		s.replicas = Some(proto::Replicas {
			count: 2,
			max_surge: 1,
			max_unavailable: 0,
			sticky: false,
		});
		s.routing.as_mut().unwrap().access = Some(proto::AccessRules {
			security_headers: true,
			..proto::AccessRules::default()
		});
		s.routing.as_mut().unwrap().paths = vec![proto::PathRoute {
			host: "shop.example.com".to_string(),
			prefix: "/api".to_string(),
			strip: true,
			provider: None,
			upstream_host: None,
		}];
		let labels = traefik_labels(&s);
		let chain: Vec<&str> = labels
			.iter()
			.filter(|(k, _)| k == "traefik.http.routers.app-1-secure-path0.middlewares")
			.map(|(_, v)| v.as_str())
			.collect();
		assert_eq!(
			chain,
			["app-1-retry,app-1-headers,app-1-secure-path0-strip"],
			"one label, strip last"
		);
	}

	#[test]
	fn replicas_every_copy_carries_the_same_routing_labels() {
		let mut s = spec();
		s.replicas = Some(proto::Replicas {
			count: 3,
			max_surge: 1,
			max_unavailable: 0,
			sticky: false,
		});
		assert!(validate(&s).is_ok());
		let labels = |name: &str| container_spec(&s, "img", name, &[]).labels;
		// One Traefik service, so the containers are its servers and are balanced round
		// robin; their names differ.
		assert_eq!(labels("podkit-app-1-9"), labels("podkit-app-1-9-r2"));
		assert!(labels("c").contains(&(
			"traefik.http.services.app-1.loadbalancer.server.port".to_string(),
			"8080".to_string()
		)));
		assert!(
			!labels("c")
				.iter()
				.any(|(k, _)| k.contains("loadbalancer.sticky"))
		);
		// A request that reaches a dead replica is retried on another one.
		let get = |key: &str| {
			labels("c")
				.into_iter()
				.find(|(k, _)| k == key)
				.map(|(_, v)| v)
		};
		assert_eq!(
			get("traefik.http.routers.app-1.middlewares").as_deref(),
			Some("app-1-retry")
		);
		assert!(get("traefik.http.middlewares.app-1-retry.retry.attempts").is_some());
		// A single container has no other replica to retry on, and keeps its labels as they were.
		s.replicas = None;
		assert!(
			!container_spec(&s, "img", "c", &[])
				.labels
				.iter()
				.any(|(k, _)| k.contains("retry"))
		);
	}

	#[test]
	fn replicas_sticky_sessions_add_the_cookie_labels() {
		let mut s = spec();
		s.replicas = Some(proto::Replicas {
			count: 2,
			max_surge: 1,
			max_unavailable: 0,
			sticky: true,
		});
		let labels = container_spec(&s, "img", "c", &[]).labels;
		let get = |key: &str| {
			labels
				.iter()
				.find(|(k, _)| k == key)
				.map(|(_, v)| v.as_str())
		};
		let base = "traefik.http.services.app-1.loadbalancer.sticky.cookie";
		assert_eq!(get(&format!("{base}.name")), Some("podkit-app-1"));
		assert_eq!(get(&format!("{base}.httponly")), Some("true"));
		assert_eq!(get(&format!("{base}.samesite")), Some("lax"));
		// A service off the ingress has no cookie to set.
		s.routing = None;
		assert!(validate(&s).is_err());
	}

	#[test]
	fn replicas_out_of_range_are_refused_before_anything_starts() {
		let mut s = spec();
		s.replicas = Some(proto::Replicas {
			count: 11,
			max_surge: 1,
			max_unavailable: 0,
			sticky: false,
		});
		assert!(validate(&s).is_err());
	}

	fn gate() -> proto::HealthGate {
		proto::HealthGate {
			check: proto::HealthCheck::Http {
				path: "/up".to_string(),
				status: 200,
				port: 8080,
			},
			interval_ms: 2000,
			timeout_ms: 1000,
			retries: 2,
			start_period_ms: 0,
			gate_timeout_s: 30,
			drain_s: 7,
		}
	}

	#[test]
	fn health_gate_becomes_a_podman_healthcheck_on_the_container() {
		let mut gated = spec();
		gated.health = Some(gate());
		assert!(validate(&gated).is_ok());
		let container = container_spec(&gated, "img", "c", &[]);
		let check = container.options.healthcheck.expect("healthcheck");
		assert_eq!(check.test[1], crate::health::PROBE_PATH);
		assert_eq!(check.interval_ms, Some(2000));
		assert_eq!(check.retries, Some(2));
		// Without a gate the container has no check of its own.
		assert!(
			container_spec(&spec(), "img", "c", &[])
				.options
				.healthcheck
				.is_none()
		);
		// A gate that cannot run is refused before anything is started.
		gated.health.as_mut().unwrap().gate_timeout_s = 0;
		assert!(validate(&gated).is_err());
	}

	#[test]
	fn health_gate_old_container_stays_until_the_new_one_took_over() {
		// Rolling: the old container is kept, so a failed gate leaves it serving.
		assert!(!retires_first(
			Strategy::Rolling,
			"podkit-app-1-8",
			"podkit-app-1-9"
		));
		// Recreate frees the volume first; a leftover with the same name always goes.
		assert!(retires_first(
			Strategy::Recreate,
			"podkit-app-1-8",
			"podkit-app-1-9"
		));
		assert!(retires_first(
			Strategy::Rolling,
			"podkit-app-1-9",
			"podkit-app-1-9"
		));
	}

	#[test]
	fn auto_update_labels_the_container_for_podkit_and_not_for_podman() {
		let has = |s: &DeploySpec| {
			container_spec(s, "img", "n", &[])
				.labels
				.iter()
				.any(|(k, v)| k == AUTO_UPDATE_LABEL && v == "registry")
		};
		let mut s = spec();
		assert!(!has(&s));
		s.auto_update = true;
		assert!(has(&s));
		assert!(
			!container_spec(&s, "img", "n", &[])
				.labels
				.iter()
				.any(|(k, _)| k.starts_with("io.containers.autoupdate")),
			"podman's own auto-update must not act on podkit's containers"
		);
	}

	#[test]
	fn health_gate_drain_comes_from_the_spec() {
		let mut gated = spec();
		assert_eq!(drain_delay(&gated), SWAP_DELAY);
		gated.health = Some(gate());
		assert_eq!(drain_delay(&gated), Duration::from_secs(7));
	}

	fn stack_spec() -> DeploySpec {
		let mut spec = spec();
		spec.service = "stack-7-db".to_string();
		spec.routing = None;
		spec.container_port = None;
		spec.network_aliases = Vec::new();
		spec.networks = vec!["podkit-stack-7".to_string()];
		spec.options.isolated = true;
		spec.options.net_aliases = vec!["db".to_string()];
		spec
	}

	#[test]
	fn stack_isolated_container_lives_on_the_stack_network_only() {
		let c = container_spec(&stack_spec(), "postgres:17", "podkit-stack-7-db-1", &[]);
		assert_eq!(c.network, "podkit-stack-7");
		assert_eq!(c.aliases, ["db"]);
		assert!(c.extra_networks.is_empty());
	}

	#[test]
	fn stack_routed_container_joins_podkit_first_and_then_the_stack_network() {
		let mut spec = stack_spec();
		spec.options.isolated = false;
		spec.network_aliases = vec!["podkit-stack-7-app".to_string()];
		spec.options.net_aliases = vec!["app".to_string()];
		let c = container_spec(&spec, "app:1", "podkit-stack-7-app-1", &[]);
		assert_eq!(c.network, "podkit");
		assert_eq!(
			c.aliases,
			["podkit-stack-7-app"],
			"unique on the shared network"
		);
		assert_eq!(
			c.extra_networks,
			[("podkit-stack-7".to_string(), vec!["app".to_string()])],
			"the compose name only resolves on the stack network"
		);
	}

	#[test]
	fn stack_ports_keep_their_protocol_and_host_address() {
		let mut spec = stack_spec();
		spec.published_ports = vec![
			proto::PublishedPort::tcp(8080, 80),
			proto::PublishedPort {
				host: 5353,
				container: 53,
				protocol: proto::Protocol::Udp,
				host_ip: Some("127.0.0.1".to_string()),
			},
		];
		let c = container_spec(&spec, "x", "n", &[]);
		assert_eq!(c.published_ports, spec.published_ports);
	}

	#[test]
	fn stack_file_mounts_are_bound_read_only_after_the_volumes() {
		let mut spec = stack_spec();
		spec.volumes = vec![proto::VolumeMount {
			name: "podkit-stack-7-data".to_string(),
			path: "/data".to_string(),
			read_only: false,
			source: proto::VolumeSource::default(),
		}];
		let files = vec!["/agent/stack-files/stack-7-db/ab-app.conf:/etc/app.conf:ro".to_string()];
		let c = container_spec(&spec, "x", "n", &files);
		assert_eq!(
			c.binds,
			[
				"podkit-stack-7-data:/data",
				"/agent/stack-files/stack-7-db/ab-app.conf:/etc/app.conf:ro"
			]
		);
	}

	#[test]
	fn stack_options_are_validated() {
		assert!(validate(&stack_spec()).is_ok());
		let bad = |edit: fn(&mut DeploySpec)| {
			let mut spec = stack_spec();
			edit(&mut spec);
			validate(&spec).unwrap_err()
		};
		// Only stack networks may be joined: never `podkit` or the host's own.
		assert!(bad(|s| s.networks = vec!["podkit".into()]).contains("network"));
		assert!(bad(|s| s.networks = vec!["bridge".into()]).contains("network"));
		assert!(bad(|s| s.networks = vec!["podkit-stack-7/../x".into()]).contains("network"));
		assert!(bad(|s| s.networks.clear()).contains("isolated"));
		assert!(
			bad(|s| {
				s.routing = Some(proto::Routing {
					http_hosts: vec!["a.example.com".into()],
					https_hosts: vec![],
					dns_hosts: vec![],
					paths: vec![],
					www: vec![],
					https_port: None,
					access: None,
					edge_hosts: Vec::new(),
					tunnel_hosts: Vec::new(),
					request_log: false,
				});
				s.container_port = Some(80);
			})
			.contains("isolated")
		);
		assert!(bad(|s| s.options.net_aliases = vec!["bad alias".into()]).contains("alias"));
		for cap in ["SYS_ADMIN", "cap_sys_module", "ALL", "CAP_SYS_PTRACE"] {
			let mut spec = stack_spec();
			spec.options.cap_add = vec![cap.to_string()];
			assert!(
				validate(&spec).unwrap_err().contains("not allowed"),
				"{cap}"
			);
		}
		let mut spec = stack_spec();
		spec.options.cap_add = vec!["NET_BIND_SERVICE".to_string()];
		assert!(validate(&spec).is_ok());
		assert!(
			bad(|s| s.options.labels = vec![("traefik.enable".into(), "true".into())])
				.contains("reserved")
		);
		assert!(bad(|s| s.options.tmpfs = vec!["tmp".into()]).contains("tmpfs"));
		assert!(
			bad(|s| {
				s.options.files = vec![proto::FileMount {
					path: "etc/app.conf".into(),
					content: String::new(),
				}];
			})
			.contains("file mount")
		);
	}

	#[tokio::test]
	async fn stack_files_are_written_under_the_data_dir_and_changes_get_a_new_name() {
		let dir = tempfile::tempdir().unwrap();
		let mut spec = stack_spec();
		spec.options.files = vec![proto::FileMount {
			path: "/etc/app/app.conf".to_string(),
			content: "listen 80;".to_string(),
		}];
		let first = write_files(dir.path(), &spec).await.unwrap();
		assert_eq!(first.len(), 1);
		let (host, rest) = first[0].split_once(':').unwrap();
		assert_eq!(rest, "/etc/app/app.conf:ro");
		assert!(
			host.starts_with(
				&dir.path()
					.join("stack-files/stack-7-db")
					.display()
					.to_string()
			)
		);
		assert_eq!(std::fs::read_to_string(host).unwrap(), "listen 80;");

		spec.options.files[0].content = "listen 8080;".to_string();
		let second = write_files(dir.path(), &spec).await.unwrap();
		assert_ne!(first, second, "a new bind for new content");
		assert_eq!(
			std::fs::read_to_string(second[0].split_once(':').unwrap().0).unwrap(),
			"listen 8080;"
		);
		assert!(
			write_files(dir.path(), &stack_spec())
				.await
				.unwrap()
				.is_empty()
		);
	}
}
