//! Postgres major version upgrade: 17 to 18 through the API, and back.

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use super::common::local_server;
use super::pitr::{create, database_ids, db_path, psql, remove, running};
use crate::ctx::{Ctx, until};

const COUNTS: &str = "SELECT (SELECT count(*) FROM t) || ' ' || (SELECT last_value FROM s) || ' ' \
	|| (SELECT count(*) FROM pg_extension WHERE extname = 'citext') || ' ' \
	|| (SELECT count(*) FROM pg_database WHERE datname = 'other') || ' ' \
	|| (SELECT count(*) FROM pg_roles WHERE rolname = 'reader')";
const SEEDED: &str = "1000 4242 1 1 1";

/// A restore that fails leaves 17 running; an upgrade keeps rows, the sequence, a contrib
/// extension, a second database and role, and the same URL; the old volume exists and a roll
/// back brings the 17 database back.
pub async fn live(ctx: &Ctx) -> Result<()> {
	let server = local_server(ctx, 180).await?["id"].clone();
	let project = ctx
		.post(
			&ctx.team_path("/projects"),
			&json!({"name": "E2E upgrade", "slug": format!("e2e-{}-upgrade", ctx.run_id)}),
		)
		.await?["id"]
		.to_string();
	let proven = prove(ctx, &project, &server).await;
	let mut cleanup = Vec::new();
	for id in database_ids(ctx, &project).await? {
		cleanup.push(remove(ctx, &project, &id).await);
	}
	let deleted = ctx
		.delete(&ctx.team_path(&format!("/projects/{project}")))
		.await
		.context("delete the project")
		.map(drop);
	proven
		.and(cleanup.into_iter().collect::<Result<()>>())
		.and(deleted)
}

/// Upgrades to 18 and returns the finished upgrade, whatever its phase.
async fn upgrade(ctx: &Ctx, project: &str, id: &str) -> Result<Value> {
	ctx.post(
		&db_path(ctx, project, id, "/upgrade"),
		&json!({"version": "18", "acknowledge_warnings": true}),
	)
	.await
	.context("start the upgrade")?;
	ended(ctx, project, id).await
}

pub(super) async fn ended(ctx: &Ctx, project: &str, id: &str) -> Result<Value> {
	until("the upgrade ends", 900, || async {
		let upgrade = ctx.get(&db_path(ctx, project, id, "/upgrade")).await?["upgrade"].clone();
		match upgrade["phase"].as_str() {
			Some("done" | "failed" | "rolled_back") => Ok(Some(upgrade)),
			Some(_) => Ok(None),
			None => bail!("there is no upgrade"),
		}
	})
	.await
}

pub(super) async fn version(ctx: &Ctx, container: &str) -> Result<String> {
	psql(
		ctx,
		container,
		"SELECT current_setting('server_version_num')::int / 10000",
	)
	.await
}

async fn prove(ctx: &Ctx, project: &str, server: &Value) -> Result<()> {
	let id = create(ctx, project, "upgraded", server).await?;
	let first = running(ctx, project, &id, None).await?;
	for sql in [
		"CREATE EXTENSION citext",
		"CREATE TABLE t (x citext)",
		"INSERT INTO t SELECT n::text FROM generate_series(1, 1000) n",
		"CREATE SEQUENCE s",
		"SELECT setval('s', 4242)",
		"CREATE ROLE reader LOGIN PASSWORD 'reader-e2e'",
		"CREATE DATABASE other",
		// The check reads a table the dump loads after the one it guards.
		"CREATE TABLE zz_lookup (v int PRIMARY KEY)",
		"INSERT INTO zz_lookup VALUES (1)",
		"CREATE FUNCTION known(x int) RETURNS boolean LANGUAGE sql \
		 AS \\$\\$ SELECT EXISTS (SELECT 1 FROM public.zz_lookup WHERE v = x) \\$\\$",
		"CREATE TABLE aa_items (x int CHECK (public.known(x)))",
		"INSERT INTO aa_items VALUES (1)",
	] {
		psql(ctx, &first, sql).await?;
	}
	let url = ctx.get(&db_path(ctx, project, &id, "")).await?["connection"]["internal_url"].clone();

	let failed = upgrade(ctx, project, &id).await?;
	ensure!(
		failed["phase"] == "failed",
		"the restore did not fail: {failed}"
	);
	let container = running(ctx, project, &id, None).await?;
	ensure!(
		version(ctx, &container).await? == "17",
		"17 is not what runs after the failure"
	);
	ensure!(
		psql(ctx, &container, COUNTS).await? == SEEDED,
		"data changed"
	);

	for sql in [
		"DROP TABLE aa_items",
		"DROP FUNCTION known",
		"DROP TABLE zz_lookup",
	] {
		psql(ctx, &container, sql).await?;
	}
	let done = upgrade(ctx, project, &id).await?;
	ensure!(
		done["phase"] == "done",
		"the upgrade did not finish: {done}"
	);
	ensure!(
		done["kept_version"] == "17" && done["can_roll_back"] == true,
		"the old data is not kept: {done}"
	);
	let new = running(ctx, project, &id, None).await?;
	ensure!(version(ctx, &new).await? == "18", "18 is not what runs");
	ensure!(
		psql(ctx, &new, COUNTS).await? == SEEDED,
		"data was not carried over"
	);
	ensure!(
		ctx.get(&db_path(ctx, project, &id, "")).await?["connection"]["internal_url"] == url,
		"the URL changed"
	);

	psql(ctx, &new, "CREATE TABLE after_upgrade (x int)").await?;
	ctx.post(
		&db_path(ctx, project, &id, "/upgrade/rollback"),
		&json!({"confirm": "upgraded"}),
	)
	.await
	.context("roll back")?;
	let back = ended(ctx, project, &id).await?;
	ensure!(back["phase"] == "rolled_back", "not rolled back: {back}");
	let old = running(ctx, project, &id, None).await?;
	ensure!(version(ctx, &old).await? == "17", "17 is not what runs");
	ensure!(psql(ctx, &old, COUNTS).await? == SEEDED, "17 lost data");
	ensure!(
		psql(ctx, &old, "SELECT to_regclass('after_upgrade') IS NULL").await? == "t",
		"what 18 wrote is in 17"
	);

	ctx.delete(&db_path(ctx, project, &id, "/upgrade/kept-copy"))
		.await
		.context("delete the kept copy")?;
	until("the kept copy is gone", 240, || async {
		let u = ctx.get(&db_path(ctx, project, &id, "/upgrade")).await?;
		Ok(u["upgrade"]["kept_version"].is_null().then_some(()))
	})
	.await
}
