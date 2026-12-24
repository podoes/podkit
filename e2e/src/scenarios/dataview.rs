//! The database data view: read only as the database enforces it, and row edits behind the
//! team's write mode.

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use super::common::local_server;
use super::pitr::{create, database_ids, db_path, psql, remove, running};
use crate::ctx::Ctx;

/// A read-only statement cannot write, not even after it turns the read-only default off; 5000
/// rows come back as 1000; with write mode off a row edit is refused, and with it on one row
/// changes and the audit log shows it.
pub async fn live(ctx: &Ctx) -> Result<()> {
	let server = local_server(ctx, 180).await?["id"].clone();
	let project = ctx
		.post(
			&ctx.team_path("/projects"),
			&json!({"name": "E2E data view", "slug": format!("e2e-{}-dataview", ctx.run_id)}),
		)
		.await?["id"]
		.to_string();
	let proven = prove(ctx, &project, &server).await;
	let mut cleanup = Vec::new();
	for id in database_ids(ctx, &project).await? {
		cleanup.push(remove(ctx, &project, &id).await);
	}
	let off = write_mode(ctx, false).await;
	let deleted = ctx
		.delete(&ctx.team_path(&format!("/projects/{project}")))
		.await
		.context("delete the project")
		.map(drop);
	proven
		.and(cleanup.into_iter().collect::<Result<()>>())
		.and(off)
		.and(deleted)
}

async fn write_mode(ctx: &Ctx, on: bool) -> Result<()> {
	ctx.put(
		&ctx.team_path("/database-data"),
		&json!({"write_mode": on, "timeout_s": 10}),
	)
	.await
	.context("set the data view settings")
	.map(drop)
}

async fn prove(ctx: &Ctx, project: &str, server: &Value) -> Result<()> {
	let id = create(ctx, project, "browsed", server).await?;
	let container = running(ctx, project, &id, None).await?;
	psql(
		ctx,
		&container,
		"CREATE TABLE t (id int PRIMARY KEY, note text); INSERT INTO t VALUES (1, 'first')",
	)
	.await?;
	let query = db_path(ctx, project, &id, "/data/query");
	for sql in [
		"SET default_transaction_read_only = off",
		"SET default_transaction_read_only = off; DELETE FROM t",
		"DELETE FROM t",
		"DROP TABLE t",
		"CREATE TABLE u (n int)",
		"SELECT pg_sleep(30)",
	] {
		let answer = ctx.post(&query, &json!({ "sql": sql })).await;
		ensure!(answer.is_err(), "{sql} was not refused: {answer:?}");
	}
	let many = ctx
		.post(&query, &json!({"sql": "SELECT generate_series(1, 5000)"}))
		.await?;
	ensure!(
		many["rows"].as_array().is_some_and(|r| r.len() == 1000) && many["truncated"] == true,
		"5000 rows did not come back as 1000 and truncated"
	);

	let rows = db_path(ctx, project, &id, "/data/rows");
	let edit = json!({
		"schema": "public", "table": "t", "kind": "update", "confirm": "t",
		"old": {"id": "1", "note": "first"}, "set": {"note": "second"},
	});
	write_mode(ctx, false).await?;
	ensure!(
		ctx.post(&rows, &edit).await.is_err(),
		"a row was edited with write mode off"
	);
	write_mode(ctx, true).await?;
	ctx.post(&rows, &edit).await.context("edit one row")?;
	let note = psql(ctx, &container, "SELECT note FROM t WHERE id = 1").await?;
	ensure!(note == "second", "the row reads {note}");
	let audit = ctx.get(&ctx.team_path("/audit")).await?.to_string();
	ensure!(
		audit.contains("database.row.update"),
		"the audit log does not show the edit"
	);
	Ok(())
}
