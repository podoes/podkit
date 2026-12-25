//! Sleeping when idle, waking on a request, and a redeploy of an application that sleeps.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use serde_json::json;

use super::common::{Deployed, IMAGE, create_app, expect_page, local_server};
use super::containers::running;
use crate::ctx::{Ctx, until};
use crate::remote::AS_PODKIT;

/// The local server runs podgate. An application set to sleep after 60 seconds of no requests
/// is stopped when idle and the control plane says it sleeps; a request is held, wakes it and is
/// answered; and a redeploy of the application while it sleeps runs the new version and keeps
/// the application a sleeper.
pub async fn wake_redeploy(ctx: &Ctx) -> Result<()> {
	let server = local_server(ctx, 180).await?;
	let app = create_app(ctx, "sleep", &server["id"]).await?;
	let proven = prove(ctx, &app).await;
	let deleted = app.delete(ctx).await;
	proven.and(deleted)
}

async fn prove(ctx: &Ctx, app: &Deployed) -> Result<()> {
	ctx.put(
		&app.app_path(ctx, "/sleep"),
		&json!({"sleep_after_s": 60, "wake_timeout_s": 60}),
	)
	.await?;
	app.deploy(ctx).await?;
	let base = ctx.nodes.url("server", 80)?;
	expect_page(&base, app.host(), "Hostname:", 60).await?;
	ensure!(
		running(ctx, "server", &app.app).await? == 1,
		"the application does not run"
	);

	asleep(ctx, app).await?;
	// The request is held while the container starts, then answered.
	expect_page(&base, app.host(), "Hostname:", 120).await?;
	ensure!(
		running(ctx, "server", &app.app).await? == 1,
		"the request did not wake exactly one container"
	);
	awake(ctx, app).await?;

	asleep(ctx, app).await?;
	let first = deployments(ctx, app).await?;
	app.deploy(ctx).await?;
	ensure!(
		deployments(ctx, app).await? == first + 1,
		"the redeploy of the slept application made no new deployment"
	);
	expect_page(&base, app.host(), "Hostname:", 120).await?;
	ensure!(
		running(ctx, "server", &app.app).await? == 1,
		"the redeploy left {IMAGE} not running exactly once"
	);
	awake(ctx, app).await?;
	// The new container is still a sleeper.
	asleep(ctx, app).await
}

async fn deployments(ctx: &Ctx, app: &Deployed) -> Result<usize> {
	let list = ctx.get(&app.app_path(ctx, "/deployments")).await?;
	Ok(list.as_array().map_or(0, Vec::len))
}

/// The container stopped for being idle and the control plane says the application sleeps.
async fn asleep(ctx: &Ctx, app: &Deployed) -> Result<()> {
	until("the idle application is stopped", 300, || async {
		Ok((running(ctx, "server", &app.app).await? == 0).then_some(()))
	})
	.await?;
	until(
		"the control plane shows the application asleep",
		120,
		|| async { Ok(sleeping(ctx, app).await?.then_some(())) },
	)
	.await
}

/// The control plane no longer shows the application asleep.
async fn awake(ctx: &Ctx, app: &Deployed) -> Result<()> {
	until(
		"the control plane shows the application awake",
		120,
		|| async { Ok((!sleeping(ctx, app).await?).then_some(())) },
	)
	.await
}

async fn sleeping(ctx: &Ctx, app: &Deployed) -> Result<bool> {
	Ok(ctx.get(&app.app_path(ctx, "/sleep")).await?["sleeping"] == true)
}

/// A request that waits for a sleeping application while the agent is down. The agent that
/// comes back reads the wake podgate announced while it was away from the feed, starts the
/// container, and the held request is answered. A request that waits longer than its wake
/// timeout for an agent that stays away gets the documented `503`, and the application wakes
/// once the agent is back.
pub async fn agent_restart(ctx: &Ctx) -> Result<()> {
	let server = local_server(ctx, 180).await?;
	let app = create_app(ctx, "sleep-agent", &server["id"]).await?;
	let proven = agent_away(ctx, &app).await;
	let started = agent(ctx, "start").await;
	let deleted = app.delete(ctx).await;
	proven.and(started).and(deleted)
}

async fn agent_away(ctx: &Ctx, app: &Deployed) -> Result<()> {
	let base = ctx.nodes.url("server", 80)?;
	ctx.put(
		&app.app_path(ctx, "/sleep"),
		&json!({"sleep_after_s": 60, "wake_timeout_s": 120}),
	)
	.await?;
	app.deploy(ctx).await?;
	expect_page(&base, app.host(), "Hostname:", 60).await?;
	asleep(ctx, app).await?;

	agent(ctx, "stop").await?;
	let held = tokio::spawn(request(base.clone(), app.host().to_owned(), 115));
	tokio::time::sleep(Duration::from_secs(10)).await;
	ensure!(
		!held.is_finished(),
		"the request was answered while the agent was down: {:?}",
		held.await?
	);
	ensure!(
		running(ctx, "server", &app.app).await? == 0,
		"the application started with the agent down"
	);
	agent(ctx, "start").await?;
	let (status, body, waited) = held.await??;
	ensure!(
		status == 200 && body.contains("Hostname:"),
		"the request held across the agent's restart was answered {status} after {waited:?}: {body}"
	);
	ensure!(
		running(ctx, "server", &app.app).await? == 1,
		"the held request did not wake exactly one container"
	);
	awake(ctx, app).await?;

	ctx.put(
		&app.app_path(ctx, "/sleep"),
		&json!({"sleep_after_s": 60, "wake_timeout_s": 10}),
	)
	.await?;
	app.deploy(ctx).await?;
	asleep(ctx, app).await?;
	agent(ctx, "stop").await?;
	let (status, _, waited) = request(base.clone(), app.host().to_owned(), 60).await?;
	ensure!(
		status == 503 && waited >= Duration::from_secs(8),
		"a request that waited out its 10 s wake timeout was answered {status} after {waited:?}, not 503 after 10 s"
	);
	agent(ctx, "start").await?;
	expect_page(&base, app.host(), "Hostname:", 60).await?;
	ensure!(
		running(ctx, "server", &app.app).await? == 1,
		"the request after the agent came back did not wake exactly one container"
	);
	awake(ctx, app).await
}

/// `systemctl --user <verb>` on the agent of the lab's server.
async fn agent(ctx: &Ctx, verb: &str) -> Result<()> {
	ctx.nodes
		.ssh(
			"server",
			&format!("{AS_PODKIT} systemctl --user {verb} podkit-agent.service"),
		)
		.await
		.with_context(|| format!("{verb} the agent"))
		.map(drop)
}

/// GET `/` as `host`, waiting up to `secs`: the status, the body and how long it took.
async fn request(base: String, host: String, secs: u64) -> Result<(u16, String, Duration)> {
	let start = Instant::now();
	let answer = cli::client()
		.get(format!("{base}/"))
		.header("host", host)
		.timeout(Duration::from_secs(secs))
		.send()
		.await?;
	let status = answer.status().as_u16();
	Ok((status, answer.text().await?, start.elapsed()))
}
