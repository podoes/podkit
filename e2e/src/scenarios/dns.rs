//! A host proven over DNS-01 that applications share by path, through podgate.

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use super::common::{Deployed, Session, create_app, server_active};
use super::containers::{PODGATE, proxies};
use super::servers::enroll;
use super::tls::{expect_https, hostname_of, pebble_client, plain_http, podgate_logs};
use crate::ctx::{Ctx, until};

const NODE: &str = "rootless";
/// The zone the lab's name server (BIND on `acme`) holds and takes updates for.
const ZONE: &str = "dns.e2e.test";
/// Not in the hosts file of `acme`, so only a TXT record can prove it to pebble.
const HOST: &str = "paths.dns.e2e.test";
const WWW: &str = "www.paths.dns.e2e.test";
/// The key `acme.` of the zone, in `e2e/lab/vm.nix`.
const TSIG: &str = "cG9ka2l0LXRzaWctc2VjcmV0LWZvci10aGUtdGVzdA==";

/// Two applications share a DNS-01 host: one the whole host, one `/api` with its prefix cut off.
/// podgate orders the certificate over an RFC 2136 update of the lab's name server (pebble
/// cannot reach the host any other way), and answers each path from its own application. Plain
/// HTTP is redirected path by path until the dashboard form turns the redirect off for one
/// application, and the `www` spelling of the host is not served, as `docs/redirects-headers.md`
/// says.
pub async fn paths_podgate(ctx: &Ctx) -> Result<()> {
	let server = enroll(ctx, NODE, "podkit", "/run/user/1000/podman/podman.sock").await?;
	server_active(ctx, NODE, 300).await?;
	let provider = add_provider(ctx, &server).await?;
	let ran = match run(ctx, &server, &provider).await {
		Err(e) => Err(e.context(podgate_logs(ctx).await)),
		ok => ok,
	};
	let removed = ctx
		.delete(&ctx.team_path(&format!("/dns-providers/{provider}")))
		.await
		.context("delete the DNS provider")
		.map(drop);
	if let (Err(_), Err(e)) = (&ran, &removed) {
		eprintln!("removing the DNS provider also failed: {e:#}");
	}
	ran.and(removed)
}

/// An RFC 2136 provider for the zone, which has passed its own test on the server.
async fn add_provider(ctx: &Ctx, server: &Value) -> Result<Value> {
	let saved = ctx
		.post(
			&ctx.team_path("/dns-providers"),
			&json!({
				"name": format!("e2e-{}", ctx.run_id),
				"zones": [ZONE],
				"config": {
					"kind": "rfc2136",
					"server": format!("{}:53", ctx.nodes.ip("acme")?),
					"key_name": "acme.",
					"algorithm": "hmac-sha256",
				},
				"secret": TSIG,
			}),
		)
		.await
		.context("add the DNS provider")?;
	ensure!(
		saved["failed"].as_array().is_some_and(Vec::is_empty),
		"a server did not take the provider: {saved}"
	);
	let id = saved["provider"]["id"].clone();
	let tested = ctx
		.post(
			&ctx.team_path(&format!("/dns-providers/{id}/test")),
			&json!({ "server_id": server }),
		)
		.await
		.context("test the DNS provider")?;
	ensure!(tested["ok"] == true, "the provider's test failed: {tested}");
	Ok(id)
}

async fn run(ctx: &Ctx, server: &Value, provider: &Value) -> Result<()> {
	let root = create_app(ctx, "dns-root", server).await?;
	let api = create_app(ctx, "dns-api", server).await?;
	let proven = prove(ctx, &root, &api, provider).await;
	let removed = [root.delete(ctx).await, api.delete(ctx).await];
	proven.and(removed.into_iter().collect::<Result<()>>())
}

async fn prove(ctx: &Ctx, root: &Deployed, api: &Deployed, provider: &Value) -> Result<()> {
	root.add_route(
		ctx,
		&json!({ "hostname": HOST, "dns_provider_id": provider }),
	)
	.await?;
	api.add_route(
		ctx,
		&json!({
			"hostname": HOST, "dns_provider_id": provider,
			"path_prefix": "/api", "strip_prefix": true,
		}),
	)
	.await?;
	root.deploy(ctx).await?;
	api.deploy(ctx).await?;
	only_podgate(ctx).await?;

	shared_by_path(ctx).await?;
	let session = Session::open(ctx).await?;
	save_rules(ctx, &session, root, true).await?;
	root.deploy(ctx).await?;
	redirected_by_path(ctx).await?;
	www_not_served(ctx).await?;
	redirect_off_in_the_form(ctx, &session, root).await
}

