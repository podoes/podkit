//! The pre-deploy command: it runs once per release against the application's database, and one
//! that fails leaves the running release answering.

use anyhow::{Context, Result, bail, ensure};
use serde_json::json;

use super::common::{Deployed, SHELL_IMAGE, add_image_app, expect_page, local_server};
use super::containers::{exec, sole_running};
use crate::ctx::{Ctx, until};

const NODE: &str = "server";

/// Sends `request` to the Redis of `REDIS_URL` from inside a container that has `sh` and `nc`.
fn redis(request: &str) -> String {
	format!(
		"u=${{REDIS_URL#redis://:}}; a=${{u##*@}}; \
		 printf 'AUTH %s\\r\\n{request}\\r\\nQUIT\\r\\n' \"${{u%@*}}\" | nc \"${{a%:*}}\" \"${{a##*:}}\""
	)
}

/// How many times the command has run, as the application's own container reads it.
async fn runs(ctx: &Ctx, app: &Deployed) -> Result<String> {
	let container = sole_running(ctx, NODE, &app.app, 60).await?;
	let answer = exec(ctx, NODE, &container, &redis("GET predeploy_runs")).await?;
	Ok(answer
		.lines()
		.map(str::trim)
		.filter(|l| !l.starts_with(['+', '$', '-']))
		.collect())
}

async fn command(ctx: &Ctx, app: &Deployed, command: &str) -> Result<()> {
	ctx.put(
		&app.app_path(ctx, "/predeploy"),
		&json!({ "command": command }),
	)
	.await
	.context("set the pre-deploy command")
	.map(drop)
}

async fn scenario(ctx: &Ctx, app: &Deployed) -> Result<()> {
	ctx.post(
		&app.app_path(ctx, "/env-vars"),
		&json!({"key": "REDIS_URL", "value": "${{db.cache.url}}"}),
	)
	.await
	.context("point the application at the database")?;
	// Fails unless Redis answered the increment with a number.
	command(
		ctx,
		app,
		&format!("{} | grep -q '^:'", redis("INCR predeploy_runs")),
	)
	.await?;
	app.deploy(ctx).await?;
	let after = runs(ctx, app).await?;
	ensure!(after == "1", "one deploy ran the command {after:?} times");

	let restart = ctx.post(&app.app_path(ctx, "/restart"), &json!({})).await?["id"].to_string();
	app.wait_running(ctx, &restart).await?;
	let after = runs(ctx, app).await?;
	ensure!(after == "1", "a restart ran the command again: {after:?}");
	app.deploy(ctx).await?;
	let after = runs(ctx, app).await?;
	ensure!(after == "2", "two releases ran the command {after:?} times");

	command(ctx, app, "echo no such column; exit 3").await?;
	let live = sole_running(ctx, NODE, &app.app, 60).await?;
	let id = ctx
		.post(&app.app_path(ctx, "/deployments"), &json!({}))
		.await?["id"]
		.to_string();
	let error = until("the deployment fails", 300, || async {
		let d = ctx
			.get(&app.app_path(ctx, &format!("/deployments/{id}")))
			.await?;
		match d["status"].as_str() {
			Some("failed") => Ok(Some(d["error_message"].to_string())),
			Some("running") => bail!("a failing pre-deploy command did not fail the deploy"),
			_ => Ok(None),
		}
	})
	.await?;
	ensure!(
		error.contains("exit code 3") && error.contains("no such column"),
		"the failure says {error}"
	);
	let still = sole_running(ctx, NODE, &app.app, 60).await?;
	ensure!(
		still == live,
		"the running container was replaced by {still}"
	);
	expect_page(
		&ctx.nodes.url(NODE, 80)?,
		app.host(),
		"Welcome to nginx",
		60,
	)
	.await
}

pub async fn live(ctx: &Ctx) -> Result<()> {
	let server = local_server(ctx, 180).await?["id"].clone();
	let project = ctx
		.post(
			&ctx.team_path("/projects"),
			&json!({"name": "E2E predeploy", "slug": format!("e2e-{}-predeploy", ctx.run_id)}),
		)
		.await?["id"]
		.to_string();
	let ran = in_project(ctx, &project, &server).await;
	let gone = ctx
		.delete(&ctx.team_path(&format!("/projects/{project}")))
		.await
		.map(drop);
	ran.and(gone.context("delete the project"))
}

async fn in_project(ctx: &Ctx, project: &str, server: &serde_json::Value) -> Result<()> {
	let databases = ctx.team_path(&format!("/projects/{project}/databases"));
	let database = ctx
		.post(
			&databases,
			&json!({"name": "cache", "engine": "redis", "server_id": server}),
		)
		.await
		.context("create the database")?["id"]
		.to_string();
	let ran = async {
		until("the database runs", 480, || async {
			let d = ctx.get(&format!("{databases}/{database}")).await?;
			match d["status"].as_str() {
				Some("running") => Ok(Some(())),
				Some("failed") => bail!("the database failed: {}", d["status_message"]),
				_ => Ok(None),
			}
		})
		.await?;
		let app = add_image_app(ctx, project, "predeploy", server, SHELL_IMAGE, json!({})).await?;
		let ran = scenario(ctx, &app).await;
		ran.and(app.remove(ctx).await)
	}
	.await;
	ran.and(super::pitr::remove(ctx, project, &database).await)
}
