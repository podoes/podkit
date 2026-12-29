//! An application exported as Quadlet units runs under systemd on its own.
//!
//! The application is deployed on the `rootless` node, exported the way the "Eject to Quadlet"
//! button does, removed from podkit, and its units installed as the export's README says. The
//! units publish no port (routing is Traefik's), so a drop-in adds one, which is what the
//! README tells the reader to do.

use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;

use super::common::{create_app, expect_page, server_active};
use super::containers::podman;
use super::servers::enroll;
use super::trusted_proxies::deploy;
use crate::ctx::Ctx;
use crate::remote::{AS_PODKIT, line};

const NODE: &str = "rootless";
const PORT: u16 = 8081;

/// Runs `script` as the `podkit` user with its systemd bus in reach.
async fn as_podkit(ctx: &Ctx, script: &str) -> Result<String> {
	let script = format!("set -e; {script}");
	let cmd = line(
		AS_PODKIT,
		&["env", "HOME=/home/podkit", "sh", "-c", &script],
	);
	ctx.nodes.ssh(NODE, &cmd).await
}

pub async fn export_live(ctx: &Ctx) -> Result<()> {
	let server = enroll(ctx, NODE, "podkit", "/run/user/1000/podman/podman.sock").await?;
	server_active(ctx, NODE, 300).await?;
	let app = create_app(ctx, "quadlet", &server).await?;
	deploy(ctx, &app).await?;
	expect_page(&ctx.nodes.url(NODE, 80)?, app.host(), "Hostname:", 60).await?;

	let view = ctx
		.get(&ctx.team_path(&format!(
			"/projects/{}/applications/{}/quadlet",
			app.project, app.app
		)))
		.await?;
	let container = view["units"]
		.as_array()
		.and_then(|l| {
			l.iter().find(|u| {
				u["name"]
					.as_str()
					.is_some_and(|n| n.ends_with(".container"))
			})
		})
		.context("the view has no container unit")?;
	let unit = container["name"].as_str().unwrap_or_default().to_owned();
	let name = container["content"]
		.as_str()
		.unwrap_or_default()
		.lines()
		.find_map(|l| l.strip_prefix("ContainerName="))
		.context("the unit names no container")?
		.to_owned();
	let service = view["services"][0]
		.as_str()
		.context("the view names no service")?
		.to_owned();

	let archive = cli::client()
		.post(format!(
			"{}/api/v1{}",
			ctx.url,
			ctx.team_path(&format!("/projects/{}/quadlet/export", app.project))
		))
		.bearer_auth(std::env::var("PODKIT_TOKEN").context("PODKIT_TOKEN is not set")?)
		.send()
		.await
		.context("export the project")?;
	ensure!(
		archive.status().is_success(),
		"the export answered {}",
		archive.status()
	);
	let archive = archive.bytes().await?;

	// podkit's own copy goes first, as the README says: both would fight over the name.
	app.delete(ctx).await?;
	ensure!(
		!podman(ctx, NODE, "ps -a --format '{{.Names}}'")
			.await?
			.lines()
			.any(|n| n == name),
		"the container {name} is still there after the application was deleted"
	);

	let encoded = STANDARD.encode(&archive);
	let installed = as_podkit(
		ctx,
		&format!(
			"w=$(mktemp -d); echo {encoded} | base64 -d | tar xz -C $w; \
			 u=$(find $w -type d -name units | head -1); test -n \"$u\"; \
			 for f in $(grep -h ^EnvironmentFile= $u/*.container | cut -d= -f2); do \
			   [ -e $u/$f ] || install -m 600 /dev/null $u/$f; done; \
			 d=$HOME/.config/containers/systemd; mkdir -p $d; cp -r $u/. $d/; \
			 mkdir -p $d/{unit}.d; \
			 printf \"[Container]\\nPublishPort={PORT}:80\\n\" > $d/{unit}.d/10-publish.conf; \
			 ls $d"
		),
	)
	.await
	.context("install the units")?;
	ensure!(
		installed.contains(&unit),
		"{unit} was not installed: {installed}"
	);

	ctx.nodes
		.ssh(NODE, "systemctl start network-online.target")
		.await?;
	as_podkit(
		ctx,
		&format!("systemctl --user daemon-reload; systemctl --user start {service}"),
	)
	.await
	.with_context(|| format!("start {service}"))?;

	let running = podman(ctx, NODE, "ps --format '{{.Names}}'").await?;
	ensure!(
		running.lines().any(|n| n == name),
		"{service} is active but no container {name} runs: {running}"
	);
	expect_page(
		&ctx.nodes.url(NODE, PORT)?,
		"quadlet.e2e.test",
		"Hostname:",
		60,
	)
	.await?;

	as_podkit(ctx, &format!("systemctl --user stop {service}")).await?;
	let after = podman(ctx, NODE, "ps -a --format '{{.Names}}'").await?;
	if after.lines().any(|n| n == name) {
		bail!("{service} is stopped but the container {name} is still there");
	}
	as_podkit(
		ctx,
		"d=$HOME/.config/containers/systemd; rm -rf $d/podkit-*; systemctl --user daemon-reload",
	)
	.await
	.map(|_| ())
}
