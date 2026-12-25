//! Calls several scenarios make.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{self, http};

use crate::ctx::{Ctx, until};

pub const IMAGE: &str = "traefik/whoami:v1.10";
/// An image with a shell and `nc` that serves on port 80 by itself, for scenarios that look from
/// inside the container.
pub const SHELL_IMAGE: &str = "docker.io/library/nginx:1.27-alpine";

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

/// Choose the proxy a server runs (`null` for the instance's own) and wait until the switch ends.
pub async fn set_proxy(ctx: &Ctx, id: &Value, proxy: Value) -> Result<()> {
	ctx.put(
		&ctx.team_path(&format!("/servers/{id}/proxy")),
		&json!({ "proxy": proxy }),
	)
	.await
	.with_context(|| format!("set the proxy of server {id}"))?;
	until(
		&format!("the proxy switch of server {id} ends"),
		300,
		|| async {
			let list = ctx.get(&ctx.team_path("/servers")).await?;
			let server = list
				.as_array()
				.and_then(|l| l.iter().find(|s| s["id"] == *id))
				.context("the server is gone")?;
			Ok(server["proxy_switch"].is_null().then_some(()))
		},
	)
	.await
}

/// A deployed image application.
#[derive(Clone)]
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
	add_app(ctx, &project, label, server_id).await
}

/// Create an application in `project`, without deploying.
pub async fn add_app(ctx: &Ctx, project: &str, label: &str, server_id: &Value) -> Result<Deployed> {
	add_image_app(ctx, project, label, server_id, IMAGE, json!({})).await
}

