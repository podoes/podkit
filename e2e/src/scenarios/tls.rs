//! Certificates from an ACME CA.

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use super::common::{
	Deployed, Session, add_app, create_app, local_server, server_active, set_proxy,
};
use super::containers::{podman, running, sole_running};
use super::servers::enroll;
use crate::ctx::{Ctx, until};
use crate::remote::{IN_PODKIT_SESSION, line};

const HOST: &str = "whoami.e2e.test";
const EDGE_HOST: &str = "failover.e2e.test";
const CA: &str = "/etc/podkit-e2e/pebble-ca.pem";

/// A custom domain on a remote server gets a certificate from pebble, from the podgate the
/// instance runs by default. The lab's `acme` node resolves the host name to the `rootless`
/// node, so no DNS call is needed.
pub async fn acme_pebble_podgate(ctx: &Ctx) -> Result<()> {
	let id = enroll(
		ctx,
		"rootless",
		"podkit",
		"/run/user/1000/podman/podman.sock",
	)
	.await?;
	server_active(ctx, "rootless", 300).await?;
	let app = create_app(ctx, "tls", &id).await?;
	let served = serve(ctx, &app, HOST, "rootless").await;
	if let Err(e) = served {
		return Err(e.context(podgate_logs(ctx).await));
	}
	app.delete(ctx).await
}

/// The same with the server on Traefik, which the server's own proxy setting chooses over the
/// instance's podgate. The server goes back to the instance's proxy on every path out.
pub async fn acme_pebble_traefik(ctx: &Ctx) -> Result<()> {
	let id = enroll(
		ctx,
		"rootless",
		"podkit",
		"/run/user/1000/podman/podman.sock",
	)
	.await?;
	server_active(ctx, "rootless", 300).await?;
	set_proxy(ctx, &id, json!("traefik")).await?;
	let ran = traefik_app(ctx, &id).await;
	let restored = set_proxy(ctx, &id, Value::Null).await;
	if let (Err(_), Err(e)) = (&ran, &restored) {
		eprintln!("putting the proxy back also failed: {e:#}");
	}
	ran.and(restored)
}

async fn traefik_app(ctx: &Ctx, id: &Value) -> Result<()> {
	let app = create_app(ctx, "tls-traefik", id).await?;
	let proven = serve(ctx, &app, HOST, "rootless").await;
	let proven = with_traefik_logs(ctx, "rootless", proven).await;
	let deleted = app.delete(ctx).await;
	proven.and(deleted)
}

/// The domain's certificate comes from pebble when Traefik on the edge, the local server, holds
/// it for an application that runs on `rootless`: both servers run Traefik and the edge sends
/// the requests to the application's server over its private address. Only the certificate
/// chain pebble made is trusted, so a 200 is proof that the edge's ACME order succeeded.
pub async fn acme_pebble_edge(ctx: &Ctx) -> Result<()> {
	let home = enroll(
		ctx,
		"rootless",
		"podkit",
		"/run/user/1000/podman/podman.sock",
	)
	.await?;
	let edge = local_server(ctx, 180).await?["id"].clone();
	server_active(ctx, "rootless", 300).await?;
	let servers = [home, edge];
	let ran = match edge_traefik(ctx, &servers).await {
		Ok(()) => edge_app(ctx, &servers[0], &servers[1]).await,
		Err(e) => Err(e),
	};
	let mut restored = Ok(());
	for id in &servers {
		restored = restored.and(set_proxy(ctx, id, Value::Null).await);
	}
	if let (Err(_), Err(e)) = (&ran, &restored) {
		eprintln!("putting the proxies back also failed: {e:#}");
	}
	ran.and(restored)
}

/// A live domain pointed from one application at another on the canvas: the request reaches the
/// new application, served with the very certificate the old one had.
pub async fn repoint_live(ctx: &Ctx) -> Result<()> {
	let id = enroll(
		ctx,
		"rootless",
		"podkit",
		"/run/user/1000/podman/podman.sock",
	)
	.await?;
	server_active(ctx, "rootless", 300).await?;
	set_proxy(ctx, &id, json!("traefik")).await?;
	let ran = repoint_apps(ctx, &id).await;
	let restored = set_proxy(ctx, &id, Value::Null).await;
	if let (Err(_), Err(e)) = (&ran, &restored) {
		eprintln!("putting the proxy back also failed: {e:#}");
	}
	ran.and(restored)
}

async fn repoint_apps(ctx: &Ctx, server: &Value) -> Result<()> {
	let old = create_app(ctx, "repoint", server).await?;
	let new = add_app(ctx, &old.project, "repoint-new", server).await?;
	let proven = repoint(ctx, &old, &new).await;
	let proven = with_traefik_logs(ctx, "rootless", proven).await;
	let new_gone = new.remove(ctx).await;
	proven.and(new_gone).and(old.delete(ctx).await)
}

