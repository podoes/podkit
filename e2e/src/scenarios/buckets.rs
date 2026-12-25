//! A storage bucket on a real server: an application reads and writes it with the variables it
//! was wired with, another environment does not reach it, and a volume backup of its data
//! restores.

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use super::common::{Deployed, SHELL_IMAGE, add_image_app, local_server};
use super::containers::{exec, podman, sole_running};
use super::pitr::{ACCESS_KEY, BUCKET, SECRET_KEY};
use crate::ctx::{Ctx, until};

const NODE: &str = "server";
/// curl's own request signing, as any S3 client signs.
const SIGN: &str =
	r#"--aws-sigv4 "aws:amz:$S3_REGION:s3" --user "$S3_ACCESS_KEY_ID:$S3_SECRET_ACCESS_KEY""#;
const OBJECT: &str = r#""$S3_ENDPOINT/$S3_BUCKET/hello.txt""#;

pub async fn live(ctx: &Ctx) -> Result<()> {
	let server = local_server(ctx, 180).await?["id"].clone();
	let project = ctx
		.post(
			&ctx.team_path("/projects"),
			&json!({"name": "E2E buckets", "slug": format!("e2e-{}-buckets", ctx.run_id)}),
		)
		.await?["id"]
		.to_string();
	let target = ctx
		.post(
			&ctx.team_path("/backup-targets"),
			&json!({
				"name": "garage-buckets", "endpoint": "https://garage.test", "region": "garage",
				"bucket": BUCKET, "path_style": true,
				"access_key_id": ACCESS_KEY, "secret_access_key": SECRET_KEY,
			}),
		)
		.await
		.context("add the lab's storage as a backup target")?["id"]
		.clone();
	let mut apps = Vec::new();
	let mut bucket = None;
	let proven = prove(ctx, &project, &server, &target, &mut apps, &mut bucket).await;
	let gone = remove(ctx, &project, &apps, bucket).await;
	let target_gone = ctx
		.delete(&ctx.team_path(&format!("/backup-targets/{target}")))
		.await
		.map(drop);
	proven
		.and(gone)
		.and(target_gone.context("delete the backup target"))
}

/// The applications first, since a bucket that is referred to is kept; then the bucket, whose
/// data volume stays by default, then that volume and the empty project.
async fn remove(ctx: &Ctx, project: &str, apps: &[Deployed], bucket: Option<String>) -> Result<()> {
	for app in apps {
		app.remove(ctx).await?;
	}
	let base = ctx.team_path(&format!("/projects/{project}/buckets"));
	if let Some(id) = bucket {
		let volume = ctx.get(&format!("{base}/{id}")).await?["volume_id"].to_string();
		ctx.delete(&format!("{base}/{id}"))
			.await
			.context("delete the bucket")?;
		until("the bucket is gone", 300, || async {
			let list = ctx.get(&base).await?;
			Ok(list.as_array().is_some_and(Vec::is_empty).then_some(()))
		})
		.await?;
		ctx.delete(&ctx.team_path(&format!("/projects/{project}/volumes/{volume}")))
			.await
			.context("the data volume was not kept")?;
	}
	ctx.delete(&ctx.team_path(&format!("/projects/{project}")))
		.await
		.map(drop)
		.context("delete the project")
}

async fn running(ctx: &Ctx, path: &str) -> Result<Value> {
	until("the bucket runs", 600, || async {
		let bucket = ctx.get(path).await?;
		match bucket["status"].as_str() {
			Some("running") => Ok(Some(bucket)),
			Some("failed") => bail!("the bucket failed: {}", bucket["status_message"]),
			_ => Ok(None),
		}
	})
	.await
}