/// Create an application of `image` in `project`, without deploying; the fields of `extra` (an
/// object) go into the request as well.
pub async fn add_image_app(
	ctx: &Ctx,
	project: &str,
	label: &str,
	server_id: &Value,
	image: &str,
	extra: Value,
) -> Result<Deployed> {
	let slug = format!("e2e-{}-{label}", ctx.run_id);
	let mut body = json!({
		"name": format!("E2E {label}"), "slug": slug, "server_id": server_id,
		"image": image, "container_port": 80,
	});
	body.as_object_mut()
		.context("the request is an object")?
		.extend(extra.as_object().cloned().unwrap_or_default());
	let app = ctx
		.post(
			&ctx.team_path(&format!("/projects/{project}/applications")),
			&body,
		)
		.await
		.context("create the application")?;
	Ok(Deployed {
		project: project.to_owned(),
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
		self.wait_running(ctx, &id).await
	}

	/// Wait until deployment `id` runs; fails when it ends any other way.
	pub async fn wait_running(&self, ctx: &Ctx, id: &str) -> Result<()> {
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
		self.add_route(ctx, &json!({"hostname": hostname})).await
	}

	/// Add a domain given as the request body of `POST .../domains`: a path, a DNS provider.
	pub async fn add_route(&self, ctx: &Ctx, body: &Value) -> Result<()> {
		ctx.post(&self.app_path(ctx, "/domains"), body)
			.await
			.map(|_| ())
	}

	/// The application's deployments, newest first.
	pub async fn deployments(&self, ctx: &Ctx) -> Result<Vec<Value>> {
		let list = ctx.get(&self.app_path(ctx, "/deployments")).await?;
		Ok(list.as_array().cloned().unwrap_or_default())
	}

	/// Delete the application and its project.
	pub async fn delete(&self, ctx: &Ctx) -> Result<()> {
		self.remove(ctx).await?;
		ctx.delete(&ctx.team_path(&format!("/projects/{}", self.project)))
			.await
			.context("delete the project")?;
		Ok(())
	}

	/// Delete the application alone.
	pub async fn remove(&self, ctx: &Ctx) -> Result<()> {
		ctx.delete(&self.app_path(ctx, ""))
			.await
			.context("delete the application")
			.map(drop)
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

/// A signed-in web session: what the pages' forms need, for settings the API does not have.
pub struct Session {
	base: String,
	cookie: String,
}

impl Session {
	/// Sign in as the lab's administrator the way the sign-in page does.
	pub async fn open(ctx: &Ctx) -> Result<Self> {
		let body = json!({
			"email": std::env::var("PODKIT_EMAIL").context("PODKIT_EMAIL is not set")?,
			"password": std::env::var("PODKIT_PASSWORD").context("PODKIT_PASSWORD is not set")?,
		});
		let r = cli::client()
			.post(format!("{}/login", ctx.url))
			.header("datastar-request", "true")
			.header("origin", &ctx.url)
			.json(&body)
			.send()
			.await
			.context("sign in")?;
		let cookie = r
			.headers()
			.get_all("set-cookie")
			.iter()
			.filter_map(|v| v.to_str().ok())
			.filter_map(|v| v.split(';').next())
			.find(|pair| pair.starts_with("session="))
			.map(str::to_owned)
			.context("signing in set no session cookie")?;
		Ok(Self {
			base: ctx.url.clone(),
			cookie,
		})
	}

	/// The page's HTML.
	pub async fn get(&self, path: &str) -> Result<String> {
		let r = cli::client()
			.get(format!("{}{path}", self.base))
			.header("cookie", &self.cookie)
			.send()
			.await
			.with_context(|| format!("GET {path}"))?;
		let status = r.status();
		let text = r.text().await?;
		if !status.is_success() {
			bail!("GET {path}: {status}");
		}
		Ok(text)
	}

	/// Whether `needle` arrives on an event stream that does not end by itself.
	pub async fn first_events(&self, path: &str, needle: &str) -> Result<bool> {
		let mut r = cli::client()
			.get(format!("{}{path}", self.base))
			.header("datastar-request", "true")
			.header("cookie", &self.cookie)
			.send()
			.await
			.with_context(|| format!("GET {path}"))?;
		let status = r.status();
		if !status.is_success() {
			bail!("GET {path}: {status}");
		}
		let mut seen = String::new();
		let read = async {
			while let Some(chunk) = r.chunk().await? {
				seen.push_str(&String::from_utf8_lossy(&chunk));
				if seen.contains(needle) {
					return Ok::<_, anyhow::Error>(true);
				}
			}
			Ok(false)
		};
		tokio::time::timeout(std::time::Duration::from_secs(10), read)
			.await
			.unwrap_or(Ok(false))
	}

	/// The WebSocket a terminal page opens, as this session and from podkit's own origin.
	pub async fn terminal(
		&self,
		path: &str,
	) -> Result<WebSocketStream<TcpStream>, tungstenite::Error> {
		let (_, authority) = self.base.split_once("://").unwrap_or(("", &self.base));
		let authority = authority.trim_end_matches('/');
		let mut request = format!("ws://{authority}{path}").into_client_request()?;
		for (name, value) in [("cookie", &self.cookie), ("origin", &self.base)] {
			request.headers_mut().insert(
				name,
				value
					.parse()
					.map_err(|e| tungstenite::Error::HttpFormat(http::Error::from(e)))?,
			);
		}
		let stream = TcpStream::connect(authority).await?;
		tokio_tungstenite::client_async(request, stream)
			.await
			.map(|(socket, _)| socket)
	}

	/// POST a form's signals to a page, as the page's own script does; the event stream that
	/// answers.
	pub async fn post(&self, path: &str, signals: &Value) -> Result<String> {
		let r = cli::client()
			.post(format!("{}{path}", self.base))
			.header("datastar-request", "true")
			.header("origin", &self.base)
			.header("cookie", &self.cookie)
			.json(signals)
			.send()
			.await
			.with_context(|| format!("POST {path}"))?;
		let status = r.status();
		let text = r.text().await?;
		if !status.is_success() {
			bail!("POST {path}: {status}: {text}");
		}
		Ok(text)
	}
}