/// The certificate `host` is served with, and the `Hostname:` of who answered.
async fn served_by(client: &reqwest::Client, host: &str) -> Result<(Vec<u8>, String)> {
	let r = client.get(format!("https://{host}/")).send().await?;
	let certificate = r
		.extensions()
		.get::<reqwest::tls::TlsInfo>()
		.and_then(reqwest::tls::TlsInfo::peer_certificate)
		.context("the answer carries no certificate")?
		.to_vec();
	let body = r.error_for_status()?.text().await?;
	let by = hostname_of(&body)
		.context("not a whoami answer")?
		.to_owned();
	Ok((certificate, by))
}

async fn repoint(ctx: &Ctx, old: &Deployed, new: &Deployed) -> Result<()> {
	old.add_domain(ctx, HOST).await?;
	old.deploy(ctx).await?;
	new.deploy(ctx).await?;
	let ip = ctx.nodes.ip("rootless")?;
	let (certificate, _) = until("the old application serves the domain", 180, || async {
		let client = pebble_client(HOST, ip).await?;
		served_by(&client, HOST).await.map(Some)
	})
	.await?;

	let domain = ctx.get(&old.app_path(ctx, "/domains")).await?[0]["id"].to_string();
	let session = Session::open(ctx).await?;
	session
		.post(
			&ctx.team_path(&format!("/projects/{}/canvas/wire", old.project)),
			&json!({"cvFrom": format!("w-{domain}"), "cvTo": format!("a-{}", new.app)}),
		)
		.await
		.context("point the domain at the new application")?;
	// The new application first; its success redeploys the old one without the domain.
	let queued = new.deployments(ctx).await?;
	ensure!(
		queued.len() == 2,
		"the re-point queued no deployment: {queued:?}"
	);
	new.wait_running(ctx, &queued[0]["id"].to_string()).await?;
	let released = until("the old application is redeployed", 120, || async {
		let list = old.deployments(ctx).await?;
		Ok((list.len() == 2).then(|| list[0]["id"].to_string()))
	})
	.await?;
	old.wait_running(ctx, &released).await?;

	let container = sole_running(ctx, "rootless", &new.app, 60).await?;
	let inspect = format!("inspect -f '{{{{.Config.Hostname}}}}' {container}");
	let want = podman(ctx, "rootless", &inspect).await?.trim().to_owned();
	until("the new application answers alone", 120, || async {
		let client = pebble_client(HOST, ip).await?;
		// Several requests: while both claimed the host, either could answer one.
		for _ in 0..5 {
			let (served, by) = served_by(&client, HOST).await?;
			ensure!(by == want, "{by} answered, not {want}");
			ensure!(served == certificate, "the certificate changed");
		}
		Ok(Some(()))
	})
	.await
}

/// Both servers run Traefik, and the application's server has the private address the edge
/// reaches it at.
async fn edge_traefik(ctx: &Ctx, servers: &[Value; 2]) -> Result<()> {
	for id in servers {
		set_proxy(ctx, id, json!("traefik")).await?;
	}
	ctx.put(
		&ctx.team_path(&format!("/servers/{}/availability", servers[0])),
		&json!({"private_address": ctx.nodes.ip("rootless")?}),
	)
	.await
	.context("give rootless a private address")
	.map(drop)
}

async fn edge_app(ctx: &Ctx, home: &Value, edge: &Value) -> Result<()> {
	let app = create_app(ctx, "tls-edge", home).await?;
	let proven = prove_edge(ctx, &app, edge).await;
	let proven = with_traefik_logs(ctx, "server", proven).await;
	let deleted = app.delete(ctx).await;
	proven.and(deleted)
}

async fn prove_edge(ctx: &Ctx, app: &Deployed, edge: &Value) -> Result<()> {
	app.add_domain(ctx, EDGE_HOST).await?;
	app.deploy(ctx).await?;
	ctx.put(&app.app_path(ctx, "/edge"), &json!({ "server_id": edge }))
		.await
		.context("serve the domain from the local server's edge")?;
	until(
		"https answers from the edge with pebble's certificate",
		300,
		|| async {
			let client = pebble_client(EDGE_HOST, ctx.nodes.ip("server")?).await?;
			Ok(answers(&client, EDGE_HOST).await.then_some(()))
		},
	)
	.await?;
	// The redeploy the edge setting caused may still be replacing the first container.
	until("the application runs on rootless alone", 120, || async {
		let copies = [
			running(ctx, "rootless", &app.app).await?,
			running(ctx, "server", &app.app).await?,
		];
		ensure!(
			copies == [1, 0],
			"copies on rootless and the edge: {copies:?}"
		);
		Ok(Some(()))
	})
	.await?;
	Ok(())
}

/// A custom domain served by whichever proxy `node` runs, certificate from pebble.
async fn serve(ctx: &Ctx, app: &Deployed, host: &str, node: &str) -> Result<()> {
	app.add_domain(ctx, host).await?;
	app.deploy(ctx).await?;
	let ip = ctx.nodes.ip(node)?;
	until(
		&format!("https://{host} serves a certificate from pebble"),
		180,
		|| async {
			let client = pebble_client(host, ip).await?;
			Ok(answers(&client, host).await.then_some(()))
		},
	)
	.await
}

