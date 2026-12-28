//! `POST /v1/deploy`: build or pull an image, start it, wait for it to stay up,
//! then retire the previous containers of the service.
//!
//! Cancellation is dropping the future (the route does that when the client
//! disconnects), so everything created along the way is undone by [`Cleanup`]'s
//! `Drop` as well as by its explicit [`Cleanup::run`] on failure.

use proto::names;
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

mod image;
mod rollout;
mod spec;
mod validate;

pub(crate) use image::*;
pub(crate) use rollout::*;
pub use spec::*;
pub use validate::*;

const HEALTH_CHECK_ATTEMPTS: u32 = 3;
const HEALTH_CHECK_INTERVAL: Duration = Duration::from_secs(1);
/// Traefik's docker provider polls; give it time to pick the new container up.
const SWAP_DELAY: Duration = Duration::from_secs(3);
/// How long a started container may take to pass [`DeploySpec::ready`].
const READY_TIMEOUT: Duration = Duration::from_mins(2);
const READY_POLL: Duration = Duration::from_millis(250);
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

pub(crate) async fn emit(tx: &mpsc::Sender<Event>, event: Event) -> Result<(), String> {
	tx.send(event)
		.await
		.map_err(|_| "client disconnected".to_owned())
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
	let prefix = names::replica_prefix(service);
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
	if let Some(command) = &spec.ready
		&& !answers(&podman, &names[0], command, READY_TIMEOUT).await
	{
		log(
			tx,
			Stream::System,
			format!(
				"the container runs, but its readiness check did not pass within {}s; see its log",
				READY_TIMEOUT.as_secs()
			),
		)
		.await?;
	}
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

#[cfg(test)]
mod tests;
