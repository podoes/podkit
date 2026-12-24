//! Connection pooling: a `PgBouncer` beside a Postgres database.

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use super::common::local_server;
use super::pitr::{
	ACCESS_KEY, BUCKET, SECRET_KEY, create, database_ids, db_path, psql, remove, restore, running,
};
use crate::ctx::{Ctx, until};

/// 200 clients through a pool of 20 hold at most 20 server connections; a new password works
/// with the same pooler container; a backup and a point-in-time restore of the pooled database
/// succeed.
pub async fn live(ctx: &Ctx) -> Result<()> {
	let server = local_server(ctx, 180).await?["id"].clone();
	let project = ctx
		.post(
			&ctx.team_path("/projects"),
			&json!({"name": "E2E pooler", "slug": format!("e2e-{}-pooler", ctx.run_id)}),
		)
		.await?["id"]
		.to_string();
	let target = ctx
		.post(
			&ctx.team_path("/backup-targets"),
			&json!({
				"name": "pooler-garage", "endpoint": "https://garage.test", "region": "garage",
				"bucket": BUCKET, "path_style": true,
				"access_key_id": ACCESS_KEY, "secret_access_key": SECRET_KEY,
			}),
		)
		.await
		.context("add the Garage bucket as a backup target")?["id"]
		.clone();
	let proven = prove(ctx, &project, &server, &target).await;
	let mut cleanup = Vec::new();
	for id in database_ids(ctx, &project).await? {
		cleanup.push(remove(ctx, &project, &id).await);
	}
	let target_gone = ctx
		.delete(&ctx.team_path(&format!("/backup-targets/{target}")))
		.await
		.context("delete the backup target")
		.map(drop);
	let deleted = ctx
		.delete(&ctx.team_path(&format!("/projects/{project}")))
		.await
		.context("delete the project")
		.map(drop);
	proven
		.and(cleanup.into_iter().collect::<Result<()>>())
		.and(target_gone)
		.and(deleted)
}

