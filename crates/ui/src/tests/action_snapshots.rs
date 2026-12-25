//! What the actions of the dashboard answer (the SSE body of each), once when they work and
//! once when they are refused, over the estate of `page_snapshots`. One file per page folder
//! in `snapshots/actions/`.
//!
//! To accept a change, then read the diff:
//! `PODKIT_SNAPSHOTS=update cargo test -p podkit-ui --all-features -- page_snapshots`

use std::fmt::Write as _;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::page_snapshots::{Walk, check, normalise, snapshot_dir, walk};
use crate::testing::{post_signals, send};
use crate::tests::scalar;

/// Ids the run itself made, in an address or a signal: the sequences start past the seed.
static CREATED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"job \d+").unwrap());

#[derive(Clone, Copy)]
enum As {
	Owner,
	Viewer,
}

/// One request: who sends it, where to (below team 1) and with which signals; `None` is a
/// GET, for the polls.
struct Case(&'static str, As, &'static str, Option<Value>);

use As::{Owner, Viewer};

fn post(name: &'static str, path: &'static str, signals: Value) -> Case {
	Case(name, Owner, path, Some(signals))
}

fn refused(name: &'static str, path: &'static str, signals: Value) -> Case {
	Case(name, Viewer, path, Some(signals))
}

fn poll(name: &'static str, path: &'static str) -> Case {
	Case(name, Owner, path, None)
}

async fn replies(walk: &Walk, cases: Vec<Case>) -> String {
	let mut file = String::new();
	for Case(name, who, path, signals) in cases {
		let uri = format!("/teams/1{path}");
		let cookie = Some(match who {
			Owner => walk.owner.as_str(),
			Viewer => walk.viewer.as_str(),
		});
		let (status, _, body) = match &signals {
			Some(signals) => post_signals(&walk.app, &uri, cookie, signals).await,
			None => send(&walk.app, "GET", &uri, cookie, None, None).await,
		};
		let body = normalise(&body);
		let body = CREATED.replace_all(&body, "job ID");
		let uri = normalise(&uri);
		let _ = writeln!(file, "## {name}: {uri} -> {}\n{body}", status.as_u16());
	}
	file
}

async fn snapshot(db: PgPool, folder: &str, cases: Vec<Case>) {
	let walk = walk(db).await;
	compare(folder, &replies(&walk, cases).await);
}

fn compare(folder: &str, now: &str) {
	let update = std::env::var("PODKIT_SNAPSHOTS").is_ok_and(|v| v == "update");
	std::fs::create_dir_all(snapshot_dir().join("actions")).unwrap();
	let wrong = check(&format!("actions/{folder}.txt"), folder, now, update);
	assert!(wrong.is_none(), "{}", wrong.unwrap_or_default());
}

#[sqlx::test(migrator = "podkit_core::db::MIGRATOR")]
async fn page_snapshots_actions_of_registries(db: PgPool) {
	let hub =
		json!({ "name": "hub", "url": "docker.io", "username": "u", "password": "secret-pw" });
	let edit = json!({ "ed_name": "ghcr", "ed_username": "bot", "ed_password": "secret-pw" });
	let cases = vec![
		post("create", "/registries", hub.clone()),
		refused("create refused", "/registries", hub.clone()),
		post(
			"create invalid",
			"/registries",
			json!({ "name": "", "password": "secret-pw" }),
		),
		post(
			"test new invalid",
			"/registries/test",
			json!({ "name": "x" }),
		),
		post("test new", "/registries/test", hub),
		post("test saved", "/registries/1/test", json!({})),
		post("test saved gone", "/registries/999/test", json!({})),
		post("edit", "/registries/1/edit", edit.clone()),
		refused("edit refused", "/registries/1/edit", edit),
		post("delete in use", "/registries/1/delete", json!({})),
		refused("delete refused", "/registries/1/delete", json!({})),
	];
	let walk = walk(db.clone()).await;
	let mut now = replies(&walk, cases).await;
	// Nothing pulls with it any more, so it can go.
	let free = "UPDATE applications SET registry_id = NULL WHERE id = $1 RETURNING id";
	scalar(&db, free, Some(2)).await;
	let delete = post("delete", "/registries/1/delete", json!({}));
	now += &replies(&walk, vec![delete]).await;
	compare("registries", &now);
}

