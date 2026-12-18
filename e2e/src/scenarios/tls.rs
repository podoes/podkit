//! Certificates from an ACME CA.

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Context, Result};

use super::common::{create_app, server_active};
use super::servers::enroll;
use crate::ctx::{Ctx, until};

const HOST: &str = "whoami.e2e.test";
const CA: &str = "/etc/podkit-e2e/pebble-ca.pem";

/// A custom domain on a remote server gets a certificate from pebble. The lab's `acme` node
/// resolves the host name to the `rootless` node, so no DNS call is needed.
pub async fn acme_pebble(ctx: &Ctx) -> Result<()> {
	let id = enroll(
		ctx,
		"rootless",
		"podkit",
		"/run/user/1000/podman/podman.sock",
	)
	.await?;
	server_active(ctx, "rootless", 300).await?;
	let ip = ctx.nodes.ip("rootless")?.to_owned();
	let app = create_app(ctx, "tls", &id).await?;
	app.add_domain(ctx, HOST).await?;
	app.deploy(ctx).await?;

	// The test CA signs pebble's own server certificate; the certificates pebble issues chain to
	// a root it makes at every start, which its management port hands out.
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
	let issuer = reqwest::Certificate::from_pem(&root)?;
	let addr: SocketAddr = format!("{ip}:443").parse()?;
	let client = reqwest::Client::builder()
		.add_root_certificate(issuer)
		.resolve(HOST, addr)
		.timeout(Duration::from_secs(10))
		.build()?;
	let served = until(
		&format!("https://{HOST} serves a certificate from pebble"),
		180,
		|| async {
			let r = client.get(format!("https://{HOST}/")).send().await?;
			let body = r.text().await?;
			Ok(body.contains("Hostname:").then_some(()))
		},
	)
	.await;
	if let Err(e) = served {
		return Err(e.context(podgate_logs(ctx).await));
	}
	app.delete(ctx).await
}

/// What podgate said on the rootless node, for the failure message.
async fn podgate_logs(ctx: &Ctx) -> String {
	let cmd = "cd /tmp && systemd-run --user --machine=podkit@ --quiet --pipe --wait /run/current-system/sw/bin/sh -c '/run/current-system/sw/bin/podman logs podkit-podgate 2>&1 | grep -v \"Downstream handshake\" | tail -8 | cut -c1-300; P=/run/current-system/sw/bin/podman; echo ---hosts; $P inspect podkit-podgate --format \"{{.HostsPath}} net={{.HostConfig.NetworkMode}} dns={{.HostConfig.Dns}} extra={{.HostConfig.ExtraHosts}}\"; cat $($P inspect podkit-podgate --format \"{{.HostsPath}}\")' 2>&1";
	ctx.nodes
		.ssh("rootless", cmd)
		.await
		.unwrap_or_else(|e| format!("no podgate logs: {e:#}"))
}