#[allow(
	clippy::too_many_lines,
	reason = "one scenario, in the order it happens"
)]
async fn prove(ctx: &Ctx, project: &str, server: &Value, target: &Value) -> Result<()> {
	let id = create(ctx, project, "pooled", server).await?;
	let first = running(ctx, project, &id, None).await?;
	ctx.put(
		&db_path(ctx, project, &id, "/settings"),
		&json!({"backup_target_id": target, "backup_keep": 2, "pitr_enabled": true}),
	)
	.await
	.context("turn point-in-time recovery on")?;
	let container = running(ctx, project, &id, Some(&first)).await?;
	ctx.put(
		&db_path(ctx, project, &id, "/pooler"),
		&json!({"pool_size": 20, "max_client_conn": 500}),
	)
	.await
	.context("turn pooling on")?;
	let pooler = pooler_container(ctx, project, &id).await?;
	let password = ctx.get(&db_path(ctx, project, &id, "")).await?["connection"]["password"]
		.as_str()
		.context("the token reveals no password")?
		.to_owned();
	let host = format!("podkit-pooler-{id}");

	// The load runs in the background of the database's container; the count is sampled
	// while it does.
	psql(
		ctx,
		&container,
		&format!(
			"COPY (SELECT 1) TO PROGRAM 'echo ''SELECT pg_sleep(0.05)'' > /tmp/q.sql; \
			 (PGPASSWORD={password} pgbench -n -c 200 -j 4 -T 30 -f /tmp/q.sql -h {host} -p 6432 -U podkit podkit \
			 > /tmp/bench.log 2>&1 &)'"
		),
	)
	.await?;
	let mut most = 0_u32;
	for _ in 0..10 {
		let n: u32 = psql(
			ctx,
			&container,
			"SELECT COUNT(*) FROM pg_stat_activity WHERE backend_type = 'client backend' \
			 AND usename = 'podkit' AND datname = 'podkit' AND client_addr IS NOT NULL",
		)
		.await?
		.parse()?;
		most = most.max(n);
		tokio::time::sleep(std::time::Duration::from_secs(1)).await;
	}
	ensure!(
		(1..=20).contains(&most),
		"200 clients held {most} server connections, want at most 20"
	);
	until("pgbench ends", 120, || async {
		let log = psql(ctx, &container, "SELECT pg_read_file('/tmp/bench.log')").await?;
		ensure!(!log.contains("FATAL"), "pgbench failed: {log}");
		Ok(log.contains("number of clients: 200").then_some(()))
	})
	.await?;

	psql(
		ctx,
		&container,
		"ALTER ROLE podkit PASSWORD 'rotated-e2e-password'",
	)
	.await?;
	let through = psql(
		ctx,
		&container,
		&format!(
			"CREATE TEMP TABLE out (line text); COPY out FROM PROGRAM \
			 'psql postgres://podkit:rotated-e2e-password@{host}:6432/podkit -Atc \"SELECT 7\"'; \
			 SELECT line FROM out"
		)
		.replace('"', "\\\""),
	)
	.await?;
	ensure!(
		through.ends_with('7'),
		"the new password did not pass through the pool: {through}"
	);
	ensure!(
		pooler_container(ctx, project, &id).await? == pooler,
		"the pooler was recreated"
	);

	let backup = ctx
		.post(&db_path(ctx, project, &id, "/backups"), &json!({}))
		.await
		.context("back up the pooled database")?["id"]
		.clone();
	until("the backup succeeds", 300, || async {
		let list = ctx.get(&db_path(ctx, project, &id, "/backups")).await?;
		let mine = list
			.as_array()
			.and_then(|l| l.iter().find(|b| b["id"] == backup))
			.context("the backup is not listed")?;
		ensure!(
			mine["status"] != "failed",
			"the backup failed: {}",
			mine["error"]
		);
		Ok((mine["status"] == "succeeded").then_some(()))
	})
	.await?;
	until("a base backup is stored", 480, || async {
		let o = ctx.get(&db_path(ctx, project, &id, "/pitr")).await?;
		Ok(o["base_backups"]
			.as_array()
			.is_some_and(|l| l.iter().any(|b| b["status"] == "succeeded"))
			.then_some(()))
	})
	.await?;
	psql(ctx, &container, "CREATE TABLE kept (n int)").await?;
	let after: i64 = psql(
		ctx,
		&container,
		"SELECT ceil(extract(epoch FROM clock_timestamp()))::bigint",
	)
	.await?
	.parse()?;
	tokio::time::sleep(std::time::Duration::from_secs(2)).await;
	psql(ctx, &container, "SELECT pg_switch_wal()").await?;
	until("the table's WAL is archived", 300, || async {
		let d = ctx.get(&db_path(ctx, project, &id, "")).await?;
		Ok(d["pitr_archived_until"]
			.as_i64()
			.is_some_and(|t| t > after)
			.then_some(()))
	})
	.await?;
	let end = ctx.get(&db_path(ctx, project, &id, "/pitr")).await?["restorable_until"]
		.as_str()
		.context("the archive has no end")?
		.to_owned();
	let (_, copy) = restore(ctx, project, &id, &end, "pooled-copy").await?;
	let kept = psql(ctx, &copy, "SELECT to_regclass('kept')").await?;
	ensure!(
		kept == "kept",
		"the restored database lacks the table: {kept}"
	);

	ctx.delete(&db_path(ctx, project, &id, "/pooler"))
		.await
		.context("turn pooling off")?;
	until("the pooler is gone", 120, || async {
		let gone = psql(
			ctx,
			&container,
			"SELECT COUNT(*) FROM pg_roles WHERE rolname = 'podkit_pooler'",
		)
		.await?;
		Ok((gone == "0").then_some(()))
	})
	.await
}

/// Waits until the pooler has a container; returns it.
async fn pooler_container(ctx: &Ctx, project: &str, id: &str) -> Result<String> {
	until("the pooler runs", 480, || async {
		let d = ctx.get(&db_path(ctx, project, id, "")).await?;
		ensure!(
			d["pooler"]["status_message"].is_null(),
			"the pooler failed: {}",
			d["pooler"]["status_message"]
		);
		Ok(d["pooler"]["container_id"].as_str().map(str::to_owned))
	})
	.await
}
