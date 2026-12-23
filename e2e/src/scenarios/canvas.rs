//! Staging several canvas changes and applying them as one.

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use super::common::{Session, create_app, local_server};
use crate::ctx::{Ctx, until};

/// Creates a PostgreSQL database in `project` and waits until it runs.
async fn database(ctx: &Ctx, project: &str, name: &str, server: &Value) -> Result<String> {
	let path = ctx.team_path(&format!("/projects/{project}/databases"));
	let id = ctx
		.post(
			&path,
			&json!({"name": name, "engine": "postgres", "server_id": server}),
		)
		.await
		.context("create the database")?["id"]
		.to_string();
	until(&format!("database {name} runs"), 480, || async {
		let d = ctx.get(&format!("{path}/{id}")).await?;
		match d["status"].as_str() {
			Some("running") => Ok(Some(())),
			Some("failed") => bail!("database {name} failed: {}", d["status_message"]),
			_ => Ok(None),
		}
	})
	.await?;
	Ok(id)
}

/// Two database links staged on one deployed application and applied together cost one new
/// deployment. (A model link is the other case, and the lab has no model to link.)
pub async fn batch_apply(ctx: &Ctx) -> Result<()> {
	let server = local_server(ctx, 180).await?;
	let app = create_app(ctx, "canvas", &server["id"]).await?;
	let main = database(ctx, &app.project, "main", &server["id"]).await?;
	let reports = database(ctx, &app.project, "reports", &server["id"]).await?;
	app.deploy(ctx).await?;

	let session = Session::open(ctx).await?;
	let canvas = ctx.team_path(&format!("/projects/{}/canvas", app.project));
	let wire =
		|db: &str| json!({"op": "wire", "from": format!("a-{}", app.app), "to": format!("d-{db}")});
	let list = json!([wire(&main), wire(&reports)]).to_string();
	let staged = session
		.post(&format!("{canvas}/stage"), &json!({"cvStaged": list}))
		.await?;
	ensure!(
		staged.contains("2 staged changes") && staged.contains("redeploys once"),
		"staging did not answer with the combined plan: {staged}"
	);
	ensure!(
		app.deployments(ctx).await?.len() == 1,
		"staging deployed something"
	);

	session
		.post(&format!("{canvas}/apply"), &json!({"cvStaged": list}))
		.await?;
	let deployments = app.deployments(ctx).await?;
	ensure!(
		deployments.len() == 2,
		"applying two changes made {} new deployments",
		deployments.len() - 1
	);
	app.wait_running(ctx, &deployments[0]["id"].to_string())
		.await?;
	let vars = ctx.get(&app.app_path(ctx, "/env-vars")).await?.to_string();
	for key in ["DATABASE_URL", "REPORTS_URL"] {
		ensure!(vars.contains(key), "{key} was not set: {vars}");
	}
	for id in [&main, &reports] {
		super::pitr::remove(ctx, &app.project, id).await?;
	}
	app.delete(ctx).await
}
