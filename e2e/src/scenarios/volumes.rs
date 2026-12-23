//! Volumes on a real server: backed up to a Garage bucket and restored, and folders of a
//! registered volume source.

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use super::common::{Deployed, SHELL_IMAGE, add_image_app, local_server};
use super::containers::{exec, sole_running};
use super::egress::admin_api;
use super::pitr::{ACCESS_KEY, BUCKET, SECRET_KEY};
use crate::ctx::{Ctx, fail, until};

const NODE: &str = "server";
const MOUNT: &str = "/data";
const BLOB: &str = "/data/sub/blob.bin";

/// Three megabytes of random data and a small file are written into the volume of a running
/// application, the volume is backed up to the bucket of the lab's `garage` node, the data is
/// removed and a stray file is written, and the backup is restored into the same volume. The
/// restore is proven only by what the volume holds afterwards: the blob has the same sha256, the
/// small file is back, and the stray file the restore had to replace is gone.
pub async fn backup_live(ctx: &Ctx) -> Result<()> {
	let server = local_server(ctx, 180).await?["id"].clone();
	let project = ctx
		.post(
			&ctx.team_path("/projects"),
			&json!({"name": "E2E volumes", "slug": format!("e2e-{}-volumes", ctx.run_id)}),
		)
		.await?["id"]
		.to_string();
	let target = ctx
		.post(
			&ctx.team_path("/backup-targets"),
			&json!({
				"name": "garage-volumes", "endpoint": "https://garage.test", "region": "garage",
				"bucket": BUCKET, "path_style": true,
				"access_key_id": ACCESS_KEY, "secret_access_key": SECRET_KEY,
			}),
		)
		.await
		.context("add the Garage bucket as a backup target")?["id"]
		.clone();
	let proven = prove(ctx, &project, &server, &target).await;
	let project_gone = ctx
		.delete(&ctx.team_path(&format!("/projects/{project}")))
		.await
		.map(drop);
	let target_gone = ctx
		.delete(&ctx.team_path(&format!("/backup-targets/{target}")))
		.await
		.map(drop);
	proven
		.and(project_gone.context("delete the project"))
		.and(target_gone.context("delete the backup target"))
}

async fn prove(ctx: &Ctx, project: &str, server: &Value, target: &Value) -> Result<()> {
	let app = add_image_app(ctx, project, "volumes", server, SHELL_IMAGE, json!({})).await?;
	let ran = steps(ctx, &app, target).await;
	// The application's removal takes its volume with it.
	let removed = app.remove(ctx).await;
	ran.and(removed)
}

async fn steps(ctx: &Ctx, app: &Deployed, target: &Value) -> Result<()> {
	let volume = ctx
		.post(
			&app.app_path(ctx, "/volumes"),
			&json!({"mount_path": MOUNT}),
		)
		.await
		.context("add the volume")?["id"]
		.to_string();
	app.deploy(ctx).await?;
	let container = sole_running(ctx, NODE, &app.app, 60).await?;
	let before = exec(
		ctx,
		NODE,
		&container,
		&format!(
			"mkdir -p /data/sub && head -c 3000000 /dev/urandom > {BLOB} && \
			 echo hello > /data/hello.txt && sha256sum {BLOB}"
		),
	)
	.await
	.context("write the data")?;
	let sum = before.split_whitespace().next().context("no sha256")?;
	ensure!(sum.len() == 64, "sha256sum printed {before:?}");

	let base = app.app_path(ctx, &format!("/volumes/{volume}/backups"));
	ctx.put(
		&format!("{base}/settings"),
		&json!({"target_id": target, "keep": 2, "consistency": "live"}),
	)
	.await
	.context("choose the backup destination")?;
	let backup = ctx
		.post(&base, &json!({}))
		.await
		.context("start the backup")?["id"]
		.clone();
	let done = until("the backup is stored", 300, || async {
		let list = ctx.get(&base).await?;
		let b = list
			.as_array()
			.and_then(|l| l.iter().find(|b| b["id"] == backup))
			.context("the backup is not listed")?;
		match b["status"].as_str() {
			Some("succeeded") => Ok(Some(b.clone())),
			Some("failed") => bail!("the backup failed: {}", b["error"]),
			_ => Ok(None),
		}
	})
	.await?;
	ensure!(
		done["object_key"].is_string() && done["size_bytes"].as_i64().unwrap_or(0) > 1_000_000,
		"the backup left no object of the size of the data: {done}"
	);

	let wiped = exec(
		ctx,
		NODE,
		&container,
		"rm -rf /data/sub /data/hello.txt && echo stray > /data/stray.txt && ls /data",
	)
	.await?;
	ensure!(
		wiped.trim() == "stray.txt",
		"the volume was not wiped: {wiped:?}"
	);

	ctx.post(
		&format!("{base}/{backup}/restore"),
		&json!({"mode": "same", "confirm": MOUNT}),
	)
	.await
	.context("start the restore")?;
	let want = format!("{sum}  {BLOB}\nhello\nhello.txt\nsub\n");
	until("the volume holds the backup again", 300, || async {
		// The restore stops the application and starts it again: whichever container runs now.
		let Ok(c) = sole_running(ctx, NODE, &app.app, 1).await else {
			return Ok(None);
		};
		let state = look(ctx, &c).await?;
		ensure!(state == want, "the volume holds {state:?}, want {want:?}");
		Ok(Some(()))
	})
	.await
}

