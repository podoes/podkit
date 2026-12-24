//! A server's Containers tab: a container started by hand is listed as unmanaged, its log
//! streams, stop and remove work, and one podkit manages beside it is left alone. A prune takes
//! the one volume it is given and never podkit's.

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use super::common::{SHELL_IMAGE, Session, local_server};
use super::containers::podman;
use crate::ctx::{Ctx, until};

const NODE: &str = "server";

/// Starts a container by hand and returns its full id.
async fn run(ctx: &Ctx, name: &str, labels: &str) -> Result<String> {
	let out = podman(
		ctx,
		NODE,
		&format!(
			"run -d --name {name} {labels} {SHELL_IMAGE} sh -c 'echo hello from {name}; sleep 600'"
		),
	)
	.await
	.with_context(|| format!("run {name}"))?;
	Ok(out.trim().to_owned())
}

async fn state(ctx: &Ctx, name: &str) -> Result<String> {
	let out = podman(
		ctx,
		NODE,
		&format!("ps -a --filter name=^{name}$ --format '{{{{.State}}}}'"),
	)
	.await?;
	Ok(out.trim().to_owned())
}

async fn check(ctx: &Ctx, server: &Value, plain: &str, mine: &str) -> Result<()> {
	let plain_id = run(ctx, plain, "").await?;
	let mine_id = run(ctx, mine, "--label podkit.service=app-0").await?;
	// The shared `local` server is shown to the instance administrator in a session only.
	let session = Session::open(ctx).await?;
	let base = format!("/teams/{}/servers/{server}/containers", ctx.team);

	let listed = session.get(&format!("{base}?show=unmanaged")).await?;
	ensure!(
		listed.contains(&plain_id),
		"{plain} is not listed as unmanaged"
	);
	ensure!(!listed.contains(mine), "{mine} is listed as unmanaged");
	let listed = session.get(&format!("{base}?show=managed")).await?;
	ensure!(
		!listed.contains(&mine_id),
		"{mine} links to a page of its own"
	);

	// The log stream follows, so it is read until the line shows.
	until("the container's log streams", 60, || async {
		let text = session
			.first_events(
				&format!("{base}/{plain_id}/logs"),
				&format!("hello from {plain}"),
			)
			.await?;
		Ok(text.then_some(()))
	})
	.await?;

	let refused = session
		.post(&format!("{base}/{mine_id}/stop"), &json!({}))
		.await?;
	ensure!(
		refused.contains("podkit manages this container"),
		"{refused}"
	);
	let refused = session
		.post(&format!("{base}/{mine_id}/remove"), &json!({}))
		.await?;
	ensure!(
		refused.contains("podkit manages this container"),
		"{refused}"
	);

	session
		.post(&format!("{base}/{plain_id}/stop"), &json!({}))
		.await?;
	ensure!(state(ctx, plain).await? == "exited", "{plain} did not stop");
	session
		.post(&format!("{base}/{plain_id}/remove"), &json!({}))
		.await?;
	ensure!(
		state(ctx, plain).await?.is_empty(),
		"{plain} was not removed"
	);
	ensure!(state(ctx, mine).await? == "running", "{mine} was touched");
	Ok(())
}

/// Prunes one volume made here, naming nothing else, so nothing else of the node goes.
async fn prune(ctx: &Ctx, server: &Value, orphan: &str) -> Result<()> {
	for name in [orphan, &format!("podkit-{orphan}")] {
		podman(ctx, NODE, &format!("volume create {name}")).await?;
	}
	let session = Session::open(ctx).await?;
	let unused = format!("/teams/{}/servers/{server}/unused", ctx.team);
	let preview = session.get(&unused).await?;
	ensure!(preview.contains(orphan), "{orphan} is not in the preview");
	ensure!(
		!preview.contains(&format!("podkit-{orphan}")),
		"podkit's volume is in the preview"
	);
	session
		.post(
			&unused,
			&json!({ "images": [], "volumes": [orphan, format!("podkit-{orphan}")] }),
		)
		.await?;
	let left = podman(ctx, NODE, "volume ls -q").await?;
	let left: Vec<&str> = left.lines().collect();
	ensure!(!left.contains(&orphan), "{orphan} was not pruned");
	ensure!(
		left.contains(&format!("podkit-{orphan}").as_str()),
		"podkit's volume was pruned"
	);
	Ok(())
}

pub async fn live(ctx: &Ctx) -> Result<()> {
	let server = local_server(ctx, 180).await?["id"].clone();
	let plain = format!("e2e-plain-{}", ctx.run_id);
	let mine = format!("e2e-labelled-{}", ctx.run_id);
	let orphan = format!("e2e-orphan-{}", ctx.run_id);
	let ran = async {
		check(ctx, &server, &plain, &mine).await?;
		prune(ctx, &server, &orphan).await
	}
	.await;
	let volumes = podman(
		ctx,
		NODE,
		&format!("volume rm --force {orphan} podkit-{orphan}"),
	)
	.await
	.map(drop)
	.context("remove the volumes");
	let removed = podman(ctx, NODE, &format!("rm -f -t 1 --ignore {plain} {mine}"))
		.await
		.map(drop)
		.context("remove the containers");
	ran.and(removed).and(volumes)
}