#[sqlx::test(migrator = "podkit_core::db::MIGRATOR")]
async fn page_snapshots_actions_of_backups(db: PgPool) {
	const DB: &str = "/projects/1/databases/1/backups";
	let target = json!({
		"name": "second", "endpoint": "https://s3.example.com", "region": "eu-1", "bucket": "b",
		"prefix": "", "path_style": true, "access_key_id": "AKIA", "secret_access_key": "secret-key",
	});
	let local = json!({
		"name": "local", "endpoint": "http://localhost:9000", "region": "eu-1", "bucket": "b",
		"access_key_id": "AKIA", "secret_access_key": "secret-key",
	});
	let settings = json!({
		"backup_target_id": "1", "backup_schedule": "0 3 * * *", "backup_keep": "7",
		"pitr_enabled": false, "pitr_base_schedule": "",
	});
	let bad_keep = json!({ "backup_keep": "many" });
	let bad_cron =
		json!({ "backup_target_id": "1", "backup_schedule": "nope", "backup_keep": "7" });
	let cases = vec![
		post("destination add", "/backup-targets", target.clone()),
		post("destination add refused", "/backup-targets", local.clone()),
		post("destination test refused", "/backup-targets/test", local),
		refused("destination test forbidden", "/backup-targets/test", target),
		post("back up now", at(DB, ""), json!({})),
		post(
			"back up now stopped",
			"/projects/1/databases/2/backups",
			json!({}),
		),
		poll("history poll", at(DB, "/list")),
		poll(
			"history poll gone",
			"/projects/1/databases/999/backups/list",
		),
		post("schedule save", at(DB, "/settings"), settings),
		post("schedule bad cron", at(DB, "/settings"), bad_cron),
		post("schedule bad keep", at(DB, "/settings"), bad_keep),
		post(
			"pitr restore no time",
			at(DB, "/pitr/restore"),
			json!({ "pitr_name": "x" }),
		),
		post(
			"pitr restore off",
			at(DB, "/pitr/restore"),
			json!({ "pitr_time": "2026-01-01T10:00", "pitr_name": "copy" }),
		),
		post(
			"restore wrong name",
			at(DB, "/1/restore"),
			json!({ "confirm": "x" }),
		),
		post(
			"restore",
			at(DB, "/1/restore"),
			json!({ "confirm": "orders" }),
		),
		refused("delete refused", at(DB, "/2/delete"), json!({})),
		post("delete", at(DB, "/2/delete"), json!({})),
		post("drill run", at(DB, "/drills"), json!({})),
		refused("drill run refused", at(DB, "/drills"), json!({})),
		poll("drill poll", at(DB, "/drills/list")),
		poll(
			"drill poll gone",
			"/projects/1/databases/999/backups/drills/list",
		),
		post(
			"drill schedule",
			at(DB, "/drills/schedule"),
			json!({ "drill_schedule": "0 4 * * *" }),
		),
		post(
			"drill schedule bad",
			at(DB, "/drills/schedule"),
			json!({ "drill_schedule": "nope" }),
		),
		refused(
			"destination delete refused",
			"/backup-targets/1/delete",
			json!({}),
		),
		post("destination delete", "/backup-targets/1/delete", json!({})),
	];
	snapshot(db, "backups", cases).await;
}

/// `base` and `rest` as one path; the cases outlive no run.
fn at(base: &str, rest: &str) -> &'static str {
	Box::leak(format!("{base}{rest}").into_boxed_str())
}

#[sqlx::test(migrator = "podkit_core::db::MIGRATOR")]
async fn page_snapshots_actions_of_volumes(db: PgPool) {
	const NEW: &str = "/projects/1/volumes/new";
	let file =
		json!({ "vol_name": "a.conf", "vol_kind": "file", "vol_env": "1", "vol_content": "x" });
	let tmpfs = json!({ "vol_name": "tmp", "vol_kind": "tmpfs", "vol_env": "1", "vol_size": 32 });
	let cases = vec![
		post("new file", NEW, file.clone()),
		post(
			"new on the canvas",
			"/projects/1/volumes/new?canvas=true",
			tmpfs,
		),
		post("name taken", NEW, file.clone()),
		post(
			"no server",
			NEW,
			json!({ "vol_name": "d", "vol_kind": "data", "vol_env": "1" }),
		),
		post(
			"no source",
			NEW,
			json!({ "vol_name": "s", "vol_kind": "source", "vol_env": "1" }),
		),
		refused("new refused", NEW, file),
		// The page of one volume.
		post(
			"content",
			"/projects/1/volumes/2/content",
			json!({ "content": "server {}\r\n" }),
		),
		refused(
			"content refused",
			"/projects/1/volumes/2/content",
			json!({ "content": "" }),
		),
		post(
			"content and redeploy",
			"/projects/1/volumes/2/redeploy",
			json!({ "content": "a" }),
		),
		post(
			"content of a data volume",
			"/projects/1/volumes/1/redeploy",
			json!({ "content": "a" }),
		),
		post(
			"new file beside",
			"/projects/1/volumes/1/new-file",
			json!({ "file_name": "b.conf", "file_content": "y" }),
		),
		post(
			"new file unnamed",
			"/projects/1/volumes/1/new-file",
			json!({ "file_name": "" }),
		),
		post(
			"rename",
			"/projects/1/volumes/1/rename",
			json!({ "name": "media" }),
		),
		post(
			"rename empty",
			"/projects/1/volumes/1/rename",
			json!({ "name": "" }),
		),
		post(
			"attach",
			"/projects/1/volumes/1/attach",
			json!({ "attach_app": "4", "attach_path": "/data" }),
		),
		post(
			"attach nothing",
			"/projects/1/volumes/1/attach",
			json!({ "attach_app": "" }),
		),
		post("detach", "/projects/1/volumes/1/detach/4", json!({})),
		post("detach gone", "/projects/1/volumes/1/detach/999", json!({})),
		post("delete mounted", "/projects/1/volumes/1/delete", json!({})),
		post(
			"detach to delete",
			"/projects/1/volumes/3/detach/1",
			json!({}),
		),
		post("delete", "/projects/1/volumes/3/delete", json!({})),
	];
	snapshot(db, "volumes", cases).await;
}

