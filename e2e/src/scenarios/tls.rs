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

	let ca = reqwest::Certificate::from_pem(&std::fs::read(CA).with_context(|| CA.to_owned())?)?;
	let addr: SocketAddr = format!("{ip}:443").parse()?;
	let client = reqwest::Client::builder()
		.add_root_certificate(ca)
		.resolve(HOST, addr)
		.timeout(Duration::from_secs(10))
		.build()?;
	let served = until(
		&format!("https://{HOST} serves a certificate from the test CA"),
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
	let cmd = "cd /tmp && systemd-run --user --machine=podkit@ --quiet --pipe --wait /run/current-system/sw/bin/sh -c '/run/current-system/sw/bin/podman logs podkit-podgate 2>&1 | grep -v \"Downstream handshake\" | tail -8 | cut -c1-300' 2>&1";
	ctx.nodes
		.ssh("rootless", cmd)
		.await
		.unwrap_or_else(|e| format!("no podgate logs: {e:#}"))
}
