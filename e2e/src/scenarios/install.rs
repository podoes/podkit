//! A fresh install: the host's own server comes up.

use anyhow::Result;

use super::common::local_server;
use crate::ctx::Ctx;

pub async fn local_server_active(ctx: &Ctx) -> Result<()> {
	local_server(ctx, 180).await.map(|_| ())
}
