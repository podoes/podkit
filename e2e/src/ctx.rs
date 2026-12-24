//! What every scenario shares: the API, the team, the nodes, and polling.

use std::collections::BTreeMap;
use std::future::Future;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use cli::api::{Api, Fail};
use serde::Deserialize;
use serde_json::Value;
use tokio::process::Command;

/// The machines of the lab, from `$PROVA_NODES`.
#[derive(Deserialize)]
pub struct Nodes {
	ssh_opts: Vec<String>,
	nodes: BTreeMap<String, Node>,
}

#[derive(Deserialize)]
struct Node {
	user: String,
	host: String,
	ssh_port: u16,
	ip: String,
	#[serde(default)]
	ports: BTreeMap<String, u16>,
}

impl Nodes {
	fn node(&self, name: &str) -> Result<&Node> {
		self.nodes
			.get(name)
			.ok_or_else(|| anyhow!("the lab has no node {name}"))
	}

	/// `http://host:port` that reaches `guest_port` of the node from where the scenario runs.
	pub fn url(&self, node: &str, guest_port: u16) -> Result<String> {
		let n = self.node(node)?;
		let port = n
			.ports
			.get(&guest_port.to_string())
			.copied()
			.unwrap_or(guest_port);
		Ok(format!("http://{}:{port}", n.host))
	}

	/// The address other machines of the lab use for the node.
	pub fn ip(&self, node: &str) -> Result<&str> {
		Ok(&self.node(node)?.ip)
	}

	/// Run `cmd` on the node over SSH; stdout on success.
	pub async fn ssh(&self, node: &str, cmd: &str) -> Result<String> {
		let n = self.node(node)?;
		let out = Command::new("ssh")
			.args(&self.ssh_opts)
			.args([
				"-p",
				&n.ssh_port.to_string(),
				&format!("{}@{}", n.user, n.host),
				cmd,
			])
			.output()
			.await
			.context("run ssh")?;
		if !out.status.success() {
			bail!(
				"ssh {node}: {cmd}: {}: {}",
				out.status,
				String::from_utf8_lossy(&out.stderr).trim()
			);
		}
		Ok(String::from_utf8_lossy(&out.stdout).into_owned())
	}
}

/// One scenario's view of the world.
pub struct Ctx {
	pub api: Api,
	/// podkit's address, as `PODKIT_URL` gives it.
	pub url: String,
	/// The API token, for the requests `Api` has no method for.
	token: String,
	pub team: String,
	pub nodes: Nodes,
	pub run_id: String,
}

fn var(name: &str) -> Result<String> {
	std::env::var(name).with_context(|| format!("{name} is not set"))
}

impl Ctx {
	/// Read `PODKIT_URL`, `PODKIT_TOKEN`, `PODKIT_TEAM` and `$PROVA_NODES`.
	pub fn from_env() -> Result<Self> {
		let nodes_file =
			std::fs::read_to_string(var("PROVA_NODES")?).context("read $PROVA_NODES")?;
		let url = var("PODKIT_URL")?;
		let token = var("PODKIT_TOKEN")?;
		Ok(Self {
			api: Api::new(cli::client(), &url, &token),
			url,
			token,
			team: var("PODKIT_TEAM")?,
			nodes: serde_json::from_str(&nodes_file).context("parse $PROVA_NODES")?,
			run_id: var("PROVA_RUN_ID")?,
		})
	}

	/// `/teams/{team}{rest}`.
	pub fn team_path(&self, rest: &str) -> String {
		format!("/teams/{}{rest}", self.team)
	}

	pub async fn get(&self, path: &str) -> Result<Value> {
		self.api.get(path).await.map_err(fail)
	}

	pub async fn post(&self, path: &str, body: &Value) -> Result<Value> {
		self.api.post(path, Some(body)).await.map_err(fail)
	}

	pub async fn put(&self, path: &str, body: &Value) -> Result<Value> {
		self.api.put(path, body).await.map_err(fail)
	}

	pub async fn delete(&self, path: &str) -> Result<Value> {
		self.api.delete(path).await.map_err(fail)
	}

	pub async fn patch(&self, path: &str, body: &Value) -> Result<()> {
		let r = cli::client()
			.patch(format!("{}/api/v1{path}", self.url))
			.bearer_auth(&self.token)
			.json(body)
			.send()
			.await
			.with_context(|| format!("PATCH {path}"))?;
		let status = r.status();
		if !status.is_success() {
			bail!("PATCH {path}: {status}: {}", r.text().await?);
		}
		Ok(())
	}
}

/// A `cli` failure as an `anyhow` error.
pub fn fail(f: Fail) -> anyhow::Error {
	anyhow!(f.message)
}

/// Call `f` every 3 seconds until it returns `Some`, or fail with `what` after `secs`.
pub async fn until<T, F, Fut>(what: &str, secs: u64, mut f: F) -> Result<T>
where
	F: FnMut() -> Fut,
	Fut: Future<Output = Result<Option<T>>>,
{
	let deadline = Instant::now() + Duration::from_secs(secs);
	let mut last = String::new();
	loop {
		match f().await {
			Ok(Some(v)) => return Ok(v),
			Ok(None) => {}
			Err(e) => last = format!(" (last error: {e:#})"),
		}
		if Instant::now() >= deadline {
			bail!("{what}: not done after {secs}s{last}");
		}
		tokio::time::sleep(Duration::from_secs(3)).await;
	}
}
