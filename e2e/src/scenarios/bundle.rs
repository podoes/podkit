//! A project moved as a bundle: exported with the data of its volume and database, deleted,
//! and imported again.

use anyhow::{Context, Result, ensure};
use base64::Engine as _;
use serde_json::{Value, json};

use super::common::{SHELL_IMAGE, local_server};
use super::containers::{exec, sole_running};
use super::pitr::{database_ids, psql, remove, running};
use crate::ctx::Ctx;

const NODE: &str = "server";
const PASSPHRASE: &str = "bundle e2e passphrase";

/// An application with a file in its volume and a Postgres database with a row are exported
/// with the application stopped for the reads, deleted, and imported: the same variable, file
/// and row are served again, a second import does nothing, and a wrong passphrase makes
/// nothing. `docs/iac/bundles.md`.
pub async fn roundtrip(ctx: &Ctx) -> Result<()> {
	let server = local_server(ctx, 180).await?["name"]
		.as_str()
		.context("the local server has no name")?
		.to_owned();
	let slug = format!("e2e-{}-bundle", ctx.run_id);
	let project = ctx
		.post(
			&ctx.team_path("/projects"),
			&json!({ "name": slug, "slug": slug }),
		)
		.await?["id"]
		.to_string();
	let proven = prove(ctx, &server, &slug, &project).await;
	let mut cleaned = Ok(());
	// Whichever of the two is there: the source when the run stopped early, else the import.
	for id in project_ids(ctx, &slug).await? {
		cleaned = cleaned.and(clean(ctx, &slug, &id).await);
	}
	proven.and(cleaned)
}

async fn project_ids(ctx: &Ctx, slug: &str) -> Result<Vec<String>> {
	let list = ctx.get(&ctx.team_path("/projects")).await?;
	Ok(list
		.as_array()
		.into_iter()
		.flatten()
		.filter(|p| p["slug"] == slug)
		.map(|p| p["id"].to_string())
		.collect())
}

fn file(server: &str, slug: &str) -> String {
	format!(
		r#"version = 1

[projects.{slug}]
name = "{slug}"

[projects.{slug}.environments.production]
name = "production"

[projects.{slug}.environments.production.apps.web]
server = "{server}"
slug = "{slug}-web"
image = "{SHELL_IMAGE}"
port = 80
volumes = ["/data"]

[projects.{slug}.environments.production.apps.web.env]
GREETING = "${{secret:production/web/GREETING}}"

[projects.{slug}.environments.production.databases.main]
server = "{server}"
engine = "postgres"
"#
	)
}

async fn app_id(ctx: &Ctx, project: &str) -> Result<String> {
	let list = ctx
		.get(&ctx.team_path(&format!("/projects/{project}/applications")))
		.await?;
	Ok(list[0]["id"]
		.as_i64()
		.context("the project has no application")?
		.to_string())
}

/// The containers of the application and of the database, once both run.
async fn containers_of(ctx: &Ctx, project: &str) -> Result<(String, String)> {
	let app = app_id(ctx, project).await?;
	let web = sole_running(ctx, NODE, &app, 300).await?;
	let database = database_ids(ctx, project)
		.await?
		.pop()
		.context("the project has no database")?;
	let postgres = running(ctx, project, &database, None).await?;
	Ok((web, postgres))
}

async fn request(ctx: &Ctx, path: &str) -> Result<reqwest::RequestBuilder> {
	let token = std::env::var("PODKIT_TOKEN").context("PODKIT_TOKEN is not set")?;
	Ok(cli::client()
		.post(format!(
			"{}/api/v1{}",
			ctx.url.trim_end_matches('/'),
			ctx.team_path(path)
		))
		.bearer_auth(token))
}

async fn import(
	ctx: &Ctx,
	server: &str,
	bundle: Vec<u8>,
	passphrase: &str,
) -> Result<(u16, String)> {
	let choices =
		json!({ "passphrase": passphrase, "servers": { server: server }, "deploy": true });
	let response = request(ctx, "/bundles/apply")
		.await?
		.header(
			"x-podkit-bundle",
			base64::engine::general_purpose::STANDARD.encode(choices.to_string()),
		)
		.body(bundle)
		.send()
		.await?;
	Ok((response.status().as_u16(), response.text().await?))
}