#[allow(clippy::too_many_lines, reason = "one scenario, step by step")]
async fn prove(
	ctx: &Ctx,
	project: &str,
	server: &Value,
	target: &Value,
	apps: &mut Vec<Deployed>,
	made: &mut Option<String>,
) -> Result<()> {
	let base = ctx.team_path(&format!("/projects/{project}/buckets"));
	let id = ctx
		.post(
			&base,
			&json!({"name": "media", "size_limit_mb": 64, "server_id": server}),
		)
		.await
		.context("create the bucket")?["id"]
		.to_string();
	*made = Some(id.clone());
	let one = format!("{base}/{id}");
	let volume = running(ctx, &one).await?["volume_id"].to_string();

	let app = add_image_app(ctx, project, "s3", server, SHELL_IMAGE, json!({})).await?;
	apps.push(app.clone());
	for field in [
		"S3_ENDPOINT",
		"S3_BUCKET",
		"S3_REGION",
		"S3_ACCESS_KEY_ID",
		"S3_SECRET_ACCESS_KEY",
	] {
		ctx.post(
			&app.app_path(ctx, "/env-vars"),
			&json!({"key": field, "value": format!("${{{{bucket.media.{field}}}}}")}),
		)
		.await
		.with_context(|| format!("wire {field}"))?;
	}
	app.deploy(ctx).await?;
	let container = sole_running(ctx, NODE, &app.app, 60).await?;
	exec(
		ctx,
		NODE,
		&container,
		&format!(
			"cd /tmp && echo hello-from-the-app > up.txt && curl -fsS -o /dev/null {SIGN} \
			 -H 'x-amz-content-sha256: UNSIGNED-PAYLOAD' -T up.txt {OBJECT}"
		),
	)
	.await
	.context("upload with the injected variables")?;
	let read = format!("curl -fsS {SIGN} -H 'x-amz-content-sha256: UNSIGNED-PAYLOAD' {OBJECT}");
	let got = exec(ctx, NODE, &container, &read).await?;
	ensure!(got.trim() == "hello-from-the-app", "read back {got:?}");

	let staging = ctx
		.post(
			&ctx.team_path(&format!("/projects/{project}/environments")),
			&json!({"name": "Staging", "slug": "staging"}),
		)
		.await?["id"]
		.clone();
	let other = add_image_app(
		ctx,
		project,
		"other",
		server,
		SHELL_IMAGE,
		json!({"environment_id": staging}),
	)
	.await?;
	apps.push(other.clone());
	other.deploy(ctx).await?;
	let outside = sole_running(ctx, NODE, &other.app, 60).await?;
	let engine = format!("podkit-bucket-{id}-");
	let names = podman(ctx, NODE, "ps --format '{{.Names}}'").await?;
	let engine = names
		.lines()
		.find(|n| n.starts_with(&engine))
		.context("the bucket's container does not run")?;
	let address = podman(
		ctx,
		NODE,
		&format!("inspect --format '{{{{range .NetworkSettings.Networks}}}}{{{{.IPAddress}}}}{{{{end}}}}' {engine}"),
	)
	.await?;
	for host in [format!("podkit-bucket-{id}"), address.trim().to_owned()] {
		let answer = exec(
			ctx,
			NODE,
			&outside,
			&format!("curl -sS -m 5 -o /dev/null http://{host}:3900/ 2>/dev/null; echo rc=$?"),
		)
		.await?;
		ensure!(
			matches!(answer.trim(), "rc=6" | "rc=7" | "rc=28"),
			"another environment reaches the bucket at {host}: {answer:?}"
		);
	}

	let backups = ctx.team_path(&format!("/projects/{project}/volumes/{volume}/backups"));
	ctx.put(
		&format!("{backups}/settings"),
		&json!({"target_id": target, "keep": 2, "consistency": "stop"}),
	)
	.await
	.context("choose the backup destination")?;
	let backup = ctx
		.post(&backups, &json!({}))
		.await
		.context("start the backup")?["id"]
		.clone();
	until("the backup is stored", 300, || async {
		let list = ctx.get(&backups).await?;
		let b = list
			.as_array()
			.and_then(|l| l.iter().find(|b| b["id"] == backup))
			.context("the backup is not listed")?;
		match b["status"].as_str() {
			Some("succeeded") => Ok(Some(())),
			Some("failed") => bail!("the backup failed: {}", b["error"]),
			_ => Ok(None),
		}
	})
	.await?;
	exec(
		ctx,
		NODE,
		&container,
		&format!(
			"curl -fsS -o /dev/null {SIGN} -H 'x-amz-content-sha256: UNSIGNED-PAYLOAD' -X DELETE {OBJECT}"
		),
	)
	.await
	.context("delete the object")?;
	ctx.post(
		&format!("{backups}/{backup}/restore"),
		&json!({"mode": "same", "confirm": "media-data"}),
	)
	.await
	.context("start the restore")?;
	// The restore stops the engine, writes the volume and starts it again.
	until("the object is back", 300, || async {
		Ok(exec(ctx, NODE, &container, &read)
			.await
			.ok()
			.filter(|got| got.trim() == "hello-from-the-app")
			.map(drop))
	})
	.await
}
