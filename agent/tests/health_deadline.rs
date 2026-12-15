//! `GET /v1/health` answers within the 5 s the control plane waits, whatever hangs behind it.

use std::sync::Arc;
use std::time::{Duration, Instant};

use agent::podman::Podman;
use agent::supervisor::Supervisor;
use agent::{Ctx, routes};

/// A Podman socket that answers `/version` and never answers anything else.
fn podman_that_hangs_on_info(dir: &std::path::Path) -> Podman {
	let socket = dir.join("podman.sock");
	let listener = tokio::net::UnixListener::bind(&socket).unwrap();
	let app = axum::Router::new().fallback(|uri: axum::http::Uri| async move {
		if uri.path().ends_with("/version") {
			return axum::Json(serde_json::json!({"Version": "6.0.0"}));
		}
		std::future::pending().await
	});
	tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	Podman::connect(&socket.display().to_string()).unwrap()
}

#[tokio::test]
async fn health_answers_in_time_while_a_podman_call_hangs() {
	#[allow(deprecated)]
	let _ = rustls::crypto::ring::default_provider().install_default();
	let dir = tempfile::tempdir().unwrap();
	let podman = podman_that_hangs_on_info(dir.path());
	let ctx = Arc::new(Ctx {
		docker: podman.docker().clone(),
		data_dir: dir.path().to_path_buf(),
		podman_socket: String::new(),
		supervisor: Supervisor::start(podman.clone(), dir.path()).await,
		http: reqwest::Client::new(),
	});
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let addr = listener.local_addr().unwrap();
	tokio::spawn(async move { axum::serve(listener, routes::router(ctx)).await });

	let started = Instant::now();
	let response = reqwest::Client::new()
		.get(format!("http://{addr}/v1/health"))
		.timeout(Duration::from_secs(5))
		.send()
		.await
		.expect("answered within the control plane's wait");
	assert_eq!(response.status().as_u16(), 200);
	let body: serde_json::Value = response.json().await.unwrap();
	assert_eq!(body["podman_version"], "6.0.0");
	assert_eq!(body["rootless"], serde_json::Value::Null);
	assert!(started.elapsed() < Duration::from_secs(4));
}
