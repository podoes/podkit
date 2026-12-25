//! A server's Containers tab: a container started by hand is listed as unmanaged, its log
//! streams, a command typed in its terminal answers, stop and remove work, and one podkit
//! manages beside it is left alone and gets no terminal. A prune takes the volume and the image
//! nothing uses, and never podkit's, one a stopped container uses or one a rollback needs.

use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

use super::common::{IMAGE, SHELL_IMAGE, Session, add_image_app, local_server};
use super::containers::{images, podman};
use crate::ctx::{Ctx, until};

const NODE: &str = "server";
/// The image the application ran before its update: nothing else in the lab uses it.
const OLD_IMAGE: &str = "traefik/whoami:v1.9.0";

/// Types a command whose answer differs from what is typed, and reads it back.
async fn shell(session: &Session, path: &str) -> Result<()> {
	let mut socket = session
		.terminal(path)
		.await
		.context("open the terminal of the host container")?;
	socket
		.send(Message::binary("echo $((6*7))-e2e\n"))
		.await
		.context("type a command")?;
	let mut seen = String::new();
	let answered = tokio::time::timeout(Duration::from_secs(30), async {
		while let Some(message) = socket.next().await {
			if let Message::Binary(bytes) = message.context("read the terminal")? {
				seen.push_str(&String::from_utf8_lossy(&bytes));
				if seen.contains("42-e2e") {
					return Ok(true);
				}
			}
		}
		anyhow::Ok(false)
	})
	.await;
	ensure!(
		matches!(answered, Ok(Ok(true))),
		"the command got no answer ({answered:?}): {seen:?}"
	);
	socket.close(None).await.context("close the terminal")
}

/// podkit's container gets no terminal, whoever asks.
async fn no_shell(session: &Session, path: &str) -> Result<()> {
	match session.terminal(path).await {
		Err(WsError::Http(answer)) if answer.status().as_u16() == 409 => Ok(()),
		Err(e) => bail!("the terminal of podkit's container failed another way: {e}"),
		Ok(_) => bail!("a terminal opened in a container podkit manages"),
	}
}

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
	let socket = |id: &str| format!("/ws/terminal/host-{server}-{id}?team={}", ctx.team);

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

	shell(&session, &socket(&plain_id)).await?;
	no_shell(&session, &socket(&mine_id)).await?;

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

/// The images of the prune: imported here or pulled for this scenario alone, so no other one
/// holds or needs them.
struct Images {
	unused: String,
	held: String,
	holder: String,
}

async fn image_id(ctx: &Ctx, image: &str) -> Result<String> {
	let out = podman(
		ctx,
		NODE,
		&format!("image inspect --format '{{{{.Id}}}}' {image}"),
	)
	.await?;
	Ok(out.trim().to_owned())
}

