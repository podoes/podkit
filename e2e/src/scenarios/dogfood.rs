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
	until(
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
	.await?;
	app.delete(ctx).await
}
