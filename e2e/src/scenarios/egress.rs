//! Outbound limits of a limited team, seen from inside the application's container
//! (`docs/abuse-limits.md`).

use anyhow::{Context, Result, bail, ensure};
use cli::api::Api;
use serde_json::{Value, json};

use super::common::{Deployed, SHELL_IMAGE, add_image_app, local_server};
use super::containers::{exec, sole_running};
use crate::ctx::{Ctx, fail, until};

const NODE: &str = "server";
/// Forgejo's port: the one the policy of the second phase blocks.
const BLOCKED: (&str, u16) = ("forgejo", 3000);
/// The nginx of Garage's S3 endpoint: a port no phase blocks, on the same private network.
const OPEN: (&str, u16) = ("garage", 443);
const DEFAULT_CIDRS: [&str; 7] = [
	"169.254.0.0/16",
	"fe80::/10",
	"10.0.0.0/8",
	"172.16.0.0/12",
	"192.168.0.0/16",
	"100.64.0.0/10",
	"fc00::/7",
];

/// An application of a team without limits reaches two services of the lab. The team gets a
/// memory limit, which makes it limited, and the administrator blocks one of the two ports: after
/// the next deploy that port is refused from inside the container and the other still connects.
/// A third deploy with the default private ranges blocked refuses both, because the lab's nodes
/// are on 192.168.1.0/24. The policy and the team's limits are put back on every path out.
pub async fn limit_live(ctx: &Ctx) -> Result<()> {
	let server = local_server(ctx, 180).await?["id"].clone();
	let admin = admin_api(ctx).await?;
	let policy = admin
		.get("/instance/egress")
		.await
		.map_err(fail)
		.context("read the outbound policy")?;
	let slug = format!("e2e-{}-egress", ctx.run_id);
	let project = ctx
		.post(
			&ctx.team_path("/projects"),
			&json!({"name": "E2E egress", "slug": slug}),
		)
		.await?["id"]
		.to_string();
	let proven = prove(ctx, &admin, &project, &server).await;
	let unlimited = admin
		.put(
			&ctx.team_path("/usage/limits"),
			&json!({"limits": {"memory_mb": null, "cpu_millis": null}}),
		)
		.await
		.map(drop)
		.map_err(fail);
	let restored = put_policy(
		&admin,
		&json!({
			"enabled": policy["enabled"],
			"enforcement": policy["enforcement"],
			"blocked_ports": policy["blocked_ports"],
			"blocked_cidrs": policy["blocked_cidrs"],
			"max_connections": policy["max_connections"],
			"new_per_second": policy["new_per_second"],
		}),
	)
	.await;
	let deleted = ctx
		.delete(&ctx.team_path(&format!("/projects/{project}")))
		.await
		.map(drop);
	proven
		.and(unlimited.context("take the team's limits away"))
		.and(restored.context("put the outbound policy back"))
		.and(deleted.context("delete the project"))
}

async fn prove(ctx: &Ctx, admin: &Api, project: &str, server: &Value) -> Result<()> {
	// A limited team's applications must name their CPU and memory.
	let limits = json!({"memory_limit_mb": 256, "cpu_limit": 0.5});
	let app = add_image_app(ctx, project, "egress", server, SHELL_IMAGE, limits).await?;
	app.deploy(ctx).await?;
	let ran = phases(ctx, admin, &app, server).await;
	let removed = app.remove(ctx).await;
	ran.and(removed)
}

