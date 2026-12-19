//! The control plane deletes a model's volume as soon as its download job reports an end. The
//! downloader container holds that volume, so it must be gone before the terminal event is sent
//! (#476). A Podman socket that takes its time to remove a container stands in for a busy host.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use agent::Ctx;
use agent::model_download;
use agent::podman::Podman;
use agent::supervisor::Supervisor;
use axum::Json;
use axum::http::{Method, StatusCode, Uri};
use axum::response::IntoResponse;
use proto::{Event, ModelDownloadRequest};
use serde_json::json;
use tokio::sync::mpsc;

struct Fake {
	deletes: AtomicUsize,
	removed: AtomicBool,
	exit_code: i64,
}

/// A Podman socket with the one container of a download: it runs for no time, exits with
/// `exit_code`, and `DELETE /containers/..` takes 300 ms to remove it. The first delete is the
/// agent clearing a stale name and finds nothing.
fn podman(dir: &std::path::Path, fake: Arc<Fake>) -> Podman {
	let socket = dir.join("podman.sock");
	let listener = tokio::net::UnixListener::bind(&socket).unwrap();
	let app = axum::Router::new().fallback(move |method: Method, uri: Uri| {
		let fake = fake.clone();
		async move {
			let path = uri.path().to_owned();
			let tail = path.rsplit('/').next().unwrap_or_default().to_owned();
			match (method.as_str(), tail.as_str()) {
				("GET", "version") => Json(json!({"Version": "6.0.0"})).into_response(),
				("GET", "json") if path.contains("/images/") => {
					Json(json!({"Id": "sha256:aa"})).into_response()
				}
				("GET", _) if path.contains("/volumes/") => {
					Json(json!({"Name": "v", "Driver": "local", "Mountpoint": "/m", "Labels": {}, "Scope": "local", "Options": {}})).into_response()
				}
				("DELETE", _) if path.contains("/containers/") => {
					if fake.deletes.fetch_add(1, Ordering::SeqCst) == 0 {
						return StatusCode::NOT_FOUND.into_response();
					}
					tokio::time::sleep(Duration::from_millis(300)).await;
					fake.removed.store(true, Ordering::SeqCst);
					StatusCode::NO_CONTENT.into_response()
				}
				("POST", "create") => {
					(StatusCode::CREATED, Json(json!({"Id": "c1", "Warnings": []}))).into_response()
				}
				("POST", "start") => StatusCode::NO_CONTENT.into_response(),
				("GET", "logs") => StatusCode::OK.into_response(),
				("GET", "json") if path.contains("/containers/") => Json(json!({
					"Id": "c1",
					"State": {"Running": false, "ExitCode": fake.exit_code}
				}))
				.into_response(),
				_ => StatusCode::NOT_FOUND.into_response(),
			}
		}
	});
	tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	Podman::connect(&socket.display().to_string()).unwrap()
}

async fn terminal_event_and_whether_the_container_was_gone(exit_code: i64) -> (Event, bool) {
	#[allow(deprecated)]
	let _ = rustls::crypto::ring::default_provider().install_default();
	let dir = tempfile::tempdir().unwrap();
	let fake = Arc::new(Fake {
		deletes: AtomicUsize::new(0),
		removed: AtomicBool::new(false),
		exit_code,
	});
	let podman = podman(dir.path(), fake.clone());
	let ctx = Arc::new(Ctx {
		docker: podman.docker().clone(),
		data_dir: dir.path().to_path_buf(),
		podman_socket: String::new(),
		supervisor: Supervisor::start(podman.clone(), dir.path()).await,
		http: reqwest::Client::new(),
	});
	let (tx, mut rx) = mpsc::channel(256);
	tokio::spawn(model_download::run(
		ctx,
		ModelDownloadRequest {
			volume: "model-v".to_owned(),
			repo: "org/repo".to_owned(),
			revision: "main".to_owned(),
			include: vec!["a.gguf".to_owned()],
			token: None,
		},
		tx,
	));
	loop {
		let event = tokio::time::timeout(Duration::from_secs(20), rx.recv())
			.await
			.expect("a terminal event")
			.expect("the channel stays open until the terminal event");
		if event.is_terminal() {
			return (event, fake.removed.load(Ordering::SeqCst));
		}
	}
}

#[tokio::test]
async fn a_finished_download_has_removed_its_container_when_done_is_sent() {
	let (event, gone) = terminal_event_and_whether_the_container_was_gone(0).await;
	assert_eq!(event, Event::Done);
	assert!(
		gone,
		"Done was sent while the downloader still held the volume"
	);
}

#[tokio::test]
async fn a_failed_download_has_removed_its_container_when_failed_is_sent() {
	let (event, gone) = terminal_event_and_whether_the_container_was_gone(1).await;
	assert!(matches!(event, Event::Failed { .. }), "{event:?}");
	assert!(
		gone,
		"Failed was sent while the downloader still held the volume"
	);
}
