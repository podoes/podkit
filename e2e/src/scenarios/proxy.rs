//! Switching a server's ingress proxy against a real agent.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use super::common::{Deployed, create_app, expect_page, server_active, set_proxy};
use super::containers::{PODGATE, TRAEFIK, proxies};
use super::servers::enroll;
use crate::ctx::{Ctx, until};

const NODE: &str = "rootless";

/// `rootless` runs its agent as a user unit that restarts itself two seconds after it dies.
pub(super) const AGENT: &str = "cd /tmp && runuser -u podkit -- env XDG_RUNTIME_DIR=/run/user/$(id -u podkit) systemctl --user";

/// An application behind Traefik is reached through podgate after the server switches to it,
/// and through Traefik again after the switch back. A switch whose agent dies in the middle ends
/// at the status check that finds the agent again. A choice made while the agent is down is
/// stored with no marker, and takes effect at the next routed deploy. The server goes back to
/// the instance's proxy on every path out, with its agent running.
pub async fn switch_live(ctx: &Ctx) -> Result<()> {
	let id = enroll(ctx, NODE, "podkit", "/run/user/1000/podman/podman.sock").await?;
	server_active(ctx, NODE, 300).await?;
	let ran = run(ctx, &id).await;
	let restored = start_agent(ctx).await;
	let restored = match restored {
		Ok(()) => set_proxy(ctx, &id, Value::Null).await,
		Err(e) => Err(e),
	};
	if let (Err(_), Err(e)) = (&ran, &restored) {
		eprintln!("putting the proxy back also failed: {e:#}");
	}
	ran.and(restored)
}

async fn run(ctx: &Ctx, id: &Value) -> Result<()> {
	set_proxy(ctx, id, json!("traefik")).await?;
	let app = create_app(ctx, "proxy-switch", id).await?;
	let proven = prove(ctx, id, &app).await;
	let started = start_agent(ctx).await;
	let deleted = app.delete(ctx).await;
	proven.and(started).and(deleted)
}

async fn prove(ctx: &Ctx, id: &Value, app: &Deployed) -> Result<()> {
	app.deploy(ctx).await?;
	runs(ctx, TRAEFIK).await?;
	reach(ctx, app).await?;

	set_proxy(ctx, id, json!("podgate")).await?;
	app.deploy(ctx).await?;
	runs(ctx, PODGATE).await?;
	reach(ctx, app).await?;

	set_proxy(ctx, id, json!("traefik")).await?;
	app.deploy(ctx).await?;
	runs(ctx, TRAEFIK).await?;
	reach(ctx, app).await?;

	killed_midway(ctx, id, app).await?;
	chosen_while_down(ctx, id, app).await
}

/// The agent is killed after the switch started and before it ended. The call answers `202`
/// with why, the server stays marked, and the status check that finds the agent again ends it.
async fn killed_midway(ctx: &Ctx, id: &Value, app: &Deployed) -> Result<()> {
	let (path, body) = (proxy_path(ctx, id), json!({ "proxy": "podgate" }));
	let put = ctx.put(&path, &body);
	let kill = async {
		let deadline = Instant::now() + Duration::from_secs(60);
		while !marked(ctx, id).await? {
			ensure!(
				Instant::now() < deadline,
				"the switch never marked the server"
			);
			tokio::time::sleep(Duration::from_millis(100)).await;
		}
		ctx.nodes
			.ssh(
				NODE,
				&format!(
					"{AGENT} kill --signal=KILL podkit-agent.service && {AGENT} stop podkit-agent.service"
				),
			)
			.await
			.context("kill the agent")
	};
	let (answer, killed) = tokio::join!(put, kill);
	killed?;
	let answer = answer.context("switch to podgate")?;
	ensure!(
		answer["switching"] == true && answer["error"].is_string(),
		"the switch ended before the agent died, or did not say why it did not end: {answer}"
	);
	ensure!(
		marked(ctx, id).await?,
		"the server is not marked as switching"
	);
	failure_audited(ctx, id).await?;

	start_agent(ctx).await?;
	settled(ctx, id).await?;
	runs(ctx, PODGATE).await?;
	reach(ctx, app).await
}

