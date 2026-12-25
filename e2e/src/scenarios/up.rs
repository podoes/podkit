//! `podkit up`: a directory built and served without a git repository, and a crafted archive
//! refused.

use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use cli::args::{Place, Wait};
use cli::commands::Ctx as Cli;
use cli::config::{Settings, Source};
use cli::up::{Up, up};
use reqwest::Method;
use serde_json::{Value, json};

use super::common::{SHELL_IMAGE, expect_page, local_server};
use crate::ctx::{Ctx, fail, until};

/// The control plane's archives, on the lab's `server` node.
const UPLOADS: &str = "/home/podkit/.local/share/podkit/uploads";

/// `podkit up` of a directory with a Dockerfile builds and serves; a second one with a changed
/// file redeploys it; after six uploads only the last five archives are kept.
pub async fn live(ctx: &Ctx) -> Result<()> {
	let project = make_project(ctx, "up").await?;
	let dir = std::env::temp_dir().join(format!("pk-up-{}", ctx.run_id));
	std::fs::create_dir_all(&dir)?;
	let proven = prove(ctx, &project, &dir).await;
	let cleaned = cleanup(ctx, &project).await;
	std::fs::remove_dir_all(&dir).context("remove the directory")?;
	proven.and(cleaned)
}

/// An archive with a link out of the tree is refused, and nothing is written outside the build
/// directory.
pub async fn refused(ctx: &Ctx) -> Result<()> {
	let project = make_project(ctx, "upx").await?;
	let proven = prove_refused(ctx, &project).await;
	let cleaned = cleanup(ctx, &project).await;
	proven.and(cleaned)
}

async fn make_project(ctx: &Ctx, label: &str) -> Result<String> {
	Ok(ctx
		.post(
			&ctx.team_path("/projects"),
			&json!({"name": format!("E2E {label}"), "slug": format!("e2e-{}-{label}", ctx.run_id)}),
		)
		.await?["id"]
		.to_string())
}

async fn cleanup(ctx: &Ctx, project: &str) -> Result<()> {
	let apps = ctx
		.get(&ctx.team_path(&format!("/projects/{project}/applications")))
		.await?;
	for app in apps.as_array().into_iter().flatten() {
		ctx.delete(&ctx.team_path(&format!("/projects/{project}/applications/{}", app["id"])))
			.await
			.context("delete the application")?;
	}
	ctx.delete(&ctx.team_path(&format!("/projects/{project}")))
		.await
		.context("delete the project")?;
	Ok(())
}

fn command_line(ctx: &Ctx) -> Result<Cli> {
	Cli::new(Settings {
		url: ctx.url.clone(),
		url_from: Source::Env,
		token: Some(std::env::var("PODKIT_TOKEN")?),
		token_from: Source::Env,
		team: Some(ctx.team.clone()),
		project: None,
	})
	.map_err(fail)
}

async fn archives(ctx: &Ctx) -> Result<usize> {
	let list = ctx
		.nodes
		.ssh(
			"server",
			&format!("ls -1 {UPLOADS} | grep -c tar.gz || true"),
		)
		.await?;
	list.trim().parse().context("count the archives")
}

async fn prove(ctx: &Ctx, project: &str, dir: &Path) -> Result<()> {
	let server = local_server(ctx, 180).await?["id"].to_string();
	std::fs::write(
		dir.join("Dockerfile"),
		format!("FROM {SHELL_IMAGE}\nCOPY index.html /usr/share/nginx/html/index.html\n"),
	)?;
	let slug = format!("e2e-{}-up", ctx.run_id);
	let cli = command_line(ctx)?;
	let place = Place {
		team: None,
		project: Some(project.to_owned()),
	};
	let what = Up {
		app: Some(slug.clone()),
		dir: Some(dir.to_string_lossy().into_owned()),
		server: Some(server),
		port: Some(80),
		build: None,
		include_env: false,
		include_git: false,
	};
	// A new application takes the flags; later runs must not need them.
	let again = Up {
		server: None,
		port: None,
		..what.clone()
	};
	let wait = Wait {
		on: true,
		settle: 0,
		timeout: 900,
	};
	let before = archives_if_any(ctx).await?;

	for (n, up_as) in [(1, &what), (2, &again)] {
		std::fs::write(dir.join("index.html"), format!("podkit-up-{n}"))?;
		up(&cli, &place, up_as, wait, false).await.map_err(fail)?;
		let host = host_of(ctx, project, &slug).await?;
		expect_page(
			&ctx.nodes.url("server", 80)?,
			&host,
			&format!("podkit-up-{n}"),
			120,
		)
		.await?;
	}
	for n in 3..=6 {
		std::fs::write(dir.join("index.html"), format!("podkit-up-{n}"))?;
		up(&cli, &place, &again, wait, false).await.map_err(fail)?;
	}
	let kept = archives(ctx).await? - before;
	ensure!(
		kept == 5,
		"six different uploads keep {kept} archives, not 5"
	);
	Ok(())
}