#[sqlx::test(migrator = "podkit_core::db::MIGRATOR")]
async fn page_snapshots_actions_of_volume_backups(db: PgPool) {
	const APP: &str = "/projects/1/apps/1/volumes/1/backups";
	let settings = json!({ "vb_target": "1", "vb_schedule": "0 3 * * *", "vb_keep": "7", "vb_consistency": "live" });
	let cases = vec![
		post("back up", APP, json!({})),
		refused("back up refused", APP, json!({})),
		poll("poll", at(APP, "/list")),
		poll("poll gone", "/projects/1/apps/1/volumes/999/backups/list"),
		post("settings", at(APP, "/settings"), settings),
		post(
			"settings bad keep",
			at(APP, "/settings"),
			json!({ "vb_keep": "many" }),
		),
		post(
			"preview",
			at(APP, "/schedule"),
			json!({ "vb_schedule": "0 3 * * *" }),
		),
		post(
			"preview none",
			at(APP, "/schedule"),
			json!({ "vb_schedule": "" }),
		),
		post(
			"preview bad",
			at(APP, "/schedule"),
			json!({ "vb_schedule": "nope" }),
		),
		refused(
			"preview refused",
			at(APP, "/schedule"),
			json!({ "vb_schedule": "0 3 * * *" }),
		),
	];
	let walk = walk(db.clone()).await;
	let mut now = replies(&walk, cases).await;
	// The queued copy is done, so the volume is free again.
	let done = "UPDATE volume_backups SET status = 'failed' WHERE id > $1 AND status = 'queued' RETURNING id";
	scalar(&db, done, Some(1)).await;
	let cases = vec![
		post(
			"restore wrong name",
			at(APP, "/1/restore"),
			json!({ "vb_confirm": "x", "vb_mode": "same" }),
		),
		post(
			"restore",
			at(APP, "/1/restore"),
			json!({ "vb_confirm": "/app/uploads", "vb_mode": "same" }),
		),
		refused("delete refused", at(APP, "/1/delete"), json!({})),
		post("delete", at(APP, "/1/delete"), json!({})),
		post(
			"stack volume",
			"/projects/1/stacks/1/volumes/data/backups",
			json!({}),
		),
		post("own page", "/projects/1/volumes/1/backups", json!({})),
	];
	now += &replies(&walk, cases).await;
	compare("volume_backups", &now);
}