async fn phases(ctx: &Ctx, admin: &Api, app: &Deployed, server: &Value) -> Result<()> {
	// Without limits, both are reachable: what the later phases refuse is the policy's doing,
	// not the lab's network.
	let c = sole_running(ctx, NODE, &app.app, 60).await?;
	for (what, (node, port)) in [("blocked-later", BLOCKED), ("open", OPEN)] {
		ensure!(
			reaches(ctx, &c, node, port).await?,
			"before any limit, the {what} service {node}:{port} is not reachable from the container: the lab, not the policy"
		);
	}

	admin
		.put(
			&ctx.team_path("/usage/limits"),
			&json!({"limits": {"memory_mb": 2048, "cpu_millis": 2000}}),
		)
		.await
		.map_err(fail)
		.context("limit the team")?;
	put_policy(
		admin,
		&json!({
			"enabled": true, "enforcement": "required",
			"blocked_ports": [BLOCKED.1], "blocked_cidrs": ["203.0.113.0/24"],
		}),
	)
	.await?;
	let c = redeploy(ctx, admin, app, server).await?;
	ensure!(
		!reaches(ctx, &c, BLOCKED.0, BLOCKED.1).await?,
		"port {} is blocked by the policy, and {}:{} is reachable from the limited container",
		BLOCKED.1,
		BLOCKED.0,
		BLOCKED.1
	);
	ensure!(
		reaches(ctx, &c, OPEN.0, OPEN.1).await?,
		"{}:{} is allowed by the policy, and not reachable from the limited container",
		OPEN.0,
		OPEN.1
	);

	put_policy(
		admin,
		&json!({"blocked_ports": [BLOCKED.1], "blocked_cidrs": DEFAULT_CIDRS}),
	)
	.await?;
	let c = redeploy(ctx, admin, app, server).await?;
	ensure!(
		!reaches(ctx, &c, OPEN.0, OPEN.1).await?,
		"192.168.0.0/16 is blocked by the policy, and {}:{} is reachable from the limited container",
		OPEN.0,
		OPEN.1
	);
	Ok(())
}

/// Deploys again, waits until the server says it enforces the policy, and returns the new
/// container.
async fn redeploy(ctx: &Ctx, admin: &Api, app: &Deployed, server: &Value) -> Result<String> {
	app.deploy(ctx).await?;
	let c = sole_running(ctx, NODE, &app.app, 120).await?;
	until("the server enforces the outbound limits", 120, || async {
		let o = admin.get("/instance/egress").await.map_err(fail)?;
		let s = o["servers"]
			.as_array()
			.and_then(|l| l.iter().find(|s| s["id"] == *server))
			.context("the server is not in the outbound overview")?;
		match s["state"].as_str() {
			Some("enforced") => Ok(Some(())),
			Some("not_enforced") => bail!("not enforced: {}", s["reason"]),
			_ => Ok(None),
		}
	})
	.await?;
	Ok(c)
}

/// Whether `node:port` accepts a connection opened from inside `container`.
async fn reaches(ctx: &Ctx, container: &str, node: &str, port: u16) -> Result<bool> {
	let ip = ctx.nodes.ip(node)?;
	let out = exec(
		ctx,
		NODE,
		container,
		&format!("nc -z -w 3 {ip} {port} && echo open || echo closed"),
	)
	.await?;
	match out.trim() {
		"open" => Ok(true),
		"closed" => Ok(false),
		other => bail!("nc {ip} {port} in {container} printed {other:?}"),
	}
}

async fn put_policy(admin: &Api, body: &Value) -> Result<()> {
	admin
		.put("/instance/egress", body)
		.await
		.map(drop)
		.map_err(fail)
}

/// The API as the signed-in administrator: the outbound policy and a team's limits refuse an API
/// token.
pub(super) async fn admin_api(ctx: &Ctx) -> Result<Api> {
	let body = json!({
		"email": std::env::var("PODKIT_EMAIL").context("PODKIT_EMAIL is not set")?,
		"password": std::env::var("PODKIT_PASSWORD").context("PODKIT_PASSWORD is not set")?,
	});
	let r = cli::client()
		.post(format!(
			"{}/api/v1/auth/login",
			ctx.url.trim_end_matches('/')
		))
		.json(&body)
		.send()
		.await
		.context("sign in")?;
	let status = r.status();
	let v: Value = r.json().await.context("the sign-in answer")?;
	ensure!(status.is_success(), "sign in: {status}: {v}");
	let token = v["token"].as_str().context("signing in gave no token")?;
	Ok(Api::new(cli::client(), &ctx.url, token))
}
