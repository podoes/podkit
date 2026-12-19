//! A canary rollout promoted while visitors keep coming.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use serde_json::json;
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::MissedTickBehavior;

use super::common::{Deployed, create_app, expect_page, local_server};
use super::containers::running;
use crate::ctx::{Ctx, until};

/// Requests per second. They carry no cookie, so every one is a new session and podgate may send
/// it to any serving revision.
const RATE: u64 = 40;
/// How long the traffic goes on after the deployment reports it runs: the last container of the
/// old release has just stopped, and podgate may still list it.
const TAIL: Duration = Duration::from_secs(15);
/// Failures the report quotes.
const QUOTED: usize = 40;

/// The local server runs podgate. An application with a canary is deployed twice, so the second
/// deploy ramps the new revision beside the first (25% of new sessions, four steps of four
/// seconds) and promotes it. Forty requests a second go to the application from before the
/// deploy until fifteen seconds after it ends; every one is answered `2xx`, the three revisions
/// (the first, the canary and the promoted one) each answered some, and only the promoted
/// container is left.
pub async fn promote_live(ctx: &Ctx) -> Result<()> {
	let server = local_server(ctx, 180).await?;
	let app = create_app(ctx, "canary", &server["id"]).await?;
	let proven = prove(ctx, &app).await;
	let deleted = app.delete(ctx).await;
	proven.and(deleted)
}

async fn prove(ctx: &Ctx, app: &Deployed) -> Result<()> {
	app.deploy(ctx).await?;
	let base = ctx.nodes.url("server", 80)?;
	expect_page(&base, app.host(), "Hostname:", 60).await?;
	let plain = Load::start(base.clone(), app.host().to_owned());
	tokio::time::sleep(Duration::from_secs(3)).await;
	let redeployed = app.deploy(ctx).await;
	tokio::time::sleep(TAIL).await;
	let plain = plain.finish().await?;
	redeployed?;
	eprintln!(
		"a plain redeploy under load: {} requests, {} failed: {:?}",
		plain.sent,
		plain.failed.len(),
		plain.failed
	);
	ctx.put(
		&app.app_path(ctx, "/canary"),
		&json!({"canary": {"step_percent": 25, "interval_secs": 4, "max_error_permille": 500}}),
	)
	.await?;

	let load = Load::start(base, app.host().to_owned());
	tokio::time::sleep(Duration::from_secs(3)).await;
	let deployed = app.deploy(ctx).await;
	eprintln!(
		"the deployment ended at +{:.1}s (unix {})",
		load.elapsed(),
		std::time::SystemTime::now()
			.duration_since(std::time::UNIX_EPOCH)
			.map_or(0, |d| d.as_secs())
	);
	tokio::time::sleep(TAIL).await;
	let tally = load.finish().await?;
	deployed?;
	if !tally.failed.is_empty() {
		podgate_log(ctx).await;
	}

	eprintln!(
		"{} requests, {} failed, answered by {:?}",
		tally.sent,
		tally.failed.len(),
		tally.hosts
	);
	ensure!(
		tally.failed.is_empty(),
		"{} of {} requests failed while the canary was promoted: {}",
		tally.failed.len(),
		tally.sent,
		tally
			.failed
			.iter()
			.take(QUOTED)
			.cloned()
			.collect::<Vec<_>>()
			.join("; ")
	);
	ensure!(
		tally.hosts.len() >= 3,
		"the first release, the canary and the promoted release did not each answer: {:?}",
		tally.hosts
	);
	until("only the promoted container runs", 60, || async {
		Ok((running(ctx, "server", &app.app).await? == 1).then_some(()))
	})
	.await
}

/// podgate's own log of the last two minutes, for the report of a failed promotion.
async fn podgate_log(ctx: &Ctx) {
	let cmd = "cd /tmp && runuser -u podkit -- env XDG_RUNTIME_DIR=/run/user/$(id -u podkit) podman logs --since 2m podkit-podgate 2>&1 | tail -150";
	match ctx.nodes.ssh("server", cmd).await {
		Ok(log) => eprintln!("podgate log:\n{log}"),
		Err(e) => eprintln!("podgate log: {e:#}"),
	}
}

/// What the traffic saw.
#[derive(Default)]
struct Tally {
	sent: usize,
	/// The `Hostname:` of every container that answered.
	hosts: BTreeSet<String>,
	/// `+<seconds since the traffic began> <what went wrong>`.
	failed: Vec<String>,
}

/// Steady traffic to one application until [`Load::finish`].
struct Load {
	started: Instant,
	stop: watch::Sender<bool>,
	task: JoinHandle<Tally>,
}

impl Load {
	fn start(base: String, host: String) -> Self {
		let started = Instant::now();
		let (stop, stopped) = watch::channel(false);
		let task = tokio::spawn(drive(base, host, started, stopped));
		Self {
			started,
			stop,
			task,
		}
	}

	fn elapsed(&self) -> f32 {
		self.started.elapsed().as_secs_f32()
	}

	/// Stop sending, wait for the answers that are due, and count.
	async fn finish(self) -> Result<Tally> {
		let _ = self.stop.send(true);
		Ok(self.task.await?)
	}
}

async fn drive(
	base: String,
	host: String,
	started: Instant,
	mut stopped: watch::Receiver<bool>,
) -> Tally {
	let client = cli::client();
	let tally = Arc::new(Mutex::new(Tally::default()));
	let mut pending = JoinSet::new();
	let mut tick = tokio::time::interval(Duration::from_millis(1000 / RATE));
	tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
	loop {
		tokio::select! {
			_ = tick.tick() => {
				let (client, base, host, tally) =
					(client.clone(), base.clone(), host.clone(), tally.clone());
				pending.spawn(async move {
					let at = started.elapsed().as_secs_f32();
					let wall = std::time::SystemTime::now()
						.duration_since(std::time::UNIX_EPOCH)
						.map_or(0, |d| d.as_secs());
					let answer = get(&client, &base, &host).await;
					let mut tally = tally.lock().unwrap();
					tally.sent += 1;
					match answer {
						Ok(name) => {
							tally.hosts.insert(name);
						}
						Err(why) => tally.failed.push(format!("+{at:.1}s (unix {wall}) {why}")),
					}
				});
			}
			_ = stopped.changed() => break,
		}
	}
	while pending.join_next().await.is_some() {}
	std::mem::take(&mut *tally.lock().unwrap())
}

/// The `Hostname:` the container that answered reports, or what went wrong.
async fn get(client: &reqwest::Client, base: &str, host: &str) -> Result<String, String> {
	let answer = client
		.get(format!("{base}/"))
		.header("host", host)
		.timeout(Duration::from_secs(10))
		.send()
		.await
		.map_err(|e| chain(&e))?;
	let status = answer.status();
	let body = answer.text().await.map_err(|e| chain(&e))?;
	if !status.is_success() {
		return Err(status.to_string());
	}
	body.lines()
		.find_map(|line| line.strip_prefix("Hostname: "))
		.map(str::to_owned)
		.ok_or_else(|| "an answer without a Hostname".to_owned())
}

/// An error and every cause under it: reqwest's own message names none of them.
fn chain(e: &dyn std::error::Error) -> String {
	let mut text = e.to_string();
	let mut source = e.source();
	while let Some(cause) = source {
		text = format!("{text}: {cause}");
		source = cause.source();
	}
	text
}
