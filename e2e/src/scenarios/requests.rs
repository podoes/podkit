//! The request log: what Traefik records of an application that asks for it.

use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use super::common::{Deployed, SHELL_IMAGE, add_image_app, local_server, set_proxy};
use super::containers;
use crate::ctx::{Ctx, until};

/// nginx that answers `/ok` with 200 and `/bad` with 502; anything else is its own 404.
const ANSWERS: &str = "printf 'server { listen 80; location /ok { return 200; } \
	location /bad { return 502; } }\\n' > /etc/nginx/conf.d/default.conf && nginx -s reload";

/// 100 requests with mixed 200, 404 and 502: the 5xx filter returns exactly the 502s, no query
/// string is stored, and switching the log off stops new lines. The lab's instance runs podgate,
/// which has no request log, so the server uses Traefik for the time of the scenario.
pub async fn live(ctx: &Ctx) -> Result<()> {
	let server = local_server(ctx, 180).await?["id"].clone();
	set_proxy(ctx, &server, json!("traefik")).await?;
	let ran = run(ctx, &server).await;
	let restored = set_proxy(ctx, &server, Value::Null).await;
	if let (Err(_), Err(e)) = (&ran, &restored) {
		eprintln!("putting the proxy back also failed: {e:#}");
	}
	ran.and(restored)
}

async fn run(ctx: &Ctx, server: &Value) -> Result<()> {
	let slug = format!("e2e-{}-requests", ctx.run_id);
	let project = ctx
		.post(
			&ctx.team_path("/projects"),
			&json!({"name": "E2E requests", "slug": slug}),
		)
		.await?["id"]
		.to_string();
	let proven = prove(ctx, &project, server).await;
	let deleted = ctx
		.delete(&ctx.team_path(&format!("/projects/{project}")))
		.await
		.context("delete the project")
		.map(drop);
	proven.and(deleted)
}

async fn prove(ctx: &Ctx, project: &str, server: &Value) -> Result<()> {
	let app = add_image_app(ctx, project, "requests", server, SHELL_IMAGE, json!({})).await?;
	let proven = record(ctx, &app).await;
	let removed = app.remove(ctx).await;
	proven.and(removed)
}

async fn send(ctx: &Ctx, app: &Deployed, path: &str) -> Result<u16> {
	Ok(cli::client()
		.get(format!("{}{path}", ctx.nodes.url("server", 80)?))
		.header("host", app.host())
		.timeout(Duration::from_secs(10))
		.send()
		.await?
		.status()
		.as_u16())
}

async fn search(ctx: &Ctx, app: &Deployed, query: &str) -> Result<Value> {
	ctx.get(&app.app_path(ctx, &format!("/requests{query}")))
		.await
}

async fn record(ctx: &Ctx, app: &Deployed) -> Result<()> {
	ctx.put(
		&app.app_path(ctx, "/requests/settings"),
		&json!({"enabled": true}),
	)
	.await
	.context("switch the request log on")?;
	app.deploy(ctx).await?;
	let container = containers::sole_running(ctx, "server", &app.app, 120).await?;
	containers::exec(ctx, "server", &container, ANSWERS).await?;
	until("the application answers as configured", 60, || async {
		Ok((send(ctx, app, "/bad").await? == 502).then_some(()))
	})
	.await?;
	// The warm-up is recorded as well; count from what is there once it settled.
	tokio::time::sleep(Duration::from_secs(5)).await;
	let before = search(ctx, app, "?status=5xx").await?["summary"]["matched"]
		.as_u64()
		.context("no count")?;
	let all_before = search(ctx, app, "").await?["summary"]["matched"]
		.as_u64()
		.context("no count")?;

	for n in 0..100 {
		let (path, want) = match n % 4 {
			0 => ("/bad?token=e2e-secret", 502),
			1 => ("/missing", 404),
			_ => ("/ok", 200),
		};
		let got = send(ctx, app, path).await?;
		ensure!(got == want, "{path} answered {got}, want {want}");
	}
	until("all 100 requests are recorded", 60, || async {
		let found = search(ctx, app, "").await?;
		Ok((found["summary"]["matched"] == all_before + 100).then_some(()))
	})
	.await?;
	let failed = search(ctx, app, "?status=5xx&limit=2000").await?;
	ensure!(
		failed["summary"]["matched"] == before + 25,
		"want {} 5xx, got {}",
		before + 25,
		failed["summary"]["matched"]
	);
	let lines = failed["requests"].as_array().context("no requests")?;
	ensure!(
		lines
			.iter()
			.all(|r| r["status"] == 502 && r["path"] == "/bad"),
		"the 5xx filter returned {failed}"
	);
	ensure!(
		!failed.to_string().contains("e2e-secret"),
		"a query string was stored"
	);

	ctx.put(
		&app.app_path(ctx, "/requests/settings"),
		&json!({"enabled": false}),
	)
	.await
	.context("switch the request log off")?;
	tokio::time::sleep(Duration::from_secs(5)).await;
	for _ in 0..5 {
		send(ctx, app, "/ok").await?;
	}
	tokio::time::sleep(Duration::from_secs(35)).await;
	let after = search(ctx, app, "").await?;
	ensure!(
		after["summary"]["matched"] == all_before + 100,
		"requests were recorded after the log was switched off: {}",
		after["summary"]["matched"]
	);
	Ok(())
}