/// Whether `host`, resolved to the client's address, answers 200 with the `whoami` page.
async fn answers(client: &reqwest::Client, host: &str) -> bool {
	let Ok(r) = client.get(format!("https://{host}/")).send().await else {
		return false;
	};
	r.status().as_u16() == 200 && r.text().await.is_ok_and(|b| b.contains("Hostname:"))
}

/// `GET https://{host}{path}` on the proxy of `node`, with the certificate pebble issued for
/// `host`, until the answer is `status` and its body holds `needle`. Returns the body.
pub(super) async fn expect_https(
	ctx: &Ctx,
	node: &str,
	host: &str,
	path: &str,
	status: u16,
	needle: &str,
	secs: u64,
) -> Result<String> {
	until(
		&format!("https://{host}{path} answers {status} with {needle:?}"),
		secs,
		|| async {
			let client = pebble_client(host, ctx.nodes.ip(node)?).await?;
			let r = client.get(format!("https://{host}{path}")).send().await?;
			let got = r.status().as_u16();
			let body = r.text().await?;
			ensure!(
				got == status && body.contains(needle),
				"{got}: {}",
				body.chars().take(200).collect::<String>()
			);
			Ok(Some(body))
		},
	)
	.await
}

/// The container a `whoami` answer came from.
pub(super) fn hostname_of(body: &str) -> Option<&str> {
	body.lines().find_map(|l| l.strip_prefix("Hostname: "))
}

/// `GET http://{path}` on port 80 of `node` as `host`, without following a redirect: the
/// status and the `Location` header.
pub(super) async fn plain_http(
	ctx: &Ctx,
	node: &str,
	host: &str,
	path: &str,
) -> Result<(u16, String)> {
	let r = reqwest::Client::builder()
		.redirect(reqwest::redirect::Policy::none())
		.timeout(Duration::from_secs(10))
		.build()?
		.get(format!("{}{path}", ctx.nodes.url(node, 80)?))
		.header("host", host)
		.send()
		.await?;
	let location = r
		.headers()
		.get("location")
		.and_then(|v| v.to_str().ok())
		.unwrap_or_default()
		.to_owned();
	Ok((r.status().as_u16(), location))
}

/// A client that reaches `host` at `ip` and trusts only what pebble issues. The test CA signs
/// pebble's own server certificate; the certificates pebble issues chain to a root it makes at
/// every start, which its management port hands out.
pub(super) async fn pebble_client(host: &str, ip: &str) -> Result<reqwest::Client> {
	let ca = reqwest::Certificate::from_pem(&std::fs::read(CA).with_context(|| CA.to_owned())?)?;
	let root = reqwest::Client::builder()
		.add_root_certificate(ca)
		.timeout(Duration::from_secs(10))
		.build()?
		.get("https://acme.test:15000/roots/0")
		.send()
		.await
		.context("pebble's root certificate")?
		.error_for_status()?
		.bytes()
		.await?;
	let addr: SocketAddr = format!("{ip}:443").parse()?;
	reqwest::Client::builder()
		.add_root_certificate(reqwest::Certificate::from_pem(&root)?)
		.tls_info(true)
		.resolve(host, addr)
		.timeout(Duration::from_secs(10))
		.build()
		.context("build the client")
}

/// A failure with what Traefik said on `node` attached.
async fn with_traefik_logs(ctx: &Ctx, node: &str, result: Result<()>) -> Result<()> {
	match result {
		Err(e) => Err(e.context(traefik_logs(ctx, node).await)),
		ok => ok,
	}
}

async fn traefik_logs(ctx: &Ctx, node: &str) -> String {
	let script =
		r"/run/current-system/sw/bin/podman logs podkit-traefik 2>&1 | tail -12 | cut -c1-300";
	let cmd = line(
		IN_PODKIT_SESSION,
		&["/run/current-system/sw/bin/sh", "-c", script],
	) + " 2>&1";
	ctx.nodes.ssh(node, &cmd).await.map_or_else(
		|e| format!("no Traefik logs on {node}: {e:#}"),
		|l| format!("Traefik on {node}:\n{l}"),
	)
}

/// What podgate said on the rootless node, for the failure message.
pub(super) async fn podgate_logs(ctx: &Ctx) -> String {
	let script = r#"/run/current-system/sw/bin/podman logs podkit-podgate 2>&1 | grep -v "Downstream handshake" | tail -8 | cut -c1-300; P=/run/current-system/sw/bin/podman; echo ---hosts; $P inspect podkit-podgate --format "{{.HostsPath}} net={{.HostConfig.NetworkMode}} dns={{.HostConfig.Dns}} extra={{.HostConfig.ExtraHosts}}"; cat $($P inspect podkit-podgate --format "{{.HostsPath}}"); echo ---provider; $P logs podkit-podgate-provider 2>&1 | tail -15 | cut -c1-300"#;
	let cmd = line(
		IN_PODKIT_SESSION,
		&["/run/current-system/sw/bin/sh", "-c", script],
	) + " 2>&1";
	ctx.nodes
		.ssh("rootless", &cmd)
		.await
		.unwrap_or_else(|e| format!("no podgate logs: {e:#}"))
}
