//! The visitor's address behind the ingress of a rootless server (`docs/trusted-proxies.md`).

use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use super::common::{Deployed, Session, create_app, server_active};
use super::proxy::AGENT;
use super::servers::enroll;
use crate::ctx::{Ctx, until};

const NODE: &str = "rootless";
const CALLER: &str = "server";
const PODMAN: &str =
	"cd /tmp && runuser -u podkit -- env XDG_RUNTIME_DIR=/run/user/$(id -u podkit) podman";
const CONF_DIR: &str = "/home/podkit/.config/containers";

/// An application on a rootless server is called from another node. Podman's default port
/// forwarder hands the ingress a container address, and the server's page says so and names the
/// setting that keeps the caller's address. With that setting in place, and every container made
/// again, the application is told the caller's address. The server goes back to the default
/// forwarder on every path out.
pub async fn rootless_client_address(ctx: &Ctx) -> Result<()> {
	let id = enroll(ctx, NODE, "podkit", "/run/user/1000/podman/podman.sock").await?;
	server_active(ctx, NODE, 300).await?;
	let proven = prove(ctx, &id).await;
	let restored = forwarder(ctx, &id, false).await;
	if let (Err(_), Err(e)) = (&proven, &restored) {
		eprintln!("putting the default forwarder back also failed: {e:#}");
	}
	proven.and(restored)
}

async fn prove(ctx: &Ctx, id: &Value) -> Result<()> {
	let session = Session::open(ctx).await?;
	let page = format!("/teams/{}/servers/{id}", ctx.team);
	until("the server's page says it is rootless", 120, || async {
		let html = session.get(&page).await?;
		Ok(
			(html.contains("Rootless Podman.") && html.contains("rootless_port_forwarder"))
				.then_some(()),
		)
	})
	.await?;

	let caller = ctx.nodes.ip(CALLER)?;
	let before = seen(ctx, id, "rootless-before").await?;
	ensure!(
		before != caller,
		"with the default forwarder the application was told the caller's address {caller}; docs/trusted-proxies.md says it is not"
	);

	forwarder(ctx, id, true).await?;
	let after = seen(ctx, id, "rootless-after").await?;
	if after != caller {
		let procs = ctx
			.nodes
			.ssh(NODE, "pgrep -a -u podkit 'pasta|pesto|rootlessport'; true")
			.await
			.unwrap_or_default();
		bail!(
			"with rootless_port_forwarder = \"pasta\" the application was told {after}, not {caller}\n{procs}"
		);
	}
	Ok(())
}

/// Deploy an application on the server, call it from `CALLER`, delete it, and return the
/// `X-Forwarded-For` the application received.
async fn seen(ctx: &Ctx, id: &Value, label: &str) -> Result<String> {
	let app = create_app(ctx, label, id).await?;
	let cmd = format!(
		"curl -fsS --max-time 10 -H 'Host: {}' http://{}/",
		app.host(),
		ctx.nodes.ip(NODE)?
	);
	let got = async {
		deploy(ctx, &app).await?;
		until("the application answers the caller", 120, || async {
			let body = ctx.nodes.ssh(CALLER, &cmd).await?;
			ensure!(body.contains("Hostname:"), "not the application: {body}");
			let line = body
				.lines()
				.find_map(|l| l.strip_prefix("X-Forwarded-For:"))
				.with_context(|| format!("the application got no X-Forwarded-For: {body}"))?;
			Ok(Some(line.trim().to_owned()))
		})
		.await
	}
	.await;
	let deleted = app.delete(ctx).await;
	let got = got?;
	deleted?;
	Ok(got)
}

/// Turn `rootless_port_forwarder = "pasta"` on or off for the `podkit` user of the node. Podman
/// reads it when the rootless network namespace is made, so the agent stops, every container is
/// removed (the ingress is made again by the next deploy), and the agent starts again.
async fn forwarder(ctx: &Ctx, id: &Value, on: bool) -> Result<()> {
	let ssh = |cmd: String| async move { ctx.nodes.ssh(NODE, &cmd).await };
	// The socket too: a client of the API service would start it again, with the old file.
	ssh(format!(
		"{AGENT} stop podkit-agent.service && {AGENT} stop podman.socket podman.service"
	))
	.await
	.context("stop the agent and the Podman API service")?;
	ssh(format!("{PODMAN} rm -af -t 2"))
		.await
		.context("remove the containers")?;
	// A stale reference count keeps the network namespace, and its pasta, across the removal
	// (seen in CI); the pause process holds the mount of it, so `system migrate` drops that too.
	ssh(format!(
		"pkill -u podkit 'pasta|aardvark-dns|rootlessport'; {PODMAN} system migrate \
		 && rm -rf /run/user/1000/containers/networks/rootless-netns"
	))
	.await
	.context("drop the rootless network namespace")?;
	until("the rootless network namespace is gone", 60, || async {
		let n = ssh("pgrep -u podkit 'pasta|rootlessport' | wc -l".to_owned()).await?;
		Ok((n.trim() == "0").then_some(()))
	})
	.await?;
	let conf = if on {
		format!(
			"mkdir -p {CONF_DIR} && printf '[network]\\nrootless_port_forwarder = \"pasta\"\\n' > {CONF_DIR}/containers.conf && chown -R podkit {CONF_DIR}"
		)
	} else {
		format!("rm -f {CONF_DIR}/containers.conf")
	};
	ssh(conf).await.context("write containers.conf")?;
	ssh(format!(
		"{AGENT} start podman.socket && {AGENT} start podkit-agent.service"
	))
	.await
	.context("start the Podman socket and the agent")?;
	until("the server answers again", 300, || async {
		let list = ctx.get(&ctx.team_path("/servers")).await?;
		let active = list
			.as_array()
			.and_then(|l| l.iter().find(|s| s["id"] == *id))
			.is_some_and(|s| s["status"] == "active");
		Ok(active.then_some(()))
	})
	.await
}

/// Deploy, and deploy again when the agent was not there for the first try: the server's agent
/// restarts after earlier scenarios, and a deployment that found it down is failed for good.
async fn deploy(ctx: &Ctx, app: &Deployed) -> Result<()> {
	let mut last = String::new();
	for _ in 0..5 {
		let id = ctx
			.post(&app.app_path(ctx, "/deployments"), &json!({}))
			.await?["id"]
			.to_string();
		let status = until("the deployment ends", 300, || async {
			let d = ctx
				.get(&app.app_path(ctx, &format!("/deployments/{id}")))
				.await?;
			Ok(match d["status"].as_str() {
				Some("running") => Some(Ok(())),
				Some(s @ ("failed" | "crashed" | "cancelled")) => {
					Some(Err(format!("deployment {s}: {}", d["error_message"])))
				}
				_ => None,
			})
		})
		.await?;
		match status {
			Ok(()) => return Ok(()),
			Err(e) => last = e,
		}
		tokio::time::sleep(Duration::from_secs(15)).await;
	}
	bail!("{last}")
}
