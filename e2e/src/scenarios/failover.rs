//! Automatic failover with the application's domain on another server's edge.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use super::common::{Deployed, create_app, local_server, server_active};
use super::containers::{containers, running};
use super::servers::enroll;
use crate::ctx::{Ctx, until};

const HOST: &str = "failover.e2e.test";
const CUT: &str = "e2e_cut";

/// `rootless` is the application's home and `rootful` its failover target. The domain is served
/// by the edge of the host's own server, which runs Traefik and never holds a copy: the domain
/// answers through the edge from the home server before the cut, and again, from the copy that
/// failover started on the target, after the home server loses the control plane.
pub async fn edge(ctx: &Ctx) -> Result<()> {
	let home = enroll(
		ctx,
		"rootless",
		"podkit",
		"/run/user/1000/podman/podman.sock",
	)
	.await?;
	let target = enroll(ctx, "rootful", "root", "/run/podman/podman.sock").await?;
	let edge = local_server(ctx, 180).await?["id"].clone();
	server_active(ctx, "rootless", 300).await?;
	server_active(ctx, "rootful", 300).await?;
	let servers = [home.clone(), target.clone(), edge.clone()];
	let ran = match use_traefik(ctx, &servers).await {
		Ok(()) => run(ctx, &home, &target, &edge).await,
		Err(e) => Err(e),
	};
	let restored = restore(ctx, &servers).await;
	if let (Err(_), Err(e)) = (&ran, &restored) {
		eprintln!("restoring the lab afterwards also failed: {e:#}");
	}
	ran.and(restored)
}

/// Every server serves through Traefik, which an edge needs, and the two that can run the
/// application have the private address the edge reaches them at and the shortest grace window.
async fn use_traefik(ctx: &Ctx, servers: &[Value; 3]) -> Result<()> {
	for id in servers {
		set_proxy(ctx, id, json!("traefik")).await?;
	}
	for (id, node) in [(&servers[0], "rootless"), (&servers[1], "rootful")] {
		ctx.put(
			&ctx.team_path(&format!("/servers/{id}/availability")),
			&json!({"private_address": ctx.nodes.ip(node)?, "failover_grace_s": 60}),
		)
		.await
		.with_context(|| format!("give {node} a private address"))?;
	}
	Ok(())
}

/// Undo what the scenario changed: the path to `rootless`, and every proxy choice.
async fn restore(ctx: &Ctx, servers: &[Value; 3]) -> Result<()> {
	unblock(ctx).await?;
	for id in servers {
		set_proxy(ctx, id, Value::Null).await?;
	}
	Ok(())
}

async fn set_proxy(ctx: &Ctx, id: &Value, proxy: Value) -> Result<()> {
	ctx.put(
		&ctx.team_path(&format!("/servers/{id}/proxy")),
		&json!({ "proxy": proxy }),
	)
	.await
	.with_context(|| format!("set the proxy of server {id}"))?;
	until(
		&format!("the proxy switch of server {id} ends"),
		300,
		|| async {
			let list = ctx.get(&ctx.team_path("/servers")).await?;
			let server = list
				.as_array()
				.and_then(|l| l.iter().find(|s| s["id"] == *id))
				.context("the server is gone")?;
			Ok(server["proxy_switch"].is_null().then_some(()))
		},
	)
	.await
}

async fn run(ctx: &Ctx, home: &Value, target: &Value, edge: &Value) -> Result<()> {
	let app = create_app(ctx, "failover", home).await?;
	let proven = prove(ctx, home, target, edge, &app).await;
	if proven.is_err() {
		let _ = unblock(ctx).await;
	}
	let deleted = app.delete(ctx).await;
	proven.and(deleted)
}

