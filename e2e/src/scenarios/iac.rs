//! `podkit iac` (export, plan, apply over the API) against a server that runs podgate.

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use super::common::{Deployed, server_active};
use super::containers::{PODGATE, proxies};
use super::servers::enroll;
use super::tls::{expect_https, hostname_of, podgate_logs};
use crate::ctx::{Ctx, until};

const NODE: &str = "rootless";
const HOST: &str = "iac.e2e.test";

/// A file applied to an empty project makes an application with a custom domain on the
/// `rootless` server and deploys it; podgate serves it over a certificate from pebble. The file
/// then plans nothing, and neither does what the project exports. A path route added through
/// the API is not in the export and survives an apply that prunes, and podgate serves it after
/// the next deploy, as `docs/path-routing.md` and `docs/iac/README.md` say.
pub async fn podgate(ctx: &Ctx) -> Result<()> {
	enroll(ctx, NODE, "podkit", "/run/user/1000/podman/podman.sock").await?;
	server_active(ctx, NODE, 300).await?;
	let slug = format!("e2e-{}-iac", ctx.run_id);
	let project = ctx
		.post(
			&ctx.team_path("/projects"),
			&json!({ "name": "E2E iac", "slug": slug }),
		)
		.await?["id"]
		.to_string();
	let ran = match prove(ctx, &project, &slug).await {
		Err(e) => Err(e.context(podgate_logs(ctx).await)),
		ok => ok,
	};
	let cleaned = clean(ctx, &project).await;
	if let (Err(_), Err(e)) = (&ran, &cleaned) {
		eprintln!("cleaning up also failed: {e:#}");
	}
	ran.and(cleaned)
}

fn file(slug: &str) -> String {
	format!(
		r#"version = 1

[projects.{slug}]
name = "E2E iac"

[projects.{slug}.environments.production]
name = "production"

[projects.{slug}.environments.production.apps.web]
server = "{NODE}"
slug = "{slug}-web"
image = "traefik/whoami:v1.10"
port = 80
domains = ["{HOST}"]
"#
	)
}

fn path_of(ctx: &Ctx, project: &str, rest: &str) -> String {
	ctx.team_path(&format!("/projects/{project}{rest}"))
}

/// A plan with nothing to do and nothing wrong.
fn is_quiet(plan: &Value) -> bool {
	plan["changes"].as_array().is_some_and(Vec::is_empty)
		&& plan["issues"].as_array().is_some_and(Vec::is_empty)
}

/// The project as `podkit.toml`, which the API sends as text.
async fn export(ctx: &Ctx, project: &str) -> Result<String> {
	let token = std::env::var("PODKIT_TOKEN").context("PODKIT_TOKEN is not set")?;
	cli::client()
		.get(format!(
			"{}/api/v1{}",
			ctx.url.trim_end_matches('/'),
			path_of(ctx, project, "/export")
		))
		.bearer_auth(token)
		.send()
		.await?
		.error_for_status()
		.context("export the project")?
		.text()
		.await
		.map_err(Into::into)
}

async fn plan(ctx: &Ctx, project: &str, file: &str) -> Result<Value> {
	ctx.post(&path_of(ctx, project, "/plan"), &json!({ "file": file }))
		.await
		.context("plan the file")
}

async fn prove(ctx: &Ctx, project: &str, slug: &str) -> Result<()> {
	let file = file(slug);
	let first = plan(ctx, project, &file).await?;
	ensure!(
		first["issues"].as_array().is_some_and(Vec::is_empty)
			&& first["summary"]["create"].as_u64().is_some_and(|n| n >= 1),
		"the plan of the new application: {first}"
	);
	let applied = ctx
		.post(
			&path_of(ctx, project, "/apply"),
			&json!({ "file": file, "deploy": true }),
		)
		.await
		.context("apply the file")?;
	ensure!(
		applied["report"]["failed"].is_null(),
		"the apply failed: {applied}"
	);

	let app = application(ctx, project, slug).await?;
	until("the application's deployment runs", 300, || async {
		let list = app.deployments(ctx).await?;
		match list.first().and_then(|d| d["status"].as_str()) {
			Some("running") => Ok(Some(())),
			Some(s @ ("failed" | "crashed" | "cancelled")) => bail!("deployment {s}: {list:?}"),
			_ => Ok(None),
		}
	})
	.await?;
	let running = proxies(ctx, NODE).await?;
	ensure!(
		running == [PODGATE],
		"the proxies running on {NODE}: {running:?}"
	);
	expect_https(ctx, NODE, HOST, "/", 200, "Hostname:", 300).await?;

	let again = plan(ctx, project, &file).await?;
	ensure!(
		is_quiet(&again),
		"applying twice changed something: {again}"
	);
	let exported = export(ctx, project).await?;
	ensure!(
		exported.contains(HOST),
		"the export lacks the domain:\n{exported}"
	);
	let round = plan(ctx, project, &exported).await?;
	ensure!(
		is_quiet(&round),
		"the file just exported plans changes: {round}"
	);

	app.add_route(
		ctx,
		&json!({ "hostname": HOST, "path_prefix": "/api", "strip_prefix": true }),
	)
	.await
	.context("add a path route")?;
	let kept = ctx
		.post(
			&format!("{}?prune=true", path_of(ctx, project, "/apply")),
			&json!({ "file": file }),
		)
		.await
		.context("apply with prune")?;
	ensure!(kept["report"]["failed"].is_null(), "{kept}");
	let routes = ctx.get(&app.app_path(ctx, "/domains")).await?;
	ensure!(
		routes
			.as_array()
			.is_some_and(|l| l.iter().any(|d| d["path_prefix"] == "/api")),
		"an apply with prune took the path route away: {routes}"
	);
	let exported = export(ctx, project).await?;
	ensure!(
		!exported.contains("path_prefix") && !exported.contains("\"/api"),
		"the export has a path route:\n{exported}"
	);

	app.deploy(ctx).await?;
	let api = expect_https(ctx, NODE, HOST, "/api/ping", 200, "GET /ping ", 120).await?;
	ensure!(
		hostname_of(&api).is_some(),
		"the path route answered with no container: {api}"
	);
	Ok(())
}

/// The application the file made, by its slug.
async fn application(ctx: &Ctx, project: &str, slug: &str) -> Result<Deployed> {
	let list = ctx.get(&path_of(ctx, project, "/applications")).await?;
	let app = list
		.as_array()
		.and_then(|l| l.iter().find(|a| a["slug"] == format!("{slug}-web")))
		.with_context(|| format!("the apply made no application {slug}-web: {list}"))?;
	Ok(Deployed {
		project: project.to_owned(),
		app: app["id"].to_string(),
		url: String::new(),
	})
}

/// Every application of the project, then the project.
async fn clean(ctx: &Ctx, project: &str) -> Result<()> {
	let list = ctx.get(&path_of(ctx, project, "/applications")).await?;
	for app in list.as_array().into_iter().flatten() {
		ctx.delete(&path_of(
			ctx,
			project,
			&format!("/applications/{}", app["id"]),
		))
		.await
		.context("delete the application")?;
	}
	ctx.delete(&path_of(ctx, project, ""))
		.await
		.context("delete the project")
		.map(drop)
}