/// The blob's sha256, the small file and the listing of the volume.
async fn look(ctx: &Ctx, container: &str) -> Result<String> {
	exec(
		ctx,
		NODE,
		container,
		&format!("sha256sum {BLOB}; cat /data/hello.txt; ls /data"),
	)
	.await
}

/// An administrator registers a folder of the server and grants it. An application writes into
/// its own folder below the team's, and the file is on the host; a symlink it leaves there is not
/// followed when another application asks for the folder behind it; a tmpfs has its cap.
pub async fn sources_live(ctx: &Ctx) -> Result<()> {
	let server = local_server(ctx, 180).await?["id"].clone();
	let admin = admin_api(ctx).await?;
	let root = format!("/var/tmp/pk-source-{}", ctx.run_id);
	ctx.nodes
		.ssh(NODE, &format!("mkdir -p {root} && chmod 0777 {root}"))
		.await?;
	let source = admin
		.post(
			"/instance/volume-sources",
			Some(
				&json!({"name": format!("e2e-{}", ctx.run_id), "server_id": server, "root": root}),
			),
		)
		.await
		.map_err(fail)?["id"]
		.clone();
	let at = format!("/instance/volume-sources/{source}");
	admin
		.post(&format!("{at}/test"), Some(&json!({})))
		.await
		.map_err(fail)
		.context("the agent reads the root")?;
	admin
		.put(&format!("{at}/grants/{}", ctx.team), &json!({}))
		.await
		.map_err(fail)?;
	let project = ctx
		.post(
			&ctx.team_path("/projects"),
			&json!({"name": "E2E sources", "slug": format!("e2e-{}-sources", ctx.run_id)}),
		)
		.await?["id"]
		.to_string();
	let proven = mount_folders(ctx, &project, &server, &source, &root).await;
	let project_gone = ctx
		.delete(&ctx.team_path(&format!("/projects/{project}")))
		.await
		.map(drop);
	let source_gone = admin.delete(&at).await.map_err(fail).map(drop);
	proven
		.and(project_gone.context("delete the project"))
		.and(source_gone.context("delete the source"))
}

async fn mount_folders(
	ctx: &Ctx,
	project: &str,
	server: &Value,
	source: &Value,
	root: &str,
) -> Result<()> {
	let volumes = ctx.team_path(&format!("/projects/{project}/volumes"));
	let folder = async |name: &str, subpath: &str| -> Result<Value> {
		let body = json!({"name": name, "kind": "data", "source_id": source, "subpath": subpath});
		Ok(ctx.post(&volumes, &body).await?["id"].clone())
	};
	let web = add_image_app(ctx, project, "web", server, SHELL_IMAGE, json!({})).await?;
	let other = add_image_app(ctx, project, "other", server, SHELL_IMAGE, json!({})).await?;
	let data = folder("data", "web").await?;
	let scratch = ctx
		.post(
			&volumes,
			&json!({"name": "scratch", "kind": "tmpfs", "size_mb": 8}),
		)
		.await?["id"]
		.clone();
	for (volume, path) in [(&data, MOUNT), (&scratch, "/scratch")] {
		ctx.put(
			&web.app_path(ctx, &format!("/volumes/{volume}")),
			&json!({"mount_path": path}),
		)
		.await?;
	}
	let ran = async {
		web.deploy(ctx).await?;
		let container = sole_running(ctx, NODE, &web.app, 60).await?;
		let cap = exec(
			ctx,
			NODE,
			&container,
			"echo hello > /data/hello.txt && ln -s /etc /data/out && df -k /scratch | tail -1",
		)
		.await?;
		ensure!(
			cap.contains("8192"),
			"the tmpfs is not capped at 8 MiB: {cap}"
		);
		let host = ctx
			.nodes
			.ssh(NODE, &format!("cat {root}/team-{}/web/hello.txt", ctx.team))
			.await?;
		ensure!(
			host.trim() == "hello",
			"the file is not on the host: {host:?}"
		);

		let behind = folder("behind", "web/out/ssl").await?;
		ctx.put(
			&other.app_path(ctx, &format!("/volumes/{behind}")),
			&json!({"mount_path": MOUNT}),
		)
		.await?;
		let id = ctx
			.post(&other.app_path(ctx, "/deployments"), &json!({}))
			.await?["id"]
			.to_string();
		let why = until("the deployment is refused", 300, || async {
			let d = ctx
				.get(&other.app_path(ctx, &format!("/deployments/{id}")))
				.await?;
			match d["status"].as_str() {
				Some("failed") => Ok(Some(d["error_message"].to_string())),
				Some("running") => bail!("the symlink was followed"),
				_ => Ok(None),
			}
		})
		.await?;
		ensure!(why.contains("symlink"), "refused for another reason: {why}");
		Ok(())
	}
	.await;
	let gone = web.remove(ctx).await.and(other.remove(ctx).await);
	let mut emptied = Ok(());
	for volume in ctx.get(&volumes).await?.as_array().into_iter().flatten() {
		emptied = emptied.and(
			ctx.delete(&format!("{volumes}/{}", volume["id"]))
				.await
				.map(drop),
		);
	}
	ran.and(gone).and(emptied)
}
