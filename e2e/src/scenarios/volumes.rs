//! A volume of a running application is backed up to a Garage bucket and restored.

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use super::common::{Deployed, SHELL_IMAGE, add_image_app, local_server};
use super::containers::{exec, sole_running};
use super::pitr::{ACCESS_KEY, BUCKET, SECRET_KEY};
use crate::ctx::{Ctx, until};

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
