//! Sandboxes on a rootless server: what `none` and `open` reach from inside, and a lifetime
//! that ends with the control plane and the agent stopped (`docs/sandboxes.md`).

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use super::common::{SHELL_IMAGE, local_server};
use super::containers::podman;
use crate::ctx::{Ctx, until};
use crate::remote::AS_PODKIT;

const NODE: &str = "server";
const LIFETIME_S: u64 = 60;

async fn create(ctx: &Ctx, server: &Value, network: &str, lifetime_s: u64) -> Result<String> {
	let made = ctx
		.post(
			&ctx.team_path("/sandboxes"),
			&json!({
				"image": SHELL_IMAGE, "server_id": server, "network": network,
				"lifetime_s": lifetime_s,
				"name": format!("e2e-{}-{network}", ctx.run_id),
			}),
		)
		.await
		.with_context(|| format!("create a sandbox with network {network}"))?;
	Ok(made["id"].to_string())
}

async fn run(ctx: &Ctx, id: &str, cmd: &str) -> Result<String> {
	let out = ctx
		.post(
			&ctx.team_path(&format!("/sandboxes/{id}/exec")),
			&json!({ "cmd": cmd, "timeout": 120 }),
		)
		.await?;
	ensure!(out["exit_code"] == 0, "{cmd}: {out}");
	Ok(out["stdout"].as_str().unwrap_or_default().to_owned())
}

/// Which of `targets` (`host port`) accept a TCP connection from inside the sandbox.
async fn reached(ctx: &Ctx, id: &str, targets: &[String]) -> Result<String> {
	let tries: Vec<String> = targets
		.iter()
		.map(|t| format!("nc -z -w5 {t} 2>/dev/null && echo '{t}'"))
		.collect();
	run(ctx, id, &format!("{}; true", tries.join("; "))).await
}

/// The server's control plane, another node's service and the host mapping.
fn private(ctx: &Ctx) -> Result<Vec<String>> {
	Ok(vec![
		format!("{} 8080", ctx.nodes.ip(NODE)?),
		format!("{} 3000", ctx.nodes.ip("forgejo")?),
		"169.254.1.2 8080".to_owned(),
	])
}

async fn networks(ctx: &Ctx, server: &Value, made: &mut Vec<String>) -> Result<()> {
	let public = "1.1.1.1 443".to_owned();
	let mut targets = private(ctx)?;
	targets.push(public.clone());

	let none = create(ctx, server, "none", 900).await?;
	made.push(none.clone());
	let who = run(ctx, &none, "id -u; ls /sys/class/net").await?;
	ensure!(
		who == "1000\nlo\n",
		"a sandbox with no network shows {who:?}"
	);
	let got = reached(ctx, &none, &targets).await?;
	ensure!(got.is_empty(), "a sandbox with no network reached {got:?}");

	let open = create(ctx, server, "open", 900).await?;
	made.push(open.clone());
	let got = reached(ctx, &open, &targets).await?;
	ensure!(
		got == format!("{public}\n"),
		"an open sandbox reached {got:?}, not the public address alone"
	);
	Ok(())
}

async fn sandbox_containers(ctx: &Ctx, id: &str) -> Result<String> {
	podman(
		ctx,
		NODE,
		&format!("ps -a --filter name=podkit-sbx-{id} --format '{{{{.State}}}}'"),
	)
	.await
}

async fn lifetime(ctx: &Ctx, server: &Value, made: &mut Vec<String>) -> Result<()> {
	let id = create(ctx, server, "none", LIFETIME_S).await?;
	made.push(id.clone());
	// Everything the sandbox's user can do to stay.
	run(
		ctx,
		&id,
		"(trap '' TERM INT HUP; setsid sleep 300 >/dev/null 2>&1 &); kill -9 1; echo tried",
	)
	.await?;
	ctx.nodes
		.ssh(
			NODE,
			&format!(
				"{AS_PODKIT} systemctl --user stop podkit-server.service podkit-agent.service"
			),
		)
		.await?;
	let ended = until(
		"the sandbox ends with nothing of podkit running",
		150,
		|| async {
			let state = sandbox_containers(ctx, &id).await?;
			Ok((state.trim() != "running").then_some(state))
		},
	)
	.await;
	let started = ctx
		.nodes
		.ssh(
			NODE,
			&format!(
				"{AS_PODKIT} systemctl --user start podkit-agent.service podkit-server.service"
			),
		)
		.await;
	ended?;
	started.context("start podkit again")?;
	until(
		"the record says expired and the container is gone",
		180,
		|| async {
			let record = ctx.get(&ctx.team_path(&format!("/sandboxes/{id}"))).await;
			let Ok(record) = record else { return Ok(None) };
			let gone = sandbox_containers(ctx, &id).await?.trim().is_empty();
			Ok((record["status"] == "expired" && gone).then_some(()))
		},
	)
	.await
}

pub async fn live(ctx: &Ctx) -> Result<()> {
	let server = local_server(ctx, 180).await?["id"].clone();
	let mut made = Vec::new();
	let ran = async {
		networks(ctx, &server, &mut made).await?;
		lifetime(ctx, &server, &mut made).await
	}
	.await;
	let mut removed = Ok(());
	for id in made {
		let gone = ctx
			.delete(&ctx.team_path(&format!("/sandboxes/{id}")))
			.await
			.map(drop);
		removed = removed.and(gone.context("delete the sandbox"));
	}
	ran.and(removed)
}
