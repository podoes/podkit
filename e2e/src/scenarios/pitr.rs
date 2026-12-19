//! Point-in-time recovery of a Postgres database into a Garage bucket.

use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use super::common::local_server;
use crate::ctx::{Ctx, until};

const BUCKET: &str = "podkit-pitr";
const ACCESS_KEY: &str = "GK0123456789abcdef01234567";
const SECRET_KEY: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

/// A database with PITR on archives its WAL into the bucket of the lab's `garage` node. Rows are
/// written in two batches with the archive running between them; a restore to the time between
/// the batches has the first batch and not the second, and a restore to the end of the archive
/// has both, so the missing rows are the archive's doing and not an archive that never got them.
pub async fn restore_garage(ctx: &Ctx) -> Result<()> {
	let server = local_server(ctx, 180).await?["id"].clone();
	let project = ctx
		.post(
			&ctx.team_path("/projects"),
			&json!({"name": "E2E pitr", "slug": format!("e2e-{}-pitr", ctx.run_id)}),
		)
		.await?["id"]
		.to_string();
	let proven = prove(ctx, &project, &server).await;
	let deleted = ctx
		.delete(&ctx.team_path(&format!("/projects/{project}")))
		.await
		.map(drop);
	proven.and(deleted.context("delete the project"))
}

async fn prove(ctx: &Ctx, project: &str, server: &Value) -> Result<()> {
	let target = ctx
		.post(
			&ctx.team_path("/backup-targets"),
			&json!({
				"name": "garage", "endpoint": "https://garage.test", "region": "garage",
				"bucket": BUCKET, "path_style": true,
				"access_key_id": ACCESS_KEY, "secret_access_key": SECRET_KEY,
			}),
		)
		.await
		.context("add the Garage bucket as a backup target")?["id"]
		.clone();
	let source = create(ctx, project, "orders", server).await?;
	let ran = run(ctx, project, &source, &target).await;
	let mut cleanup = Vec::new();
	for id in database_ids(ctx, project).await? {
		cleanup.push(remove(ctx, project, &id).await);
	}
	let target_gone = ctx
		.delete(&ctx.team_path(&format!("/backup-targets/{target}")))
		.await
		.context("delete the backup target");
	ran.and(cleanup.into_iter().collect::<Result<()>>())
		.and(target_gone.map(drop))
}

async fn run(ctx: &Ctx, project: &str, source: &str, target: &Value) -> Result<()> {
	let first = running(ctx, project, source, None).await?;
	ctx.put(
		&db_path(ctx, project, source, "/settings"),
		&json!({"backup_target_id": target, "backup_keep": 2, "pitr_enabled": true}),
	)
	.await
	.context("turn point-in-time recovery on")?;
	// The container is recreated with the archive settings: a new one runs.
	let container = running(ctx, project, source, Some(&first)).await?;
	psql(
		ctx,
		&container,
		"CREATE TABLE orders (n int, batch text); SELECT pg_switch_wal()",
	)
	.await?;
	until("a base backup is stored", 480, || async {
		let o = ctx.get(&db_path(ctx, project, source, "/pitr")).await?;
		let bases = o["base_backups"].as_array().context("no base_backups")?;
		if let Some(failed) = bases.iter().find(|b| b["status"] == "failed") {
			bail!("a base backup failed: {}", failed["error"]);
		}
		Ok(bases
			.iter()
			.any(|b| b["status"] == "succeeded")
			.then_some(()))
	})
	.await?;

	psql(
		ctx,
		&container,
		"INSERT INTO orders SELECT g, 'a' FROM generate_series(1, 500) g",
	)
	.await?;
	let noted = rfc3339_now(ctx, &container).await?;
	// Longer than archive_timeout (60 s): the segment with rows A is complete before rows B.
	tokio::time::sleep(Duration::from_secs(70)).await;
	psql(
		ctx,
		&container,
		"INSERT INTO orders SELECT g, 'b' FROM generate_series(1, 300) g",
	)
	.await?;
	tokio::time::sleep(Duration::from_secs(3)).await;
	let after = epoch_now(ctx, &container).await?;
	tokio::time::sleep(Duration::from_secs(2)).await;
	psql(ctx, &container, "SELECT pg_switch_wal()").await?;
	// The archive reaches a segment that closed after rows B were committed.
	until("the WAL with rows B is archived", 300, || async {
		let d = ctx.get(&db_path(ctx, project, source, "")).await?;
		Ok(d["pitr_archived_until"]
			.as_i64()
			.is_some_and(|t| t > after)
			.then_some(()))
	})
	.await?;

	let (before_b, copy) = restore(ctx, project, source, &noted, "orders-before-b").await?;
	let a = count(ctx, &copy, "a").await?;
	let b = count(ctx, &copy, "b").await?;
	ensure!(
		(a.as_str(), b.as_str()) == ("500", "0"),
		"restored to {noted}: {a} rows A and {b} rows B, want 500 and 0"
	);
	remove(ctx, project, &before_b).await?;

	let end = ctx.get(&db_path(ctx, project, source, "/pitr")).await?["restorable_until"]
		.as_str()
		.context("the archive has no end")?
		.to_owned();
	let (_, copy) = restore(ctx, project, source, &end, "orders-at-end").await?;
	let a = count(ctx, &copy, "a").await?;
	let b = count(ctx, &copy, "b").await?;
	ensure!(
		(a.as_str(), b.as_str()) == ("500", "300"),
		"restored to the end of the archive ({end}): {a} rows A and {b} rows B, want 500 and 300"
	);
	let all = psql(ctx, &container, "SELECT count(*) FROM orders").await?;
	ensure!(all == "800", "the source has {all} rows, want 800");
	Ok(())
}

