//! A template and a stack on hosts of their own, and applications that share a host by path
//! with a template's application, through podgate.

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use super::common::{Deployed, add_app, server_active};
use super::servers::enroll;
use super::tls::{expect_https, hostname_of, podgate_logs};
use crate::ctx::{Ctx, until};

const NODE: &str = "rootless";
const WEB: &str = "tpl.e2e.test";
const STACK: &str = "stack.e2e.test";

/// A template for one service that has a domain, as `docs/templates.md` describes it.
fn template(id: &str, domain_extra: &str) -> String {
	format!(
		r#"id = "{id}"
name = "{id}"
description = "whoami behind a host the lab names"
category = "tools"
version = "1"
logo = "logo.svg"

[variables]
main_domain = "${{domain}}"

[[config.domains]]
serviceName = "web"
port = 80
host = "${{main_domain}}"
{domain_extra}"#
	)
}

/// One service, one domain, an image: it becomes an application. The restart policy is the
/// one the catalog's single-service templates use; any other option makes it a stack.
const APP_COMPOSE: &str = "services:\n  web:\n    image: traefik/whoami:v1.10\n    restart: unless-stopped\n    expose:\n      - \"80\"\n";

/// Two services: it becomes a stack, and only `web` has a domain.
const STACK_COMPOSE: &str = "services:\n  web:\n    image: traefik/whoami:v1.10\n    restart: unless-stopped\n    expose:\n      - \"80\"\n  side:\n    image: traefik/whoami:v1.10\n    restart: unless-stopped\n";

/// What the scenario made in its project, to take away on every path out.
#[derive(Default)]
struct Made {
	apps: Vec<Deployed>,
	stacks: Vec<i64>,
}

/// A template's application answers on a host of its own with a certificate from pebble, and an
/// application of the same team shares the host by path. A template that routes by path is
/// refused. A template of two services becomes a stack that answers on its host, and a stack
/// cannot take a host that is already routed.
pub async fn paths_podgate(ctx: &Ctx) -> Result<()> {
	let server = enroll(ctx, NODE, "podkit", "/run/user/1000/podman/podman.sock").await?;
	server_active(ctx, NODE, 300).await?;
	let project = ctx
		.post(
			&ctx.team_path("/projects"),
			&json!({
				"name": "E2E templates",
				"slug": format!("e2e-{}-templates", ctx.run_id),
			}),
		)
		.await?["id"]
		.to_string();
	let mut made = Made::default();
	let ran = match prove(ctx, &server, &project, &mut made).await {
		Err(e) => Err(e.context(podgate_logs(ctx).await)),
		ok => ok,
	};
	let cleaned = clean(ctx, &project, &made).await;
	if let (Err(_), Err(e)) = (&ran, &cleaned) {
		eprintln!("cleaning up also failed: {e:#}");
	}
	ran.and(cleaned)
}

async fn prove(ctx: &Ctx, server: &Value, project: &str, made: &mut Made) -> Result<()> {
	let route_by_path = ctx
		.post(
			&ctx.team_path(&format!("/projects/{project}/templates/import/preview")),
			&json!({
				"template": template("e2e-path", "path = \"/api\"\n"),
				"compose": APP_COMPOSE,
			}),
		)
		.await
		.err()
		.context("a template that routes by path was accepted")?;
	ensure!(
		route_by_path
			.to_string()
			.contains("routing by path is not supported"),
		"the refusal does not say why: {route_by_path:#}"
	);

	let app = import(
		ctx,
		project,
		server,
		&template("e2e-web", ""),
		APP_COMPOSE,
		WEB,
	)
	.await?;
	if app["kind"] == "stack" {
		made.stacks.extend(app["id"].as_i64());
	}
	ensure!(
		app["kind"] == "application",
		"one service with one domain did not become an application: {app}"
	);
	let template_app = Deployed {
		project: project.to_owned(),
		app: app["id"].to_string(),
		url: String::new(),
	};
	made.apps.push(template_app.clone());
	template_app
		.wait_running(ctx, &app["deploy_id"].to_string())
		.await?;

	let api = add_app(ctx, project, "tpl-api", server).await?;
	made.apps.push(api.clone());
	api.add_route(
		ctx,
		&json!({ "hostname": WEB, "path_prefix": "/api", "strip_prefix": true }),
	)
	.await
	.context("an application shares the template's host by path")?;
	api.deploy(ctx).await?;

	let root = expect_https(ctx, NODE, WEB, "/", 200, "Hostname:", 300).await?;
	let routed = expect_https(ctx, NODE, WEB, "/api/ping", 200, "GET /ping ", 60).await?;
	let (root, routed) = (hostname_of(&root), hostname_of(&routed));
	ensure!(
		root.is_some() && routed.is_some() && root != routed,
		"the template's application and the path route are one container: {root:?} {routed:?}"
	);
	stack_template(ctx, server, project, made).await
}