async fn prove(
	ctx: &Ctx,
	home: &Value,
	target: &Value,
	edge: &Value,
	app: &Deployed,
) -> Result<()> {
	let environment = application(ctx, app).await?["environment_id"].clone();
	ctx.put(
		&ctx.team_path(&format!(
			"/projects/{}/environments/{environment}/servers",
			app.project
		)),
		&json!({ "server_ids": [home, target] }),
	)
	.await
	.context("set the environment's pool")?;
	app.add_domain(ctx, HOST).await?;
	app.deploy(ctx).await?;
	ctx.put(&app.app_path(ctx, "/edge"), &json!({ "server_id": edge }))
		.await
		.context("serve the domain from the host's edge")?;

	let client = edge_client(ctx.nodes.ip("server")?)?;
	let before = until("the domain answers through the edge", 240, || async {
		Ok(answer(&client).await.ok())
	})
	.await?;
	// The edge's redeploy may still be replacing the first container.
	until("the application runs on rootless alone", 120, || async {
		let copies = [
			running(ctx, "rootless", &app.app).await?,
			running(ctx, "rootful", &app.app).await?,
			running(ctx, "server", &app.app).await?,
		];
		ensure!(
			copies == [1, 0, 0],
			"copies on rootless, rootful and the edge: {copies:?}"
		);
		Ok(Some(()))
	})
	.await?;

	until("failover can be turned on", 240, || async {
		ctx.put(&app.app_path(ctx, "/failover"), &json!({ "mode": "auto" }))
			.await
			.map(|_| Some(()))
	})
	.await?;
	// A renewal of the lease after the opt-in names the application; one comes every 30 seconds.
	tokio::time::sleep(Duration::from_secs(75)).await;
	until("the domain answers", 120, || async {
		Ok(answer(&client).await.ok())
	})
	.await?;

	// The failover window: a silent server is down after its grace window (60 s), and its lease
	// (2 min, plus a margin) has lapsed, so its copy has stopped before the other one starts.
	let cut = Instant::now();
	block(ctx).await?;
	health(ctx, "rootless", "down", 300).await?;
	until("the copy on rootless stops itself", 300, || async {
		Ok((running(ctx, "rootless", &app.app).await? == 0).then_some(()))
	})
	.await?;
	let after = until(
		"the domain answers through the edge from the moved copy",
		600,
		|| async { Ok(answer(&client).await.ok().filter(|h| *h != before)) },
	)
	.await?;
	eprintln!(
		"the domain answered again {}s after the cut",
		cut.elapsed().as_secs()
	);
	ensure!(
		cut.elapsed() < Duration::from_secs(600),
		"the domain took {}s to answer again",
		cut.elapsed().as_secs()
	);
	ensure!(
		application(ctx, app).await?["server_id"] == *target,
		"the application is not on rootful"
	);
	ensure!(
		running(ctx, "rootful", &app.app).await? == 1
			&& running(ctx, "server", &app.app).await? == 0,
		"rootful must run exactly one copy and the edge none"
	);
	one_move_succeeded(ctx, app).await?;

	// The old server comes back, goes through probation, and its stale copy is removed.
	unblock(ctx).await?;
	health(ctx, "rootless", "healthy", 300).await?;
	until("the stale copy on rootless is removed", 180, || async {
		Ok(containers(ctx, "rootless", &app.app)
			.await?
			.is_empty()
			.then_some(()))
	})
	.await?;
	let last = answer(&client).await?;
	ensure!(
		last == after,
		"the domain changed copy again: {after} then {last}"
	);
	Ok(())
}

/// The application, from its project's list: there is no route for one.
async fn application(ctx: &Ctx, app: &Deployed) -> Result<Value> {
	let list = ctx
		.get(&ctx.team_path(&format!("/projects/{}/applications", app.project)))
		.await?;
	let id: i64 = app.app.parse()?;
	list.as_array()
		.and_then(|l| l.iter().find(|a| a["id"] == id))
		.cloned()
		.context("the application is not in its project")
}

/// The application's move history is one move from `rootless` to `rootful`, and it succeeded.
async fn one_move_succeeded(ctx: &Ctx, app: &Deployed) -> Result<()> {
	until("the move ends", 300, || async {
		let moves = ctx.get(&app.app_path(ctx, "/moves")).await?;
		let moves = moves.as_array().context("moves is not a list")?;
		ensure!(moves.len() == 1, "{} moves: {moves:?}", moves.len());
		ensure!(
			moves[0]["from_server"] == "rootless" && moves[0]["to_server"] == "rootful",
			"{:?}",
			moves[0]
		);
		match moves[0]["status"].as_str() {
			Some("succeeded") => Ok(Some(())),
			Some("failed" | "cancelled") => bail!("the move did not succeed: {:?}", moves[0]),
			_ => Ok(None),
		}
	})
	.await
}

/// A client that reaches `HOST` at the edge. The edge's certificate comes from an ACME call the
/// lab does not answer, so it serves Traefik's own; the routing is what is proven here.
fn edge_client(ip: &str) -> Result<reqwest::Client> {
	let addr: SocketAddr = format!("{ip}:443").parse()?;
	reqwest::Client::builder()
		.tls_danger_accept_invalid_certs(true)
		.resolve(HOST, addr)
		.timeout(Duration::from_secs(10))
		.build()
		.context("build the client")
}

/// The container `whoami` names itself after, when the domain answers 200.
async fn answer(client: &reqwest::Client) -> Result<String> {
	let r = client.get(format!("https://{HOST}/")).send().await?;
	let status = r.status();
	let body = r.text().await?;
	ensure!(
		status.as_u16() == 200,
		"{status}: {}",
		body.chars().take(200).collect::<String>()
	);
	body.lines()
		.find_map(|l| l.strip_prefix("Hostname: "))
		.map(str::to_owned)
		.with_context(|| format!("no Hostname in {body:?}"))
}

async fn health(ctx: &Ctx, name: &str, want: &str, secs: u64) -> Result<()> {
	until(&format!("{name} is {want}"), secs, || async {
		let list = ctx.get(&ctx.team_path("/servers")).await?;
		let server = list
			.as_array()
			.and_then(|l| l.iter().find(|s| s["name"] == name))
			.context("the server is not in the team")?;
		Ok((server["health"] == want).then_some(()))
	})
	.await
}

/// The node drops everything the control plane sends it, as if the host had died.
async fn block(ctx: &Ctx) -> Result<()> {
	let from = ctx.nodes.ip("server")?;
	ctx.nodes
		.ssh(
			"rootless",
			&format!(
				"nft add table inet {CUT} && \
				 nft add chain inet {CUT} input '{{ type filter hook input priority -300; policy accept; }}' && \
				 nft add rule inet {CUT} input ip saddr {from} drop"
			),
		)
		.await
		.map(drop)
}

async fn unblock(ctx: &Ctx) -> Result<()> {
	ctx.nodes
		.ssh(
			"rootless",
			&format!("nft delete table inet {CUT} 2>/dev/null || true"),
		)
		.await
		.map(drop)
}
