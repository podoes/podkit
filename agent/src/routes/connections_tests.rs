use std::sync::Arc;

use axum::http::StatusCode;

use crate::podman::Podman;
use crate::supervisor::Supervisor;
use crate::{Ctx, routes};

/// A Podman socket where `podkit-traefik` runs and publishes `port`, or nothing runs.
fn fake_podman(dir: &std::path::Path, port: Option<u16>) -> Podman {
	let app = axum::Router::new().fallback(move |uri: axum::http::Uri| async move {
		match (uri.path().ends_with("/podkit-traefik/json"), port) {
			(true, Some(port)) => (
				StatusCode::OK,
				serde_json::json!({
					"Id": "t", "Name": "/podkit-traefik",
					"State": { "Running": true },
					"NetworkSettings": { "Ports": {
						"80/tcp": [{ "HostIp": "0.0.0.0", "HostPort": port.to_string() }]
					}},
				})
				.to_string(),
			),
			_ => (StatusCode::NOT_FOUND, "{}".to_owned()),
		}
	});
	let socket = dir.join("podman.sock");
	let listener = tokio::net::UnixListener::bind(&socket).unwrap();
	tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	Podman::connect(&socket.display().to_string()).unwrap()
}

async fn open(podman: Podman, dir: &std::path::Path) -> serde_json::Value {
	outbound::install_ring_provider();
	let supervisor = Supervisor::start(podman.clone(), dir).await;
	let ctx = Arc::new(Ctx {
		docker: podman.docker().clone(),
		data_dir: dir.to_path_buf(),
		podman_socket: String::new(),
		supervisor,
		http: reqwest::Client::new(),
	});
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let addr = listener.local_addr().unwrap();
	tokio::spawn(async move { axum::serve(listener, routes::router(ctx)).await });
	reqwest::get(format!("http://{addr}/v1/ingress/connections"))
		.await
		.unwrap()
		.json()
		.await
		.unwrap()
}

#[tokio::test]
async fn connections_route_reports_open_and_unknown() {
	let dir = tempfile::tempdir().unwrap();
	let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let port = proxy.local_addr().unwrap().port();
	let mut clients = Vec::new();
	let mut served = Vec::new();
	for _ in 0..3 {
		clients.push(
			tokio::net::TcpStream::connect(("127.0.0.1", port))
				.await
				.unwrap(),
		);
		served.push(proxy.accept().await.unwrap());
	}
	assert_eq!(
		open(fake_podman(dir.path(), Some(port)), dir.path()).await,
		serde_json::json!({ "open": 3 })
	);
	drop(served);
	drop(clients);

	let none = tempfile::tempdir().unwrap();
	assert_eq!(
		open(fake_podman(none.path(), None), none.path()).await,
		serde_json::json!({ "open": null }),
		"no proxy runs"
	);
}