/// The control plane wrote the failed switch to the audit log, for an agent that really died.
async fn failure_audited(ctx: &Ctx, id: &Value) -> Result<()> {
	let server: i64 = id
		.as_str()
		.and_then(|s| s.parse().ok())
		.or_else(|| id.as_i64())
		.context("the server id is not a number")?;
	let path = ctx.team_path("/audit?target_kind=server&action=server.ingress_proxy_failed");
	until("the failed switch is in the audit log", 30, || async {
		let page = ctx.get(&path).await?;
		Ok(page["events"]
			.as_array()
			.is_some_and(|events| {
				events
					.iter()
					.any(|e| e["target_id"].as_i64() == Some(server))
			})
			.then_some(()))
	})
	.await
}

/// The agent is down when the choice is made: the call answers `200` with neither flag, the
/// status check does not apply it, and the next deploy does.
async fn chosen_while_down(ctx: &Ctx, id: &Value, app: &Deployed) -> Result<()> {
	ctx.nodes
		.ssh(NODE, &format!("{AGENT} stop podkit-agent.service"))
		.await
		.context("stop the agent")?;
	let answer = ctx
		.put(&proxy_path(ctx, id), &json!({ "proxy": "traefik" }))
		.await
		.context("choose Traefik while the agent is down")?;
	ensure!(
		answer["switched"] == false && answer["switching"] == false,
		"the answer for an agent that is down: {answer}"
	);
	ensure!(
		!marked(ctx, id).await?,
		"a choice made while the agent is down is marked"
	);

	start_agent(ctx).await?;
	until("the server is active again", 300, || async {
		Ok((status(ctx, id).await? == "active").then_some(()))
	})
	.await?;
	// A whole status check, which would finish a marked switch.
	tokio::time::sleep(Duration::from_secs(40)).await;
	ensure!(
		!marked(ctx, id).await?,
		"the status check marked the server"
	);
	runs(ctx, PODGATE).await?;

	app.deploy(ctx).await?;
	runs(ctx, TRAEFIK).await?;
	reach(ctx, app).await
}

fn proxy_path(ctx: &Ctx, id: &Value) -> String {
	ctx.team_path(&format!("/servers/{id}/proxy"))
}

async fn server(ctx: &Ctx, id: &Value) -> Result<Value> {
	let list = ctx.get(&ctx.team_path("/servers")).await?;
	list.as_array()
		.and_then(|l| l.iter().find(|s| s["id"] == *id))
		.cloned()
		.context("the server is gone")
}

async fn status(ctx: &Ctx, id: &Value) -> Result<String> {
	Ok(server(ctx, id).await?["status"]
		.as_str()
		.unwrap_or_default()
		.to_owned())
}

/// Whether the server has a switch that has not ended.
async fn marked(ctx: &Ctx, id: &Value) -> Result<bool> {
	Ok(!server(ctx, id).await?["proxy_switch"].is_null())
}

/// Wait for the agent to answer and the mark of the switch to clear.
async fn settled(ctx: &Ctx, id: &Value) -> Result<()> {
	until("the status check ends the switch", 300, || async {
		Ok((!marked(ctx, id).await?).then_some(()))
	})
	.await
}

async fn start_agent(ctx: &Ctx) -> Result<()> {
	ctx.nodes
		.ssh(NODE, &format!("{AGENT} start podkit-agent.service"))
		.await
		.context("start the agent")
		.map(drop)
}

/// Only `proxy` runs on the node.
async fn runs(ctx: &Ctx, proxy: &str) -> Result<()> {
	until(&format!("only {proxy} runs on {NODE}"), 60, || async {
		let running = proxies(ctx, NODE).await?;
		if running == [proxy] {
			Ok(Some(()))
		} else {
			bail!("proxies running on {NODE}: {running:?}")
		}
	})
	.await
}

/// The application answers on the node's port 80, which only the running proxy holds.
async fn reach(ctx: &Ctx, app: &Deployed) -> Result<()> {
	expect_page(&ctx.nodes.url(NODE, 80)?, app.host(), "Hostname:", 120).await
}
