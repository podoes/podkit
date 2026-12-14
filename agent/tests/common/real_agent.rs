//! The real `podkit-agent` binary on a data directory of its own, spoken to over its socket.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use proto::{DeploySpec, Event};

/// The real `podkit-agent` binary on a data directory of its own, spoken to over its socket.
/// `PODKIT_AGENT_BIN` names another binary, such as the release one out of the published image.
pub struct Agent {
	pub child: tokio::process::Child,
	data: PathBuf,
	podman_socket: String,
	http: reqwest::Client,
}

impl Agent {
	pub async fn start(data: &Path, podman_socket: &str) -> Self {
		std::fs::create_dir_all(data).unwrap();
		let log = std::fs::OpenOptions::new()
			.create(true)
			.append(true)
			.open(data.join("agent.log"))
			.unwrap();
		let child = tokio::process::Command::new(
			std::env::var_os("PODKIT_AGENT_BIN").unwrap_or_else(|| env!("CARGO_BIN_EXE_podkit-agent").into()),
		)
			.args(["--data-dir", data.to_str().unwrap()])
			.args(["--podman-socket", podman_socket])
			.stdout(Stdio::null())
			.stderr(log)
			.kill_on_drop(true)
			.spawn()
			.expect("start the agent");
		let http = reqwest::Client::builder()
			.unix_socket(data.join("agent.sock"))
			.build()
			.unwrap();
		let agent = Self {
			child,
			data: data.to_path_buf(),
			podman_socket: podman_socket.to_string(),
			http,
		};
		eventually("the agent answers", Duration::from_secs(30), || async {
			let r = agent.http.get("http://agent/v1/health").send().await.ok()?;
			r.status().is_success().then_some(())
		})
		.await;
		agent
	}

	pub async fn restart(&mut self) {
		self.child.kill().await.unwrap();
		let _ = std::fs::remove_file(self.data.join("agent.sock"));
		*self = Self::start(&self.data.clone(), &self.podman_socket.clone()).await;
	}

	pub async fn send(&self, method: reqwest::Method, path: &str, body: Vec<u8>) -> (u16, String) {
		let r = self
			.http
			.request(method, format!("http://agent{path}"))
			.header("content-type", "application/json")
			.body(body)
			.send()
			.await
			.expect("agent request");
		(r.status().as_u16(), r.text().await.unwrap())
	}

	pub async fn post(&self, path: &str, body: &impl serde::Serialize) -> (u16, String) {
		self.send(
			reqwest::Method::POST,
			path,
			serde_json::to_vec(body).unwrap(),
		)
		.await
	}

	pub async fn put(&self, path: &str, body: &impl serde::Serialize) -> (u16, String) {
		self.send(
			reqwest::Method::PUT,
			path,
			serde_json::to_vec(body).unwrap(),
		)
		.await
	}

	pub async fn deploy(&self, spec: &DeploySpec) {
		let (status, body) = self.post("/v1/deploy", spec).await;
		let last: Event = serde_json::from_str(body.lines().last().expect("an event")).unwrap();
		assert!(
			status == 200 && matches!(last, Event::Deployed { .. }),
			"deploy {}: {body}",
			spec.service
		);
	}
}

pub async fn eventually<T, F, Fut>(what: &str, timeout: Duration, mut attempt: F) -> T
where
	F: FnMut() -> Fut,
	Fut: Future<Output = Option<T>>,
{
	let start = Instant::now();
	loop {
		if let Some(found) = attempt().await {
			return found;
		}
		assert!(start.elapsed() < timeout, "gave up waiting: {what}");
		tokio::time::sleep(Duration::from_millis(300)).await;
	}
}