async fn archives_if_any(ctx: &Ctx) -> Result<usize> {
	ctx.nodes
		.ssh("server", &format!("mkdir -p {UPLOADS}"))
		.await?;
	archives(ctx).await
}

async fn application(ctx: &Ctx, project: &str, slug: &str) -> Result<Value> {
	let apps = ctx
		.get(&ctx.team_path(&format!("/projects/{project}/applications")))
		.await?;
	apps.as_array()
		.and_then(|a| a.iter().find(|a| a["slug"] == slug))
		.cloned()
		.with_context(|| format!("there is no application {slug}"))
}

async fn host_of(ctx: &Ctx, project: &str, slug: &str) -> Result<String> {
	let app = application(ctx, project, slug).await?;
	let url = app["url"].as_str().context("the application has no url")?;
	Ok(url
		.split_once("://")
		.map_or(url, |(_, rest)| rest)
		.split(['/', ':'])
		.next()
		.unwrap_or_default()
		.to_owned())
}

/// A link to `/etc/passwd`, and a link to `/tmp` with a file that would be written through it.
fn crafted(marker: &str) -> Result<Vec<u8>> {
	let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
	let mut tar = tar::Builder::new(gz);
	for (name, to) in [("passwd", "/etc/passwd"), ("out", "/tmp")] {
		let mut link = tar::Header::new_gnu();
		link.set_entry_type(tar::EntryType::Symlink);
		link.set_size(0);
		link.set_mode(0o777);
		tar.append_link(&mut link, name, to)?;
	}
	let mut file = tar::Header::new_gnu();
	file.set_size(1);
	file.set_mode(0o644);
	tar.append_data(&mut file, format!("out/{marker}"), &b"x"[..])?;
	Ok(tar.into_inner()?.finish()?)
}

async fn prove_refused(ctx: &Ctx, project: &str) -> Result<()> {
	let server = local_server(ctx, 180).await?["id"].clone();
	let slug = format!("e2e-{}-upx", ctx.run_id);
	let app = ctx
		.post(
			&ctx.team_path(&format!("/projects/{project}/applications")),
			&json!({"name": slug, "slug": slug, "server_id": server, "container_port": 80,
				"upload": true}),
		)
		.await?["id"]
		.to_string();
	let marker = format!("pk-up-escaped-{}", ctx.run_id);
	let path = ctx.team_path(&format!("/projects/{project}/applications/{app}/uploads"));
	let sent = cli::api::Api::new(cli::client(), &ctx.url, &std::env::var("PODKIT_TOKEN")?)
		.request(Method::POST, &path)
		.body(crafted(&marker)?)
		.send()
		.await?;
	ensure!(sent.status().is_success(), "upload: {}", sent.status());
	let id = sent.json::<Value>().await?["id"].to_string();
	let deployment = ctx.team_path(&format!(
		"/projects/{project}/applications/{app}/deployments/{id}"
	));
	let message = until("the deployment fails", 300, || async {
		let d = ctx.get(&deployment).await?;
		match d["status"].as_str() {
			Some("failed") => Ok(Some(d["error_message"].to_string())),
			Some(s @ ("running" | "cancelled")) => bail!("the crafted upload is {s}"),
			_ => Ok(None),
		}
	})
	.await?;
	ensure!(
		message.contains("leads outside"),
		"failed for another reason: {message}"
	);
	ctx.nodes
		.ssh("server", &format!("test ! -e /tmp/{marker}"))
		.await
		.context("the archive wrote outside the build directory")?;
	Ok(())
}