async fn prove(ctx: &Ctx, server: &str, slug: &str, project: &str) -> Result<()> {
	let secret = format!("greeting-{}", ctx.run_id);
	let applied: Value = ctx
		.post(
			&ctx.team_path(&format!("/projects/{project}/apply")),
			&json!({
				"file": file(server, slug),
				"secrets": { "production/web/GREETING": secret },
				"deploy": true,
			}),
		)
		.await
		.context("apply the file")?;
	ensure!(
		applied["report"]["failed"].is_null(),
		"the apply failed: {applied}"
	);
	let (web, postgres) = containers_of(ctx, project).await?;
	exec(
		ctx,
		NODE,
		&web,
		&format!("echo file-{} > /data/proof", ctx.run_id),
	)
	.await?;
	psql(
		ctx,
		&postgres,
		&format!(
			"CREATE TABLE proof AS SELECT 'row-{}'::text AS v",
			ctx.run_id
		),
	)
	.await?;

	let response = request(ctx, &format!("/projects/{project}/bundle-export"))
		.await?
		.header("content-type", "application/json")
		.body(json!({ "passphrase": PASSPHRASE, "stop": true }).to_string())
		.send()
		.await?;
	ensure!(
		response.status().is_success(),
		"the export: {} {}",
		response.status(),
		response.text().await.unwrap_or_default()
	);
	let bundle = response.bytes().await?.to_vec();
	ensure!(
		!bundle.windows(secret.len()).any(|w| w == secret.as_bytes()),
		"the secret is readable without the key"
	);
	// What was stopped for the reads runs again.
	containers_of(ctx, project).await?;

	clean(ctx, slug, project).await?;

	let (status, body) = import(ctx, server, bundle.clone(), "not the passphrase").await?;
	ensure!(status == 400, "a wrong passphrase: {status} {body}");
	ensure!(
		project_ids(ctx, slug).await?.is_empty(),
		"a wrong passphrase made a project"
	);

	let (status, lines) = import(ctx, server, bundle.clone(), PASSPHRASE).await?;
	ensure!(
		status == 200 && lines.trim_end().ends_with(r#"{"type":"done"}"#),
		"the import: {status} {lines}"
	);
	let project = project_ids(ctx, slug)
		.await?
		.pop()
		.context("the import made no project")?;
	let (web, postgres) = containers_of(ctx, &project).await?;
	let served = exec(ctx, NODE, &web, "cat /data/proof; echo $GREETING").await?;
	ensure!(
		served.split_whitespace().collect::<Vec<_>>()
			== [format!("file-{}", ctx.run_id).as_str(), secret.as_str()],
		"the file and the variable: {served}"
	);
	let row = psql(ctx, &postgres, "SELECT v FROM proof").await?;
	ensure!(row == format!("row-{}", ctx.run_id), "the row: {row}");

	let (status, lines) = import(ctx, server, bundle, PASSPHRASE).await?;
	ensure!(
		status == 200 && lines.contains("already imported"),
		"a second import: {status} {lines}"
	);
	Ok(())
}

/// Removes the project's resources, then the project.
async fn clean(ctx: &Ctx, slug: &str, project: &str) -> Result<()> {
	for id in database_ids(ctx, project).await? {
		remove(ctx, project, &id).await?;
	}
	let empty = format!(
		"version = 1\n[projects.{slug}]\nname = \"{slug}\"\n[projects.{slug}.environments.production]\nname = \"production\"\n"
	);
	ctx.post(
		&ctx.team_path(&format!("/projects/{project}/apply")),
		&json!({ "file": empty, "prune": true }),
	)
	.await
	.context("remove the applications")?;
	ctx.delete(&ctx.team_path(&format!("/projects/{project}")))
		.await
		.context("delete the project")?;
	Ok(())
}
