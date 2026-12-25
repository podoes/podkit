//! An upgrade that loses its agent or its control plane, and point-in-time recovery on both
//! sides of one.

use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use super::common::local_server;
use super::containers::podman;
use super::pitr::{
	ACCESS_KEY, BUCKET, SECRET_KEY, archived, base_stored, create, database_ids, db_path, psql,
	remove, restore, rfc3339_now, running,
};
use super::proxy::AGENT;
use super::upgrade::{ended, version};
use crate::ctx::{Ctx, until};

/// Enough rows that the copy lasts some seconds on the lab's two cores.
const ROWS: &str = "2000000";
const COUNTS: &str = "SELECT count(*) || ' ' || sum(id) || ' ' || sum(length(pad)) FROM big";

/// Creates a project, runs `prove` in it, and removes it with its databases whatever happened.
async fn in_project<F>(ctx: &Ctx, label: &str, prove: F) -> Result<()>
where
	F: AsyncFnOnce(&str, &Value) -> Result<()>,
{
	let server = local_server(ctx, 180).await?["id"].clone();
	let project = ctx
		.post(
			&ctx.team_path("/projects"),
			&json!({"name": format!("E2E {label}"), "slug": format!("e2e-{}-{label}", ctx.run_id)}),
		)
		.await?["id"]
		.to_string();
	let proven = prove(&project, &server).await;
	let mut cleanup = Vec::new();
	for id in database_ids(ctx, &project).await? {
		// A database is not deleted while an upgrade of it is open.
		let upgrade = ctx.get(&db_path(ctx, &project, &id, "/upgrade")).await;
		let open = upgrade.is_ok_and(|u| {
			u["upgrade"]["phase"]
				.as_str()
				.is_some_and(|p| !matches!(p, "done" | "failed" | "rolled_back"))
		});
		if open {
			cleanup.push(ended(ctx, &project, &id).await.map(drop));
		}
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

async fn start(ctx: &Ctx, project: &str, id: &str) -> Result<()> {
	// The job that removed an earlier partial copy can still be ending.
	until("the upgrade starts", 120, || async {
		ctx.post(
			&db_path(ctx, project, id, "/upgrade"),
			&json!({"version": "18", "acknowledge_warnings": true}),
		)
		.await
		.map(|_| Some(()))
	})
	.await
}

/// The phase of the newest upgrade, polled often enough to see one that lasts seconds.
async fn reaches(ctx: &Ctx, project: &str, id: &str, phase: &str) -> Result<()> {
	let waited = tokio::time::timeout(Duration::from_secs(300), async {
		loop {
			let upgrade = ctx.get(&db_path(ctx, project, id, "/upgrade")).await?;
			match upgrade["upgrade"]["phase"].as_str() {
				Some(p) if p == phase => return Ok(()),
				Some("done" | "failed" | "rolled_back") => {
					bail!("the upgrade ended before it was {phase}: {upgrade}")
				}
				_ => tokio::time::sleep(Duration::from_millis(100)).await,
			}
		}
	})
	.await;
	waited.with_context(|| format!("the upgrade never reached {phase}"))?
}

/// Kills the agent as soon as the new server reports rows arriving.
async fn kill_agent_mid_copy(ctx: &Ctx, id: &str) -> Result<()> {
	// One shell on the node, inside the user's systemd session as `podman exec` needs, so that
	// nothing lies between seeing the copy and the kill.
	let script = format!(
		"i=0; until [ \"$(/run/current-system/sw/bin/podman exec podkit-upgrade-dst-{id} \
		 psql -h /var/run/postgresql -p 5433 -U podkit -d postgres -tAc \
		 \"SELECT count(*) FROM pg_stat_progress_copy WHERE tuples_processed > 0\" 2>/dev/null)\" = 1 ]; \
		 do i=$((i+1)); [ $i -lt 900 ] || exit 1; /run/current-system/sw/bin/sleep 0.2; done; \
		 /run/current-system/sw/bin/systemctl --user kill --signal=SIGKILL podkit-agent.service"
	);
	ctx.nodes
		.ssh(
			"server",
			&format!(
				"cd /tmp && systemd-run --user --machine=podkit@ --quiet --pipe --wait --expand-environment=no \
				 /run/current-system/sw/bin/sh -c '{script}'"
			),
		)
		.await
		.context("kill the agent in the middle of the copy")
		.map(drop)
}

/// Kills the control plane and reads, before systemd brings it back, the phase it left stored.
async fn kill_server_swapped(ctx: &Ctx, id: &str) -> Result<()> {
	let stored = ctx
		.nodes
		.ssh(
			"server",
			&format!(
				"{AGENT} kill --signal=SIGKILL podkit-server.service && psql -h 127.0.0.1 -U podkit -d podkit -tAc \
				 \"SELECT phase FROM database_upgrades WHERE database_id = {id} ORDER BY id DESC LIMIT 1\""
			),
		)
		.await
		.context("kill the control plane")?;
	ensure!(
		stored.trim() == "swapped",
		"the control plane was killed too late: the stored phase was {stored:?}"
	);
	Ok(())
}

/// Exactly one container serves the database, it runs `major` with every row, the URL is the
/// one from before, and nothing of the upgrade is left running.
async fn serves(
	ctx: &Ctx,
	project: &str,
	id: &str,
	major: &str,
	seeded: &str,
	url: &Value,
) -> Result<()> {
	let container = running(ctx, project, id, None).await?;
	let served = podman(
		ctx,
		"server",
		&format!("ps --no-trunc -q --filter name=^podkit-db-{id}-"),
	)
	.await?;
	ensure!(
		served.split_whitespace().eq([container.as_str()]),
		"{container} is not the one container of the database: {served:?}"
	);
	let left = podman(ctx, "server", "ps -a -q --filter name=^podkit-upgrade-").await?;
	ensure!(
		left.trim().is_empty(),
		"upgrade containers are left: {left}"
	);
	let runs = version(ctx, &container).await?;
	ensure!(runs == major, "{runs} serves, not {major}");
	let counts = psql(ctx, &container, COUNTS).await?;
	ensure!(counts == seeded, "rows were lost: {counts}, not {seeded}");
	let now = ctx.get(&db_path(ctx, project, id, "")).await?["connection"]["internal_url"].clone();
	ensure!(now == *url, "the URL changed");
	Ok(())
}

/// The agent is killed while the rows are being copied: the upgrade fails and the old version
/// serves. The control plane is killed once the swap is stored: the new version comes up.
pub async fn interrupted(ctx: &Ctx) -> Result<()> {
	in_project(ctx, "upgrade-cut", async |project, server| {
		let id = create(ctx, project, "cut", server).await?;
		let container = running(ctx, project, &id, None).await?;
		for sql in [
			"CREATE TABLE big (id int PRIMARY KEY, pad text)".to_owned(),
			format!(
				"INSERT INTO big SELECT g, repeat(md5(g::text), 4) FROM generate_series(1, {ROWS}) g"
			),
		] {
			psql(ctx, &container, &sql).await?;
		}
		let seeded = psql(ctx, &container, COUNTS).await?;
		ensure!(seeded.starts_with(ROWS), "seeded {seeded}");
		let url =
			ctx.get(&db_path(ctx, project, &id, "")).await?["connection"]["internal_url"].clone();

		start(ctx, project, &id).await?;
		reaches(ctx, project, &id, "copying").await?;
		kill_agent_mid_copy(ctx, &id).await?;
		let cut = ended(ctx, project, &id).await?;
		ensure!(
			cut["phase"] == "failed" && cut["error"].is_string(),
			"the cut copy did not fail: {cut}"
		);
		serves(ctx, project, &id, "17", &seeded, &url).await?;
		until("the partial copy is removed", 240, || async {
			let u = ctx.get(&db_path(ctx, project, &id, "/upgrade")).await?;
			Ok(u["upgrade"]["kept_version"].is_null().then_some(()))
		})
		.await?;

		start(ctx, project, &id).await?;
		reaches(ctx, project, &id, "swapped").await?;
		kill_server_swapped(ctx, &id).await?;
		let done = ended(ctx, project, &id).await?;
		ensure!(
			done["phase"] == "done",
			"the upgrade did not finish: {done}"
		);
		serves(ctx, project, &id, "18", &seeded, &url).await
	})
	.await
}

/// The rows of each batch a restored copy holds, as `a b c d`.
async fn batches(ctx: &Ctx, container: &str) -> Result<String> {
	psql(
		ctx,
		container,
		"SELECT concat_ws(' ', count(*) FILTER (WHERE batch = 'a'), \
		 count(*) FILTER (WHERE batch = 'b'), count(*) FILTER (WHERE batch = 'c'), \
		 count(*) FILTER (WHERE batch = 'd')) FROM orders",
	)
	.await
}

async fn insert(ctx: &Ctx, container: &str, batch: &str, rows: u32) -> Result<()> {
	psql(
		ctx,
		container,
		&format!("INSERT INTO orders SELECT g, '{batch}' FROM generate_series(1, {rows}) g"),
	)
	.await
	.map(drop)
}

/// Restores to `at`, checks what the copy holds and which version it is, and removes it.
async fn restored(
	ctx: &Ctx,
	project: &str,
	source: &str,
	at: &str,
	major: &str,
	holds: &str,
) -> Result<()> {
	let name = format!("orders-on-{major}");
	let (copy, container) = restore(ctx, project, source, at, &name).await?;
	let got = batches(ctx, &container).await?;
	ensure!(got == holds, "restored to {at}: {got}, want {holds}");
	let runs = version(ctx, &container).await?;
	ensure!(runs == major, "the copy runs {runs}, not {major}");
	remove(ctx, project, &copy).await
}

/// A restore to a moment after the upgrade uses the new archive. One to a moment before it is
/// refused until the upgrade is rolled back, as `docs/database-upgrades.md` says.
pub async fn pitr(ctx: &Ctx) -> Result<()> {
	let target = ctx
		.post(
			&ctx.team_path("/backup-targets"),
			&json!({
				"name": "upgrade-garage", "endpoint": "https://garage.test", "region": "garage",
				"bucket": BUCKET, "path_style": true,
				"access_key_id": ACCESS_KEY, "secret_access_key": SECRET_KEY,
			}),
		)
		.await
		.context("add the Garage bucket as a backup target")?["id"]
		.clone();
	let proven = in_project(ctx, "upgrade-pitr", async |project, server| {
		around_the_upgrade(ctx, project, server, &target).await
	})
	.await;
	let target_gone = ctx
		.delete(&ctx.team_path(&format!("/backup-targets/{target}")))
		.await
		.context("delete the backup target")
		.map(drop);
	proven.and(target_gone)
}

async fn around_the_upgrade(
	ctx: &Ctx,
	project: &str,
	server: &Value,
	target: &Value,
) -> Result<()> {
	let id = create(ctx, project, "orders", server).await?;
	let first = running(ctx, project, &id, None).await?;
	ctx.put(
		&db_path(ctx, project, &id, "/settings"),
		&json!({"backup_target_id": target, "backup_keep": 2, "pitr_enabled": true}),
	)
	.await
	.context("turn point-in-time recovery on")?;
	let old = running(ctx, project, &id, Some(&first)).await?;
	psql(ctx, &old, "CREATE TABLE orders (n int, batch text)").await?;
	base_stored(ctx, project, &id).await?;
	insert(ctx, &old, "a", 500).await?;
	let before = rfc3339_now(ctx, &old).await?;
	insert(ctx, &old, "b", 300).await?;
	archived(ctx, project, &id, &old).await?;

	start(ctx, project, &id).await?;
	let done = ended(ctx, project, &id).await?;
	ensure!(
		done["phase"] == "done",
		"the upgrade did not finish: {done}"
	);
	let new = running(ctx, project, &id, None).await?;
	base_stored(ctx, project, &id).await?;
	insert(ctx, &new, "c", 200).await?;
	let after = rfc3339_now(ctx, &new).await?;
	insert(ctx, &new, "d", 100).await?;
	archived(ctx, project, &id, &new).await?;
	restored(ctx, project, &id, &after, "18", "500 300 200 0").await?;

	let refused = restore(ctx, project, &id, &before, "too-early").await;
	let why = refused
		.err()
		.map(|e| format!("{e:#}"))
		.context("a restore to before the upgrade was taken without a roll back")?;
	ensure!(
		why.contains("before the oldest base backup"),
		"refused for another reason: {why}"
	);

	ctx.post(
		&db_path(ctx, project, &id, "/upgrade/rollback"),
		&json!({"confirm": "orders"}),
	)
	.await
	.context("roll back")?;
	let back = ended(ctx, project, &id).await?;
	ensure!(back["phase"] == "rolled_back", "not rolled back: {back}");
	running(ctx, project, &id, None).await?;
	restored(ctx, project, &id, &before, "17", "500 0 0 0").await
}