/// Deploys an application of [`OLD_IMAGE`], updates it to another image, prunes all three
/// candidates at once, and rolls back.
async fn prune_images(ctx: &Ctx, server: &Value, project: &str, made: &Images) -> Result<()> {
	let Images {
		unused,
		held,
		holder,
	} = made;
	ctx.nodes
		.ssh(NODE, "cd /tmp && tar -cf e2e-image.tar -C /etc hostname")
		.await?;
	for (image, label) in [(unused, "unused"), (held, "held")] {
		podman(
			ctx,
			NODE,
			&format!("import --change LABEL=e2e={label} /tmp/e2e-image.tar {image}"),
		)
		.await
		.with_context(|| format!("import {image}"))?;
	}
	ctx.nodes.ssh(NODE, "rm /tmp/e2e-image.tar").await?;
	// Never started: a container that does not run uses its image all the same.
	podman(ctx, NODE, &format!("create --name {holder} {held} /none")).await?;

	let app = add_image_app(ctx, project, "keeper", server, OLD_IMAGE, json!({})).await?;
	let first = ctx
		.post(&app.app_path(ctx, "/deployments"), &json!({}))
		.await?["id"]
		.to_string();
	app.wait_running(ctx, &first).await?;
	let old = image_id(ctx, OLD_IMAGE).await?;
	ctx.patch(
		&app.app_path(ctx, ""),
		&json!({
			"name": "E2E keeper", "slug": format!("e2e-{}-keeper", ctx.run_id),
			"image": IMAGE, "container_port": 80,
		}),
	)
	.await
	.context("change the application's image")?;
	app.deploy(ctx).await?;
	until("no container uses the old image", 120, || async {
		let left = podman(ctx, NODE, &format!("ps -a -q --filter ancestor={old}")).await?;
		Ok(left.trim().is_empty().then_some(()))
	})
	.await?;

	let session = Session::open(ctx).await?;
	let page = format!("/teams/{}/servers/{server}/unused", ctx.team);
	let preview = session.get(&page).await?;
	ensure!(
		preview.contains(unused.as_str()),
		"{unused} is not in the preview"
	);
	ensure!(!preview.contains(held.as_str()), "{held} is in the preview");
	ensure!(
		!preview.contains(OLD_IMAGE),
		"the image a rollback needs is in the preview"
	);
	let ids = [
		image_id(ctx, unused).await?,
		image_id(ctx, held).await?,
		old,
	];
	session
		.post(&page, &json!({ "images": ids, "volumes": [] }))
		.await?;
	let left = images(ctx, NODE).await?;
	ensure!(!left.contains(unused), "{unused} was not pruned: {left:?}");
	ensure!(left.contains(held), "{held} was pruned: {left:?}");
	ensure!(
		left.iter().any(|i| i.ends_with(OLD_IMAGE)),
		"the image a rollback needs was pruned: {left:?}"
	);

	// The rollback pulls nothing: it starts only if the image is still there.
	let back = ctx
		.post(
			&app.app_path(ctx, &format!("/deployments/{first}/rollback")),
			&json!({}),
		)
		.await
		.context("roll back")?["id"]
		.to_string();
	app.wait_running(ctx, &back).await
}

async fn prune_images_and_clean(ctx: &Ctx, server: &Value) -> Result<()> {
	let project = ctx
		.post(
			&ctx.team_path("/projects"),
			&json!({"name": "E2E prune", "slug": format!("e2e-{}-prune", ctx.run_id)}),
		)
		.await?["id"]
		.to_string();
	let made = Images {
		unused: format!("localhost/e2e-unused-{}:v1", ctx.run_id),
		held: format!("localhost/e2e-held-{}:v1", ctx.run_id),
		holder: format!("e2e-holder-{}", ctx.run_id),
	};
	let proven = prune_images(ctx, server, &project, &made).await;
	let apps = ctx
		.get(&ctx.team_path(&format!("/projects/{project}/applications")))
		.await?;
	let mut deleted = Ok(());
	for app in apps.as_array().into_iter().flatten() {
		let path = format!("/projects/{project}/applications/{}", app["id"]);
		deleted = deleted.and(ctx.delete(&ctx.team_path(&path)).await.map(drop));
	}
	let project_gone = ctx
		.delete(&ctx.team_path(&format!("/projects/{project}")))
		.await
		.context("delete the project")
		.map(drop);
	let holder = podman(ctx, NODE, &format!("rm -f --ignore {}", made.holder))
		.await
		.map(drop)
		.context("remove the holder");
	let removed = podman(
		ctx,
		NODE,
		&format!(
			"rmi --force --ignore {} {} {OLD_IMAGE}",
			made.unused, made.held
		),
	)
	.await
	.map(drop)
	.context("remove the images");
	proven
		.and(deleted)
		.and(project_gone)
		.and(holder)
		.and(removed)
}

pub async fn live(ctx: &Ctx) -> Result<()> {
	let server = local_server(ctx, 180).await?["id"].clone();
	let plain = format!("e2e-plain-{}", ctx.run_id);
	let mine = format!("e2e-labelled-{}", ctx.run_id);
	let orphan = format!("e2e-orphan-{}", ctx.run_id);
	let ran = async {
		check(ctx, &server, &plain, &mine).await?;
		prune(ctx, &server, &orphan).await?;
		prune_images_and_clean(ctx, &server).await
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