#[sqlx::test(migrator = "podkit_core::db::MIGRATOR")]
async fn page_snapshots_actions_of_cron(db: PgPool) {
	const CRON: &str = "/projects/1/cron";
	let form = json!({
		"environment": "1", "kind": "exec", "application_id": "1", "server_id": "",
		"name": "report", "image": "", "command": "true", "schedule": "*/5 * * * *",
		"timezone": "UTC", "timeout_s": "300", "concurrency": "skip", "max_retries": "0",
		"retry_backoff_s": "60", "enabled": true,
	});
	let mut bad = form.clone();
	bad["timeout_s"] = json!("soon");
	let cases = vec![
		post("create", CRON, form.clone()),
		post("create invalid", CRON, bad.clone()),
		post(
			"preview",
			at(CRON, "/preview"),
			json!({ "schedule": "0 3 * * *", "timezone": "UTC" }),
		),
		post(
			"preview bad",
			at(CRON, "/preview"),
			json!({ "schedule": "nope", "timezone": "UTC" }),
		),
		post("run", at(CRON, "/1/run"), json!({})),
		refused("run refused", at(CRON, "/1/run"), json!({})),
		poll("poll", at(CRON, "/1/runs?run=1")),
		poll("poll gone", at(CRON, "/999/runs")),
		post("cancel finished", at(CRON, "/1/runs/1/cancel"), json!({})),
	];
	let walk = walk(db.clone()).await;
	let mut now = replies(&walk, cases).await;
	let newest = "SELECT id FROM cron_runs WHERE task_id = $1 ORDER BY created_at DESC LIMIT 1";
	let run = scalar(&db, newest, Some(1)).await;
	let mut renamed = form;
	renamed["name"] = json!("renamed");
	let cancel = at(CRON, &format!("/1/runs/{run}/cancel"));
	let cases = vec![
		post("cancel", cancel, json!({})),
		post("save", at(CRON, "/1"), renamed),
		post("save invalid", at(CRON, "/1"), bad),
		post("pause", at(CRON, "/1/pause"), json!({})),
		refused("pause refused", at(CRON, "/1/pause"), json!({})),
		post("resume", at(CRON, "/1/resume"), json!({})),
		refused("delete refused", at(CRON, "/2/delete"), json!({})),
		post("delete", at(CRON, "/2/delete"), json!({})),
		poll("log gone", at(CRON, "/1/runs/999/log")),
	];
	now += &replies(&walk, cases).await;
	compare("cron", &now);
}

#[sqlx::test(migrator = "podkit_core::db::MIGRATOR")]
async fn page_snapshots_actions_of_stacks(db: PgPool) {
	const STACKS: &str = "/projects/1/stacks";
	const ONE: &str = "/projects/1/stacks/1";
	const GOOD: &str = "services:\n  web:\n    image: nginx:1.27\n";
	const BAD: &str = "services:\n  web:\n    image: nginx\n    build: .\n";
	let new = |compose: &str, env: &str| {
		json!({
			"name": "site", "server": "1", "compose": compose, "envText": env, "deploy": false,
			"environment": "1", "registry_id": "",
		})
	};
	let cases = vec![
		post("check", at(STACKS, "/validate"), new(GOOD, "")),
		post("check refused", at(STACKS, "/validate"), new(BAD, "")),
		post(
			"check bad variables",
			at(STACKS, "/validate"),
			new(GOOD, "nope"),
		),
		post("create refused", STACKS, new(BAD, "")),
		post("create bad variables", STACKS, new(GOOD, "nope")),
		post("create", STACKS, new(GOOD, "A=1")),
		post(
			"compose save",
			at(ONE, "/compose"),
			json!({ "compose": GOOD }),
		),
		post(
			"compose save refused",
			at(ONE, "/compose"),
			json!({ "compose": BAD }),
		),
		refused(
			"compose save forbidden",
			at(ONE, "/compose"),
			json!({ "compose": GOOD }),
		),
		post(
			"env set",
			at(ONE, "/env"),
			json!({ "envKey": "A", "envValue": "secret-value" }),
		),
		post(
			"env set refused",
			at(ONE, "/env"),
			json!({ "envKey": "1 bad", "envValue": "secret-value" }),
		),
		post(
			"env unset",
			at(ONE, "/env/unset"),
			json!({ "unsetKey": "A" }),
		),
		refused(
			"env unset refused",
			at(ONE, "/env/unset"),
			json!({ "unsetKey": "A" }),
		),
		post(
			"domain set",
			at(ONE, "/domains/grafana"),
			json!({ "h0": "web.example.com", "p0": "80" }),
		),
		post(
			"domain bad port",
			at(ONE, "/domains/grafana"),
			json!({ "h0": "web.example.com", "p0": "x" }),
		),
		post("domain clear", at(ONE, "/domains/grafana/clear"), json!({})),
		refused(
			"domain clear refused",
			at(ONE, "/domains/grafana/clear"),
			json!({}),
		),
		post("restart", at(ONE, "/services/grafana/restart"), json!({})),
		post("restart gone", at(ONE, "/services/nope/restart"), json!({})),
		post("stop", at(ONE, "/stop"), json!({})),
		refused("stop refused", at(ONE, "/stop"), json!({})),
		post("deploy", at(ONE, "/deploy"), json!({})),
		refused("deploy refused", at(ONE, "/deploy"), json!({})),
		post(
			"remove unconfirmed",
			"/projects/1/stacks/2/remove",
			json!({ "confirm": "x" }),
		),
		post(
			"remove",
			"/projects/1/stacks/2/remove",
			json!({ "confirm": "broken", "purge": false }),
		),
	];
	snapshot(db, "stacks", cases).await;
}
