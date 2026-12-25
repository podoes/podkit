//! Two teams on the `local` server: what one forwards is only its own.

use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use super::common::{Deployed, SHELL_IMAGE, add_image_app, local_server};
use super::containers;
use crate::ctx::{Ctx, until};

const PORT: u16 = 18999;

/// nginx that answers every POST with 204 and prints its body, a stand-in for Loki. A request
/// body is only read, and so only logged, when nginx passes the request on.
const SINK: &str = r#"cat > /etc/nginx/conf.d/default.conf <<CONF
log_format body escape=none \$request_body;
server { listen 80; access_log /var/log/nginx/access.log body; location / { proxy_pass http://127.0.0.1:81; } }
server { listen 81; access_log off; return 204; }
CONF
exec nginx -g "daemon off;""#;

/// The administrator's two teams each run an application on `local`; one of them forwards to
/// a stand-in backend, which receives its application's lines and none of the other's.
pub async fn live(ctx: &Ctx) -> Result<()> {
	let slug = format!("e2e-{}-logteam", ctx.run_id);
	let session = cli::client()
		.post(format!("{}/api/v1/auth/login", ctx.url))
		.json(&json!({
			"email": std::env::var("PODKIT_EMAIL").context("PODKIT_EMAIL is not set")?,
			"password": std::env::var("PODKIT_PASSWORD").context("PODKIT_PASSWORD is not set")?,
		}))
		.send()
		.await?
		.error_for_status()
		.context("sign in")?
		.json::<Value>()
		.await?;
	let session = session["token"].as_str().context("no session token")?;
	let mut other = Ctx::from_env()?;
	other.api = cli::api::Api::new(cli::client(), &ctx.url, session);
	let team = other
		.post("/teams", &json!({"name": slug, "slug": slug}))
		.await
		.context("create the second team")?;
	other.team = team["id"].to_string();

	let proven = prove(ctx, &other).await;
	let gone = other
		.delete(&format!("/teams/{}?confirm={slug}", other.team))
		.await
		.context("delete the second team")
		.map(drop);
	proven.and(gone)
}

async fn prove(ctx: &Ctx, other: &Ctx) -> Result<()> {
	let first = application(ctx, "logs-a").await?;
	let proven = match application(other, "logs-b").await {
		Ok(second) => {
			let proven = forward(ctx, &first, other, &second).await;
			proven.and(second.delete(other).await)
		}
		Err(e) => Err(e),
	};
	proven.and(first.delete(ctx).await)
}

async fn application(ctx: &Ctx, label: &str) -> Result<Deployed> {
	let server = local_server(ctx, 180).await?["id"].clone();
	let slug = format!("e2e-{}-{label}", ctx.run_id);
	let project = ctx
		.post(
			&ctx.team_path("/projects"),
			&json!({"name": slug, "slug": slug}),
		)
		.await?["id"]
		.to_string();
	let app = add_image_app(ctx, &project, label, &server, SHELL_IMAGE, json!({})).await?;
	app.deploy(ctx).await?;
	Ok(app)
}

async fn forward(ctx: &Ctx, first: &Deployed, other: &Ctx, second: &Deployed) -> Result<()> {
	let sink = format!("e2e-{}-logsink", ctx.run_id);
	containers::podman(
		ctx,
		"server",
		&format!("run -d --name {sink} -p {PORT}:80 {SHELL_IMAGE} sh -c '{SINK}'"),
	)
	.await
	.context("start the stand-in backend")?;
	let settings = ctx.team_path("/logs/settings");
	let proven = async {
		let url = format!("http://{}:{PORT}", ctx.nodes.ip("server")?);
		ctx.put(
			&settings,
			&json!({"retention_days": 7, "max_mb": 1024, "export_kind": "loki", "export_url": url}),
		)
		.await
		.context("set forwarding up")?;
		let mine = format!("mine-{}", ctx.run_id);
		let theirs = format!("theirs-{}", ctx.run_id);
		// The other team's line is written first: had it been queued for this backend, it
		// would arrive no later than our own.
		for (ctx, app, line) in [(other, second, &theirs), (ctx, first, &mine)] {
			let container = containers::sole_running(ctx, "server", &app.app, 120).await?;
			containers::exec(
				ctx,
				"server",
				&container,
				&format!("echo {line} > /proc/1/fd/1"),
			)
			.await?;
		}
		until("our line reaches the backend", 120, || async {
			let got = containers::podman(ctx, "server", &format!("logs {sink}")).await?;
			Ok(got.contains(&mine).then_some(()))
		})
		.await?;
		tokio::time::sleep(Duration::from_secs(10)).await;
		let got = containers::podman(ctx, "server", &format!("logs {sink}")).await?;
		ensure!(
			!got.contains(&theirs),
			"the other team's line reached this team's backend: {got}"
		);
		Ok(())
	}
	.await;
	let off = ctx
		.put(
			&settings,
			&json!({"retention_days": 7, "max_mb": 1024, "export_kind": ""}),
		)
		.await
		.context("switch forwarding off")
		.map(drop);
	let removed = containers::podman(ctx, "server", &format!("rm -f {sink}"))
		.await
		.context("remove the stand-in backend")
		.map(drop);
	proven.and(off).and(removed)
}
