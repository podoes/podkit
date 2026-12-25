//! The pre-deploy command: one run of `sh -c` in the new image, before any new container of
//! the service starts. The container gets the service's variables, networks, limits and egress
//! policy, and nothing else: no ports, routing labels, volumes or health check.

use proto::names;
use std::collections::VecDeque;
use std::time::Duration;

use proto::{DeploySpec, Event, Phase, PreDeploy, Stream};
use tokio::sync::mpsc;
use tracing::warn;

use crate::cron::{Container, run_container};
use crate::deploy::{log, phase};
use crate::podman::Podman;

/// Carries the service's name; what [`sweep`] finds containers by.
const LABEL: &str = "podkit.predeploy";

/// The longest a command may run.
pub const MAX_TIMEOUT_SECS: u32 = 3600;

/// One name per service, so a run never starts beside one left over from an earlier deploy:
/// the leftover is removed first.
fn container_name(service: &str) -> String {
	names::Helper::Predeploy(service).name()
}

pub(crate) fn validate(predeploy: &PreDeploy) -> Result<(), String> {
	if predeploy.command.trim().is_empty() || predeploy.command.contains('\0') {
		return Err("invalid pre-deploy command".to_owned());
	}
	if !(1..=MAX_TIMEOUT_SECS).contains(&predeploy.timeout_secs) {
		return Err("invalid pre-deploy timeout".to_owned());
	}
	Ok(())
}

/// Runs the command in `image` and waits for it. The container is gone when this returns, and
/// is removed when the future is dropped.
///
/// # Errors
/// A message with the exit code (or that it ran out of time) and the last lines of output.
pub(crate) async fn run(
	podman: &Podman,
	spec: &DeploySpec,
	image: &str,
	predeploy: &PreDeploy,
	tx: &mpsc::Sender<Event>,
) -> Result<(), String> {
	phase(tx, Phase::PreDeploy).await?;
	log(
		tx,
		Stream::System,
		format!(
			"running the pre-deploy command (at most {}s)",
			predeploy.timeout_secs
		),
	)
	.await?;
	let name = container_name(&spec.service);
	let task = Container {
		name: name.clone(),
		labels: vec![(LABEL.to_owned(), spec.service.clone())],
		image: image.to_owned(),
		auth: None,
		command: predeploy.command.clone(),
		env: spec.env.clone(),
		attach: spec.attach.clone(),
		memory_bytes: spec.memory_bytes,
		cpu_cores: spec.cpu_cores,
		volumes: Vec::new(),
		egress: spec.egress.clone().map(Box::new),
	};
	let mut tail = VecDeque::new();
	let limit = Duration::from_secs(u64::from(predeploy.timeout_secs));
	let outcome =
		tokio::time::timeout(limit, run_container(podman, task, tx, Some(&mut tail))).await;
	// The guard of a dropped run removes it in the background; this waits until it is gone.
	if let Err(e) = podman.remove(&name).await {
		warn!(container = %name, error = %e, "removing the pre-deploy container failed");
	}
	let why = match outcome {
		Ok(Ok(0)) => {
			return log(tx, Stream::System, "the pre-deploy command succeeded").await;
		}
		Ok(Ok(code)) => format!("the pre-deploy command failed with exit code {code}"),
		Ok(Err(e)) => format!("the pre-deploy command could not run: {e}"),
		Err(_) => format!(
			"the pre-deploy command ran longer than {}s and was killed",
			predeploy.timeout_secs
		),
	};
	Err(tail.into_iter().fold(why, |mut message, line| {
		message.push('\n');
		message.push_str(&line);
		message
	}))
}

/// Removes the pre-deploy containers a restart left behind: the deploy that waited on them
/// died with the agent.
pub async fn sweep(podman: &Podman) {
	let left = match podman.containers_with_labels(&[LABEL.to_owned()]).await {
		Ok(left) => left,
		Err(e) => {
			warn!(error = %e, "listing pre-deploy containers failed");
			return;
		}
	};
	for name in left.iter().filter_map(crate::podman::summary_name) {
		tracing::info!(container = %name, "removing a pre-deploy container a restart left behind");
		if let Err(e) = podman.remove(name).await {
			warn!(container = %name, error = %e, "remove failed");
		}
	}
}
