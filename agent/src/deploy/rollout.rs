use super::{
	Ctx, DeploySpec, Duration, Event, FAILURE_LOG_TAIL, HEALTH_CHECK_ATTEMPTS,
	HEALTH_CHECK_INTERVAL, HashMap, LazyLock, Mutex, MutexGuard, NETWORK, Phase, Podman,
	PoisonError, READY_POLL, Restart, SWAP_DELAY, Source, Strategy, Stream, StreamExt, Supervisor,
	VecDeque, container_spec, ingress, log, mpsc, phase, prune_images, sync_ingress_networks, warn,
};

/// Removes the containers this deploy created unless they were swapped in.
pub(super) struct Cleanup {
	podman: Podman,
	supervisor: Supervisor,
	containers: Vec<String>,
}

impl Cleanup {
	pub(super) fn new(ctx: &Ctx) -> Self {
		Self {
			podman: ctx.podman(),
			supervisor: ctx.supervisor.clone(),
			containers: Vec::new(),
		}
	}

	pub(super) fn arm(&mut self, name: String) {
		self.containers.push(name);
	}

	pub(super) fn disarm(&mut self) {
		self.containers.clear();
	}

	pub(super) async fn run(&mut self) {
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
pub(super) async fn retire(podman: &Podman, supervisor: &Supervisor, name: &str, graceful: bool) {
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
pub(super) async fn retire_in_turns(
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
pub(super) async fn check_started(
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
pub(super) struct Image {
	pub(super) reference: String,
	pub(super) commit_sha: Option<String>,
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
pub(super) async fn rollout(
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
pub(super) fn retires_first(strategy: Strategy, existing: &str, new_name: &str) -> bool {
	strategy == Strategy::Recreate || existing == new_name
}

/// How long the old containers keep serving once the new one has taken over.
pub(super) fn drain_delay(spec: &DeploySpec) -> Duration {
	spec.health.as_ref().map_or(SWAP_DELAY, |gate| {
		Duration::from_secs(u64::from(gate.drain_s))
	})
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

/// Whether `command` succeeds in the container within `limit`. A container that restarts
/// meanwhile is asked again.
pub(super) async fn answers(podman: &Podman, name: &str, command: &str, limit: Duration) -> bool {
	let ask = async {
		while !matches!(
			podman.exec_output(name, &["sh", "-c", command]).await,
			Ok((0, _))
		) {
			tokio::time::sleep(READY_POLL).await;
		}
	};
	tokio::time::timeout(limit, ask).await.is_ok()
}

/// The last log lines of each service whose newest deploy failed its health check. The failed
/// container is removed before the deploy reports, so whoever needs to know why it died (a
/// restore to a time does) reads it here. The next deploy of the service drops the entry.
pub(super) fn failed_tails() -> MutexGuard<'static, HashMap<String, String>> {
	static TAILS: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Mutex::default);
	TAILS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The log tail of the service's failed deploy, if the newest one failed its health check.
pub(crate) fn failed_tail(service: &str) -> Option<String> {
	failed_tails().get(service).cloned()
}

/// Best effort: show why a container that failed its health check died.
pub(super) async fn report_container_tail(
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