/// A template of two services is a stack that answers on its own host, and cannot take a host an
/// application routes.
async fn stack_template(ctx: &Ctx, server: &Value, project: &str, made: &mut Made) -> Result<()> {
	let stack = import(
		ctx,
		project,
		server,
		&template("e2e-stack", ""),
		STACK_COMPOSE,
		STACK,
	)
	.await?;
	let stack_id = stack["id"].as_i64().context("the template has no id")?;
	if stack["kind"] == "stack" {
		made.stacks.push(stack_id);
	} else {
		made.apps.push(Deployed {
			project: project.to_owned(),
			app: stack_id.to_string(),
			url: String::new(),
		});
	}
	ensure!(
		stack["kind"] == "stack",
		"two services did not become a stack: {stack}"
	);
	let stack_path = ctx.team_path(&format!("/projects/{project}/stacks/{stack_id}"));
	until("the stack runs", 600, || async {
		let s = ctx.get(&stack_path).await?;
		match s["status"].as_str() {
			Some("running") => Ok(Some(())),
			Some("failed") => bail!("the stack failed: {}", s["status_message"]),
			_ => Ok(None),
		}
	})
	.await?;
	expect_https(ctx, NODE, STACK, "/", 200, "Hostname:", 300).await?;

	let taken = ctx
		.put(
			&format!("{stack_path}/services/web/domain"),
			&json!({ "hostname": WEB }),
		)
		.await
		.err()
		.context("a stack took a host an application already routes")?;
	ensure!(
		taken.to_string().contains("already routed"),
		"the refusal does not say why: {taken:#}"
	);
	Ok(())
}

/// Deploy a template handed in as two files, with its `main_domain` set to `host`.
async fn import(
	ctx: &Ctx,
	project: &str,
	server: &Value,
	template: &str,
	compose: &str,
	host: &str,
) -> Result<Value> {
	ctx.post(
		&ctx.team_path(&format!("/projects/{project}/templates/import")),
		&json!({
			"template": template, "compose": compose, "server_id": server,
			"inputs": { "main_domain": host },
		}),
	)
	.await
	.with_context(|| format!("deploy the template for {host}"))
}

/// The stack, the applications, then the project.
async fn clean(ctx: &Ctx, project: &str, made: &Made) -> Result<()> {
	let base = ctx.team_path(&format!("/projects/{project}/stacks"));
	for id in &made.stacks {
		ctx.delete(&format!("{base}/{id}?purge_volumes=true"))
			.await
			.context("delete the stack")?;
	}
	if !made.stacks.is_empty() {
		until("the stacks are gone", 180, || async {
			let list = ctx.get(&base).await?;
			Ok(list.as_array().is_some_and(Vec::is_empty).then_some(()))
		})
		.await?;
	}
	for app in &made.apps {
		app.remove(ctx).await?;
	}
	ctx.delete(&ctx.team_path(&format!("/projects/{project}")))
		.await
		.context("delete the project")
		.map(drop)
}
