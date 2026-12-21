//! Scenarios that need the public internet: real DNS, Let's Encrypt, inbound traffic.

use std::time::Duration;

use anyhow::{Result, bail};

use super::common::{create_app, local_server};
use crate::ctx::{Ctx, until};

/// A custom domain that resolves to the dogfood host gets a certificate from Let's Encrypt. The name is under sslip.io because podkit refuses another team a name under the wildcard the dashboard holds. A TLS
/// handshake that verifies against the public roots is the proof that the CA issued it.
pub async fn tls_letsencrypt(ctx: &Ctx) -> Result<()> {
	let server = local_server(ctx, 180).await?;
	let app = create_app(ctx, "le", &server["id"]).await?;
	let host = format!("e2e-{}.62-169-19-120.sslip.io", ctx.run_id);
	app.add_domain(ctx, &host).await?;
	app.deploy(ctx).await?;
	let issued = until(
		&format!("https://{host} serves a Let's Encrypt certificate"),
		300,
		|| async {
			let r = cli::client()
				.get(format!("https://{host}/"))
				.timeout(Duration::from_secs(10))
				.send()
				.await?;
			let (status, body) = (r.status(), r.text().await?);
			if status.is_success() && body.contains("Hostname:") {
				Ok(Some(()))
			} else if status.as_u16() == 404 {
				Ok(None)
			} else {
				bail!("{status}: {}", body.chars().take(200).collect::<String>())
			}
		},
	)
	.await;
	if let Err(e) = issued {
		return Err(e.context(traefik_logs(ctx).await));
	}
	app.delete(ctx).await
}

/// What Traefik on the dogfood host said about certificates, for the failure message: the nightly cannot be opened afterwards.
async fn traefik_logs(ctx: &Ctx) -> String {
	let cmd = "cd /tmp && runuser -u podkit -- env XDG_RUNTIME_DIR=/run/user/$(id -u podkit) podman logs --tail 400 podkit-traefik 2>&1 | grep -iE 'acme|certificate|error|rate|e2e-' | tail -25 | cut -c1-300";
	ctx.nodes
		.ssh("server", cmd)
		.await
		.unwrap_or_else(|e| format!("no traefik logs: {e:#}"))
}
