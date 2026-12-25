//! Deploying an image from a registry.

use anyhow::{Result, ensure};

use super::common::{IMAGE, create_app, expect_page, local_server};
use super::containers::podman;
use crate::ctx::{Ctx, until};

/// Containers of the application's image that run on the server.
async fn app_containers(ctx: &Ctx) -> Result<usize> {
	let out = podman(ctx, "server", "ps --format '{{.Image}}'").await?;
	Ok(out.lines().filter(|image| image.ends_with(IMAGE)).count())
}

pub async fn image_deploy(ctx: &Ctx) -> Result<()> {
	let server = local_server(ctx, 180).await?;
	ensure!(
		app_containers(ctx).await? == 0,
		"{IMAGE} already runs on the server"
	);
	let app = create_app(ctx, "image", &server["id"]).await?;
	app.deploy(ctx).await?;
	ensure!(
		app_containers(ctx).await? == 1,
		"the deployment is running but the server does not run exactly one {IMAGE} container"
	);
	expect_page(&ctx.nodes.url("server", 80)?, app.host(), "Hostname:", 60).await?;
	app.delete(ctx).await?;
	until("the application's container is gone", 120, || async {
		Ok((app_containers(ctx).await? == 0).then_some(()))
	})
	.await
}
