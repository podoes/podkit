//! Calls several scenarios make.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::ctx::{Ctx, until};

pub const IMAGE: &str = "traefik/whoami:v1.10";

/// The team's own server once it is active.
pub async fn local_server(ctx: &Ctx, secs: u64) -> Result<Value> {
	until("the local server becomes active", secs, || async {
		let list = ctx.get(&ctx.team_path("/servers")).await?;
		Ok(list
			.as_array()
			.and_then(|l| {
				l.iter()
					.find(|s| s["is_local"] == true && s["status"] == "active")
			})
			.cloned())
	})
	.await
}

/// A server of the team by name, once it is active; fails as soon as it is unreachable.
pub async fn server_active(ctx: &Ctx, name: &str, secs: u64) -> Result<Value> {
	until(&format!("server {name} becomes active"), secs, || async {
		let list = ctx.get(&ctx.team_path("/servers")).await?;
		let Some(s) = list
			.as_array()
			.and_then(|l| l.iter().find(|s| s["name"] == name))
		else {
			bail!("server {name} is not in the team");
		};
		match s["status"].as_str() {
			Some("active") => Ok(Some(s.clone())),
			Some("unreachable") => bail!("server {name} is unreachable: {}", s["status_message"]),
			_ => Ok(None),
		}
	})
	.await
}

/// A deployed image application.
pub struct Deployed {
	pub project: String,
	pub app: String,
	pub url: String,
}

impl Deployed {
	/// The host name of the application's generated address.
	pub fn host(&self) -> &str {
		self.url
			.split_once("://")
			.map_or(self.url.as_str(), |(_, rest)| rest)
			.split(['/', ':'])
			.next()
			.unwrap_or_default()
	}

	pub fn app_path(&self, ctx: &Ctx, rest: &str) -> String {
		ctx.team_path(&format!(
			"/projects/{}/applications/{}{rest}",
			self.project, self.app
		))
	}
}

/// Create a project and an application, without deploying.
pub async fn create_app(ctx: &Ctx, label: &str, server_id: &Value) -> Result<Deployed> {
	let slug = format!("e2e-{}-{label}", ctx.run_id);
	let project = ctx
		.post(
			&ctx.team_path("/projects"),
			&json!({"name": format!("E2E {label}"), "slug": slug}),
		)
		.await?["id"]
		.to_string();
	let app = ctx
		.post(
			&ctx.team_path(&format!("/projects/{project}/applications")),
			&json!({
				"name": format!("E2E {label}"), "slug": slug, "server_id": server_id,
				"image": IMAGE, "container_port": 80,
			}),
		)
		.await
		.context("create the application")?;
	Ok(Deployed {
		project,
		app: app["id"].to_string(),
		url: app["url"]
			.as_str()
			.context("the application has no url")?
			.to_owned(),
	})
}

impl Deployed {
	/// Deploy and wait until the deployment runs.
	pub async fn deploy(&self, ctx: &Ctx) -> Result<()> {
		let id = ctx
			.post(&self.app_path(ctx, "/deployments"), &json!({}))
			.await?["id"]
			.to_string();
		until("the deployment runs", 300, || async {
			let d = ctx
				.get(&self.app_path(ctx, &format!("/deployments/{id}")))
				.await?;
			match d["status"].as_str() {
				Some("running") => Ok(Some(())),
				Some(s @ ("failed" | "crashed" | "cancelled")) => {
					bail!("deployment {s}: {}", d["error_message"])
				}
				_ => Ok(None),
			}
		})
		.await
	}

	pub async fn add_domain(&self, ctx: &Ctx, hostname: &str) -> Result<()> {
		ctx.post(
			&self.app_path(ctx, "/domains"),
			&json!({"hostname": hostname}),
		)
		.await
		.map(|_| ())
	}

	/// Delete the application and its project.
	pub async fn delete(&self, ctx: &Ctx) -> Result<()> {
		ctx.delete(&self.app_path(ctx, ""))
			.await
			.context("delete the application")?;
		ctx.delete(&ctx.team_path(&format!("/projects/{}", self.project)))
			.await
			.context("delete the project")?;
		Ok(())
	}
}

/// GET `base` with `Host: host` until it answers 200 with `needle` in the body.
pub async fn expect_page(base: &str, host: &str, needle: &str, secs: u64) -> Result<()> {
	until(
		&format!("{base} as {host} answers with {needle:?}"),
		secs,
		|| async {
			let r = cli::client()
				.get(format!("{base}/"))
				.header("host", host)
				.timeout(Duration::from_secs(10))
				.send()
				.await?;
			let status = r.status();
			let body = r.text().await?;
			if status.as_u16() == 200 && body.contains(needle) {
				Ok(Some(()))
			} else {
				bail!("{status}: {}", body.chars().take(200).collect::<String>())
			}
		},
	)
	.await
}