async fn only_podgate(ctx: &Ctx) -> Result<()> {
	let running = proxies(ctx, NODE).await?;
	ensure!(
		running == [PODGATE],
		"the proxies running on {NODE}: {running:?}"
	);
	Ok(())
}

/// Each path is answered by its own application, over the certificate the TXT record proved.
async fn shared_by_path(ctx: &Ctx) -> Result<()> {
	let api = expect_https(ctx, NODE, HOST, "/api/ping?x=1", 200, "GET /ping?x=1 ", 300).await?;
	let root = expect_https(ctx, NODE, HOST, "/", 200, "GET / ", 60).await?;
	let (api, root) = (hostname_of(&api), hostname_of(&root));
	ensure!(
		api.is_some() && root.is_some() && api != root,
		"/api and / are answered by the same container: {api:?} {root:?}"
	);
	let apix = expect_https(ctx, NODE, HOST, "/apix", 200, "GET /apix ", 60).await?;
	ensure!(
		hostname_of(&apix) == root,
		"/apix is not under /api and belongs to the whole-host application"
	);
	Ok(())
}

/// A request on plain HTTP goes to the same path on HTTPS, whichever application's router
/// answers it.
async fn redirected_by_path(ctx: &Ctx) -> Result<()> {
	for path in ["/api/ping?x=1", "/"] {
		let (status, location) = plain_http(ctx, NODE, HOST, path).await?;
		ensure!(
			(300..400).contains(&status) && location.starts_with(&format!("https://{HOST}")),
			"http://{HOST}{path}: {status} {location:?}"
		);
		ensure!(
			location.ends_with(path),
			"the redirect for {path} lost the path: {location:?}"
		);
	}
	Ok(())
}

/// The `www` spelling of a DNS-01 host is not redirected on podgate: HTTP answers 404 and HTTPS
/// ends in a TLS alert, because no certificate was ordered for the name.
async fn www_not_served(ctx: &Ctx) -> Result<()> {
	let (status, _) = plain_http(ctx, NODE, WWW, "/").await?;
	ensure!(status == 404, "http://{WWW}/ answered {status}");
	let client = pebble_client(WWW, ctx.nodes.ip(NODE)?).await?;
	let answer = client.get(format!("https://{WWW}/")).send().await;
	ensure!(
		answer.is_err(),
		"https://{WWW}/ was served: {:?}",
		answer.map(|r| r.status())
	);
	Ok(())
}

/// Saves the access rules form of `app` as the page's script posts it: the HTTP to HTTPS
/// redirect as given and the canonical `www` redirect on.
async fn save_rules(ctx: &Ctx, session: &Session, app: &Deployed, https: bool) -> Result<()> {
	let page = format!(
		"/teams/{}/projects/{}/apps/{}/access",
		ctx.team, app.project, app.app
	);
	let saved = session
		.post(
			&page,
			&json!({
				"acc_allow": "", "acc_deny": "", "acc_rate": "", "acc_burst": "", "acc_body": "",
				"acc_headers": true, "acc_redirect_https": https, "acc_redirect_www": true,
				"acc_redirect_permanent": false, "acc_redirects": "", "acc_req_headers": "",
				"acc_resp_headers": "",
			}),
		)
		.await?;
	ensure!(
		saved.contains("Access rules saved"),
		"the form did not say it saved: {saved}"
	);
	Ok(())
}

/// The whole-host application turns the redirect off in its Domains form. After the next deploy
/// its plain HTTP answers 404, the other application's path is still redirected and both still
/// answer over HTTPS.
async fn redirect_off_in_the_form(ctx: &Ctx, session: &Session, root: &Deployed) -> Result<()> {
	save_rules(ctx, session, root, false).await?;
	root.deploy(ctx).await?;

	until("plain HTTP for / is not redirected", 120, || async {
		let (status, location) = plain_http(ctx, NODE, HOST, "/").await?;
		ensure!(
			status == 404,
			"http://{HOST}/ answered {status} {location:?}"
		);
		Ok(Some(()))
	})
	.await?;
	let (status, location) = plain_http(ctx, NODE, HOST, "/api/ping").await?;
	ensure!(
		(300..400).contains(&status) && location.starts_with(&format!("https://{HOST}/api/")),
		"the other application's path was not redirected: {status} {location:?}"
	);
	shared_by_path(ctx).await
}
