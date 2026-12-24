//! Remote servers enrolled over SSH.

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use super::common::{Session, create_app, expect_page, server_active};
use crate::ctx::{Ctx, until};

/// Enroll `node` as a server named after it, unless the team has it already. Returns its id.
pub async fn enroll(ctx: &Ctx, node: &str, user: &str, socket: &str) -> Result<Value> {
	let list = ctx.get(&ctx.team_path("/servers")).await?;
	if let Some(s) = list
		.as_array()
		.and_then(|l| l.iter().find(|s| s["name"] == node))
	{
		return Ok(s["id"].clone());
	}
	let key = ctx
		.post(
			&ctx.team_path("/ssh-keys"),
			&json!({"name": format!("e2e-{node}-{}", ctx.run_id)}),
		)
		.await
		.context("make the SSH key")?;
	let public = key["public_key"]
		.as_str()
		.context("the key has no public_key")?
		.trim();
	let home = if user == "root" {
		"/root".to_owned()
	} else {
		format!("/home/{user}")
	};
	ctx.nodes
		.ssh(
			node,
			&format!(
				"mkdir -p {home}/.ssh && echo '{public}' >> {home}/.ssh/authorized_keys \
				 && chown -R {user} {home}/.ssh && chmod 700 {home}/.ssh \
				 && chmod 600 {home}/.ssh/authorized_keys"
			),
		)
		.await
		.context("authorize the key on the node")?;
	let server = ctx
		.post(
			&ctx.team_path("/servers"),
			&json!({
				"name": node, "hostname": ctx.nodes.ip(node)?, "ssh_port": 22,
				"ssh_user": user, "ssh_key_id": key["id"], "podman_socket_path": socket,
			}),
		)
		.await
		.context("add the server")?;
	Ok(server["id"].clone())
}

/// The agent probes its host after it starts; the server's page lists what started once the next
/// status sync has stored it.
async fn runtime_classes_listed(ctx: &Ctx, id: &Value) -> Result<()> {
	let session = Session::open(ctx).await?;
	let path = ctx.team_path(&format!("/servers/{id}"));
	until(
		"the server page lists crun as the default runtime class",
		180,
		|| async {
			let page = session.get(&path).await?;
			if page.contains("crun</span> (default)") {
				Ok(Some(()))
			} else {
				bail!("crun is not listed yet")
			}
		},
	)
	.await
}

async fn remote(ctx: &Ctx, node: &str, user: &str, socket: &str) -> Result<()> {
	let id = enroll(ctx, node, user, socket).await?;
	server_active(ctx, node, 300).await?;
	runtime_classes_listed(ctx, &id).await?;
	let app = create_app(ctx, node, &id).await?;
	app.deploy(ctx).await?;
	expect_page(&ctx.nodes.url(node, 80)?, app.host(), "Hostname:", 60).await?;
	app.delete(ctx).await
}

pub async fn rootless(ctx: &Ctx) -> Result<()> {
	remote(
		ctx,
		"rootless",
		"podkit",
		"/run/user/1000/podman/podman.sock",
	)
	.await
}

pub async fn rootful(ctx: &Ctx) -> Result<()> {
	remote(ctx, "rootful", "root", "/run/podman/podman.sock").await
}
