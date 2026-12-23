//! Staging several canvas changes and applying them as one, and mounting volumes from it.

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use super::common::{Deployed, SHELL_IMAGE, Session, add_image_app, create_app, local_server};
use super::containers::{exec, sole_running};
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

const NODE: &str = "server";

/// A wire or unlink of `app` as the popover posts it, then the redeploy it queues.
async fn change(
	ctx: &Ctx,
	session: &Session,
	app: &Deployed,
	action: &str,
	signals: Value,
) -> Result<()> {
	let before = app.deployments(ctx).await?.len();
	let canvas = ctx.team_path(&format!("/projects/{}/canvas/{action}", app.project));
	let answer = session.post(&canvas, &signals).await?;
	let deployments = app.deployments(ctx).await?;
	ensure!(
		deployments.len() == before + 1,
		"{action} queued no deployment: {answer}"
	);
	app.wait_running(ctx, &deployments[0]["id"].to_string())
		.await
}

/// A file volume mounted from the canvas is readable in the container, one data volume mounted
/// by two applications carries a file from one to the other, and removing a link keeps the
/// volume.
pub async fn volume_mounts(ctx: &Ctx) -> Result<()> {
	let server = local_server(ctx, 180).await?["id"].clone();
	let project = ctx
		.post(
			&ctx.team_path("/projects"),
			&json!({"name": "E2E mounts", "slug": format!("e2e-{}-mounts", ctx.run_id)}),
		)
		.await?["id"]
		.to_string();
	let proven = mounts(ctx, &project, &server).await;
	let gone = ctx
		.delete(&ctx.team_path(&format!("/projects/{project}")))
		.await
		.map(drop);
	proven.and(gone.context("delete the project"))
}

async fn mounts(ctx: &Ctx, project: &str, server: &Value) -> Result<()> {
	let writer = add_image_app(ctx, project, "writer", server, SHELL_IMAGE, json!({})).await?;
	let reader = add_image_app(ctx, project, "reader", server, SHELL_IMAGE, json!({})).await?;
	let ran = shared(ctx, project, server, &writer, &reader).await;
	let writer_gone = writer.remove(ctx).await;
	let reader_gone = reader.remove(ctx).await;
	let volumes_gone = remove_volumes(ctx, project).await;
	ran.and(writer_gone).and(reader_gone).and(volumes_gone)
}

async fn remove_volumes(ctx: &Ctx, project: &str) -> Result<()> {
	let volumes = ctx.team_path(&format!("/projects/{project}/volumes"));
	let listed = ctx.get(&volumes).await?;
	for volume in listed.as_array().context("the volumes are a list")? {
		ctx.delete(&format!("{volumes}/{}", volume["id"]))
			.await
			.with_context(|| format!("delete the volume {}", volume["name"]))?;
	}
	Ok(())
}

async fn shared(
	ctx: &Ctx,
	project: &str,
	server: &Value,
	writer: &Deployed,
	reader: &Deployed,
) -> Result<()> {
	let volumes = ctx.team_path(&format!("/projects/{project}/volumes"));
	let file = ctx
		.post(
			&volumes,
			&json!({"name": "app.conf", "kind": "file", "content": "from the canvas\n"}),
		)
		.await
		.context("create the file volume")?["id"]
		.to_string();
	let data = ctx
		.post(
			&volumes,
			&json!({"name": "shared", "kind": "data", "server_id": server}),
		)
		.await
		.context("create the data volume")?["id"]
		.to_string();
	writer.deploy(ctx).await?;
	reader.deploy(ctx).await?;
	let session = Session::open(ctx).await?;
	let mount = |app: &Deployed, volume: &str, path: &str| {
		json!({
			"cvFrom": format!("a-{}", app.app), "cvTo": format!("v-{volume}"),
			"cvPath": path, "cvRo": false,
		})
	};

	change(
		ctx,
		&session,
		writer,
		"wire",
		mount(writer, &file, "/etc/app/app.conf"),
	)
	.await?;
	let container = sole_running(ctx, NODE, &writer.app, 60).await?;
	let read = exec(ctx, NODE, &container, "cat /etc/app/app.conf").await?;
	ensure!(read == "from the canvas\n", "the file holds {read:?}");

	change(ctx, &session, writer, "wire", mount(writer, &data, "/data")).await?;
	change(ctx, &session, reader, "wire", mount(reader, &data, "/data")).await?;
	let container = sole_running(ctx, NODE, &writer.app, 60).await?;
	exec(ctx, NODE, &container, "echo shared > /data/note").await?;
	let container = sole_running(ctx, NODE, &reader.app, 60).await?;
	let read = exec(ctx, NODE, &container, "cat /data/note").await?;
	ensure!(
		read.trim() == "shared",
		"the second application read {read:?}"
	);

	let mut unlink = mount(reader, &data, "");
	unlink["cvKind"] = json!("mount");
	unlink["cvLabel"] = json!("/data");
	change(ctx, &session, reader, "unlink", unlink).await?;
	let listed = ctx.get(&volumes).await?;
	let data_id: i64 = data.parse().context("the volume id is a number")?;
	let kept = listed
		.as_array()
		.and_then(|l| l.iter().find(|v| v["id"] == data_id))
		.context("unlinking removed the volume")?;
	ensure!(
		kept["mounted_by"].as_array().is_some_and(|m| m.len() == 1),
		"the link is still there: {kept}"
	);
	let container = sole_running(ctx, NODE, &writer.app, 60).await?;
	let read = exec(ctx, NODE, &container, "cat /data/note").await?;
	ensure!(read.trim() == "shared", "the data is gone: {read:?}");
	Ok(())
}