fn db_path(ctx: &Ctx, project: &str, id: &str, rest: &str) -> String {
	ctx.team_path(&format!("/projects/{project}/databases/{id}{rest}"))
}

async fn create(ctx: &Ctx, project: &str, name: &str, server: &Value) -> Result<String> {
	Ok(ctx
		.post(
			&ctx.team_path(&format!("/projects/{project}/databases")),
			&json!({"name": name, "engine": "postgres", "version": "17", "server_id": server}),
		)
		.await
		.context("create the database")?["id"]
		.to_string())
}

/// Waits until the database runs in a container other than `old`; returns the container. A
/// failed database is an error with its message.
async fn running(ctx: &Ctx, project: &str, id: &str, old: Option<&str>) -> Result<String> {
	until(&format!("database {id} runs"), 480, || async {
		let d = ctx.get(&db_path(ctx, project, id, "")).await?;
		match (d["status"].as_str(), d["container_id"].as_str()) {
			(Some("running"), Some(c)) if Some(c) != old => Ok(Some(c.to_owned())),
			(Some("failed"), _) => bail!("database {id} failed: {}", d["status_message"]),
			_ => Ok(None),
		}
	})
	.await
}

async fn database_ids(ctx: &Ctx, project: &str) -> Result<Vec<String>> {
	let list = ctx
		.get(&ctx.team_path(&format!("/projects/{project}/databases")))
		.await?;
	Ok(list
		.as_array()
		.map(|l| l.iter().map(|d| d["id"].to_string()).collect())
		.unwrap_or_default())
}

/// Deletes a database with its data and waits until its row is gone.
async fn remove(ctx: &Ctx, project: &str, id: &str) -> Result<()> {
	ctx.delete(&db_path(ctx, project, id, "?purge_data=true"))
		.await
		.with_context(|| format!("delete database {id}"))?;
	until(&format!("database {id} is deleted"), 240, || async {
		Ok(database_ids(ctx, project)
			.await?
			.iter()
			.all(|d| d != id)
			.then_some(()))
	})
	.await
}

/// Restores to `at` as a new database; returns its id and its container once it runs.
async fn restore(
	ctx: &Ctx,
	project: &str,
	source: &str,
	at: &str,
	name: &str,
) -> Result<(String, String)> {
	let copy = ctx
		.post(
			&db_path(ctx, project, source, "/pitr/restore"),
			&json!({"target_time": at, "name": name}),
		)
		.await
		.with_context(|| format!("restore to {at}"))?["database_id"]
		.to_string();
	// The restore job first reports a container it later replaces, so the id is read again with
	// every attempt: the database counts as restored once the container it has now answers as
	// promoted.
	let container = until(&format!("{name} has promoted"), 480, || async {
		let d = ctx.get(&db_path(ctx, project, &copy, "")).await?;
		match (d["status"].as_str(), d["container_id"].as_str()) {
			(Some("failed"), _) => bail!("database {copy} failed: {}", d["status_message"]),
			(Some("running"), Some(c)) => {
				let answer = psql_once(ctx, c, "SELECT pg_is_in_recovery()").await;
				Ok(answer.is_ok_and(|a| a == "f").then(|| c.to_owned()))
			}
			_ => Ok(None),
		}
	})
	.await?;
	Ok((copy, container))
}

async fn count(ctx: &Ctx, container: &str, batch: &str) -> Result<String> {
	psql(
		ctx,
		container,
		&format!("SELECT count(*) FROM orders WHERE batch = '{batch}'"),
	)
	.await
}

/// The database's own clock, the one recovery targets are compared with.
async fn rfc3339_now(ctx: &Ctx, container: &str) -> Result<String> {
	psql(
		ctx,
		container,
		"SELECT to_char(clock_timestamp() AT TIME ZONE 'UTC', 'YYYY-MM-DD') || 'T' || \
		 to_char(clock_timestamp() AT TIME ZONE 'UTC', 'HH24:MI:SS.US') || 'Z'",
	)
	.await
}

async fn epoch_now(ctx: &Ctx, container: &str) -> Result<i64> {
	psql(
		ctx,
		container,
		"SELECT floor(extract(epoch FROM clock_timestamp()))::bigint",
	)
	.await?
	.parse()
	.context("the database's clock")
}

/// What `sql` prints in the database's own `psql`. The container is "running" while the image's
/// first start still restarts the server once, so the first calls can find no socket.
async fn psql(ctx: &Ctx, container: &str, sql: &str) -> Result<String> {
	until(
		&format!("psql answers in container {container}"),
		120,
		|| async { Ok(psql_once(ctx, container, sql).await.ok()) },
	)
	.await
}

/// One try of [`psql`]: an error when the container, its socket or the query is not there yet.
async fn psql_once(ctx: &Ctx, container: &str, sql: &str) -> Result<String> {
	// Through the user manager: `podman exec` puts the process in the container's cgroup, which
	// only a process of the user's systemd session may do.
	let cmd = format!(
		"cd /tmp && systemd-run --user --machine=podkit@ --quiet --pipe --wait \
		 /run/current-system/sw/bin/podman exec {container} psql -U podkit -d podkit -tA -c \"{sql}\""
	);
	Ok(ctx.nodes.ssh("server", &cmd).await?.trim().to_owned())
}
