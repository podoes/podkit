//! A Podman for tests: it creates and starts anything, prints what it is told to, and records
//! each request.

use std::sync::{Arc, Mutex};

use axum::extract::Request;
use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use crate::podman::Podman;

#[derive(Clone, Copy, Default)]
pub(crate) struct Behaviour {
	/// Container create answers 500.
	pub(crate) refuse_create: bool,
	/// The logs of a container never end.
	pub(crate) hang_logs: bool,
	pub(crate) logs: &'static str,
	pub(crate) stdout: &'static str,
	pub(crate) stderr: &'static str,
	pub(crate) exit: i64,
}

#[derive(Default)]
pub(crate) struct Seen {
	/// `METHOD path`, without the API version.
	pub(crate) calls: Vec<String>,
	/// The body of each exec create.
	pub(crate) execs: Vec<Value>,
	/// What was written to an exec's stdin.
	pub(crate) stdin: String,
}

pub(crate) struct Fake {
	pub(crate) podman: Podman,
	pub(crate) seen: Arc<Mutex<Seen>>,
	_dir: tempfile::TempDir,
}

impl Fake {
	pub(crate) fn new(behaviour: Behaviour) -> Self {
		outbound::install_ring_provider();
		let dir = tempfile::tempdir().unwrap();
		let socket = dir.path().join("podman.sock");
		let listener = tokio::net::UnixListener::bind(&socket).unwrap();
		let seen = Arc::new(Mutex::new(Seen::default()));
		let shared = seen.clone();
		let app = axum::Router::new()
			.fallback(move |request: Request| answer(behaviour, shared.clone(), request));
		tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
		let podman = Podman::connect(&socket.display().to_string()).unwrap();
		Self {
			podman,
			seen,
			_dir: dir,
		}
	}

	pub(crate) fn removed(&self) -> Vec<String> {
		let seen = self.seen.lock().unwrap();
		seen.calls
			.iter()
			.filter_map(|c| c.strip_prefix("DELETE /containers/"))
			.map(str::to_owned)
			.collect()
	}

	/// Waits for a removal that runs in the background.
	pub(crate) async fn await_removed(&self, count: usize) -> Vec<String> {
		for _ in 0..200 {
			if self.removed().len() >= count {
				break;
			}
			tokio::time::sleep(std::time::Duration::from_millis(10)).await;
		}
		self.removed()
	}
}

fn frame(stream: u8, text: &str) -> Vec<u8> {
	let mut out = vec![stream, 0, 0, 0];
	out.extend(u32::try_from(text.len()).unwrap().to_be_bytes());
	out.extend(text.as_bytes());
	out
}

async fn answer(behaviour: Behaviour, seen: Arc<Mutex<Seen>>, mut request: Request) -> Response {
	let method = request.method().clone();
	let path = request.uri().path().to_owned();
	// `/v1.47/containers/x` is `/containers/x`.
	let path = match path.strip_prefix("/v1.") {
		Some(rest) => rest.find('/').map_or("", |at| &rest[at..]).to_owned(),
		None => path,
	};
	seen.lock().unwrap().calls.push(format!("{method} {path}"));
	if method == Method::POST && path.ends_with("/start") && path.starts_with("/exec/") {
		let stdin = seen.lock().unwrap().execs.last().unwrap()["AttachStdin"] == true;
		let upgrade = hyper::upgrade::on(&mut request);
		tokio::spawn(async move {
			let mut io = hyper_util::rt::TokioIo::new(upgrade.await.unwrap());
			if stdin {
				let mut text = String::new();
				io.read_to_string(&mut text).await.unwrap();
				seen.lock().unwrap().stdin = text;
			}
			for (stream, text) in [(1, behaviour.stdout), (2, behaviour.stderr)] {
				if !text.is_empty() {
					io.write_all(&frame(stream, text)).await.unwrap();
				}
			}
			io.shutdown().await.unwrap();
		});
		return (
			StatusCode::SWITCHING_PROTOCOLS,
			[(header::CONNECTION, "upgrade"), (header::UPGRADE, "tcp")],
		)
			.into_response();
	}
	let json = |v: Value| axum::Json(v).into_response();
	if method == Method::POST && path.ends_with("/exec") {
		let body = axum::body::to_bytes(request.into_body(), 1 << 20)
			.await
			.unwrap();
		seen.lock()
			.unwrap()
			.execs
			.push(serde_json::from_slice(&body).unwrap());
		return json(json!({ "Id": "e1" }));
	}
	match method {
		Method::GET if path.starts_with("/images/") => json(json!({ "Id": "sha256:abc" })),
		Method::GET if path.starts_with("/containers/") && path.ends_with("/json") => {
			json(json!({ "Id": "abc", "State": { "Running": false, "ExitCode": behaviour.exit } }))
		}
		Method::GET if path.starts_with("/exec/") => {
			json(json!({ "Running": false, "ExitCode": behaviour.exit }))
		}
		Method::GET if path.ends_with("/logs") => {
			if behaviour.hang_logs {
				std::future::pending::<()>().await;
			}
			frame(1, behaviour.logs).into_response()
		}
		Method::POST if path.ends_with("/containers/create") => {
			if behaviour.refuse_create {
				(StatusCode::INTERNAL_SERVER_ERROR, "no room").into_response()
			} else {
				json(json!({ "Id": "abc", "Warnings": [] }))
			}
		}
		Method::POST | Method::DELETE => StatusCode::NO_CONTENT.into_response(),
		_ => StatusCode::NOT_FOUND.into_response(),
	}
}
