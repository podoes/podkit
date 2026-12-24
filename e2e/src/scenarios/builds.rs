//! A build on one server and a run on another.
//!
//! An application is built from a repository in the lab's Forgejo. It runs on the `rootless`
//! node and names the `rootful` node as its build server, so the clone and the build happen
//! there and the control plane carries the image over.

use anyhow::{Context, Result, ensure};
use serde_json::json;

use super::common::{Deployed, Session, expect_page, server_active};
use super::containers::{containers, images};
use super::forgejo::{Forgejo, dockerfile};
use super::servers::enroll;
use crate::ctx::Ctx;

pub async fn remote(ctx: &Ctx) -> Result<()> {
	let builder = enroll(ctx, "rootful", "root", "/run/podman/podman.sock").await?;
	let target = enroll(
		ctx,
		"rootless",
		"podkit",
		"/run/user/1000/podman/podman.sock",
	)
	.await?;
	server_active(ctx, "rootful", 300).await?;
	server_active(ctx, "rootless", 300).await?;

	let forgejo = Forgejo::connect(ctx, "builds").await?;
	let repo = forgejo
		.create_repo(&format!("builds-{}", ctx.run_id))
		.await?;
	let commit = forgejo
		.commit(&repo, "main", "Dockerfile", &dockerfile("remote"))
		.await?;
	let provider = ctx
		.post(
			&ctx.team_path("/git-providers"),
			&json!({
				"kind": "gitea", "name": format!("e2e builds {}", ctx.run_id),
				"base_url": forgejo.base, "token": forgejo.token,
			}),
		)
		.await
		.context("connect Forgejo as a git provider")?["id"]
		.to_string();

	let slug = format!("e2e-{}-builds", ctx.run_id);
	let project = ctx
		.post(
			&ctx.team_path("/projects"),
			&json!({"name": "E2E builds", "slug": slug}),
		)
		.await?["id"]
		.to_string();
	let created = ctx
		.post(
			&ctx.team_path(&format!("/projects/{project}/applications")),
			&json!({
				"name": "E2E builds", "slug": slug, "server_id": target,
				"git_provider_id": provider.parse::<i64>()?, "git_repo": repo,
				"git_ref": "main", "container_port": 80,
			}),
		)
		.await
		.context("create the application from the repository")?;
	let app = Deployed {
		project: project.clone(),
		app: created["id"].to_string(),
		url: created["url"]
			.as_str()
			.context("the application has no url")?
			.to_owned(),
	};

	// The Build tab's form, as the page posts it.
	let saved = Session::open(ctx)
		.await?
		.post(
			&format!(
				"/teams/{}/projects/{}/apps/{}/build",
				ctx.team, app.project, app.app
			),
			&json!({
				"b_server": builder.to_string(), "b_cache": true, "b_strategy": "dockerfile",
				"b_predeploy": "", "b_predeploy_timeout": "600",
				"b_dockerfile": "Dockerfile", "b_static_image": "", "b_static_command": "",
				"b_static_output": "", "b_static_spa": false,
			}),
		)
		.await?;
	ensure!(
		saved.contains("Build settings saved"),
		"the build server was not saved: {saved}"
	);

	app.deploy(ctx).await?;
	verify(ctx, &app, &commit).await?;

	app.delete(ctx).await?;
	ctx.delete(&ctx.team_path(&format!("/git-providers/{provider}")))
		.await
		.context("delete the provider")?;
	forgejo.delete_repo(&repo).await
}

/// The deployment built `commit` on the build server and the image reached the server that runs it.
async fn verify(ctx: &Ctx, app: &Deployed, commit: &str) -> Result<()> {
	let deployments = app.deployments(ctx).await?;
	let deployment = deployments
		.iter()
		.find(|d| d["status"] == "running")
		.context("no deployment runs")?;
	ensure!(
		deployment["commit_sha"] == commit,
		"the deployment built {}, not the commit of `main` ({commit})",
		deployment["commit_sha"]
	);
	let image = deployment["image_tag"]
		.as_str()
		.context("the deployment names no image")?;

	let log = ctx
		.api
		.events(&app.app_path(
			ctx,
			&format!("/deployments/{}/build-logs", deployment["id"]),
		))
		.await
		.map_err(crate::ctx::fail)?
		.text()
		.await?;
	for wanted in [
		"building on rootful",
		"sending the image to the server that runs it",
		"image delivered",
	] {
		ensure!(log.contains(wanted), "{wanted:?} is not in the build log");
	}

	let service = format!("podkit-app-{}", app.app);
	ensure!(
		image.starts_with(&service),
		"the image {image} is not {service}'s"
	);
	for node in ["rootful", "rootless"] {
		let have = images(ctx, node).await?;
		ensure!(
			have.iter().any(|i| i.contains(&format!("{service}:"))),
			"{node} has no image of the application: {have:?}"
		);
	}
	ensure!(
		containers(ctx, "rootful", &app.app).await?.is_empty(),
		"the build server runs a container of the application"
	);
	ensure!(
		!containers(ctx, "rootless", &app.app).await?.is_empty(),
		"the server that runs the application has no container of it"
	);
	expect_page(
		&ctx.nodes.url("rootless", 80)?,
		app.host(),
		"Name: remote",
		60,
	)
	.await
}
