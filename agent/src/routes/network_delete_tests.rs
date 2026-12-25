use std::sync::Arc;

use axum::http::{Method, StatusCode, Uri};

use crate::podman::Podman;
use crate::supervisor::Supervisor;
use crate::{Ctx, routes};

const REFUSAL: &str = "network podkit-env-7 has associated containers with it. Use -f to forcibly delete containers and pods: network is being used";

/// What the fake Podman did to `podkit-env-7`: every disconnect, as `"<container>"`.
type Disconnects = Arc<std::sync::Mutex<Vec<String>>>;

/// A Podman socket where `podkit-env-7` has the `running` containers on it, which its
/// network inspect lists, and the `stopped` ones, which only its container list shows.
/// Removing the network with any container on it is answered with `refusal`, as Podman 4.9
/// to 6.2 answer: a 500 with a message and not a 409.
fn podman_with(
	dir: &std::path::Path,
	running: &[&str],
	stopped: &[&str],
	refusal: &'static str,
) -> (Podman, Disconnects) {
	let owned = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
	let state = Arc::new(std::sync::Mutex::new((owned(running), owned(stopped))));
	let disconnects = Disconnects::default();
	let log = disconnects.clone();
	let app =
		axum::Router::new().fallback(move |method: Method, uri: Uri, body: axum::body::Bytes| {
			let (state, log) = (state.clone(), log.clone());
			async move {
				let mut state = state.lock().unwrap();
				let path = uri.path().to_owned();
				match (
					method,
					path.rsplit('/').take(2).collect::<Vec<_>>().as_slice(),
				) {
					(Method::GET, ["podkit-env-7", "networks"]) => {
						let on: serde_json::Map<String, serde_json::Value> = state
							.0
							.iter()
							.map(|c| (c.clone(), serde_json::json!({ "Name": c })))
							.collect();
						(
							StatusCode::OK,
							serde_json::json!({ "Name": "podkit-env-7", "Containers": on })
								.to_string(),
						)
					}
					(Method::GET, ["json", "containers"]) => {
						let all = uri.query().is_some_and(|q| q.contains("all=true"));
						let list: Vec<_> = state
							.0
							.iter()
							.chain(state.1.iter().filter(|_| all))
							.map(|c| serde_json::json!({ "Id": c, "Names": [format!("/{c}")] }))
							.collect();
						(StatusCode::OK, serde_json::json!(list).to_string())
					}
					(Method::POST, ["disconnect", _]) => {
						let who = serde_json::from_slice::<serde_json::Value>(&body)
							.ok()
							.and_then(|b| b["Container"].as_str().map(str::to_owned))
							.unwrap_or_default();
						state.0.retain(|c| *c != who);
						log.lock().unwrap().push(who);
						(StatusCode::OK, "{}".to_owned())
					}
					(Method::DELETE, ["podkit-env-7", "networks"]) => {
						if state.0.is_empty() && state.1.is_empty() {
							(StatusCode::NO_CONTENT, String::new())
						} else {
							(
								StatusCode::INTERNAL_SERVER_ERROR,
								serde_json::json!({ "message": refusal }).to_string(),
							)
						}
					}
					_ => (StatusCode::NOT_FOUND, "{}".to_owned()),
				}
			}
		});
	let socket = dir.join("podman.sock");
	let listener = tokio::net::UnixListener::bind(&socket).unwrap();
	tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	(
		Podman::connect(&socket.display().to_string()).unwrap(),
		disconnects,
	)
}

async fn delete_with(
	running: &[&str],
	stopped: &[&str],
	refusal: &'static str,
) -> (u16, String, Vec<String>) {
	outbound::install_ring_provider();
	let dir = tempfile::tempdir().unwrap();
	let (podman, disconnects) = podman_with(dir.path(), running, stopped, refusal);
	let supervisor = Supervisor::start(podman.clone(), dir.path()).await;
	let ctx = Arc::new(Ctx {
		docker: podman.docker().clone(),
		data_dir: dir.path().to_path_buf(),
		podman_socket: String::new(),
		supervisor,
		http: reqwest::Client::new(),
	});
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let addr = listener.local_addr().unwrap();
	tokio::spawn(async move { axum::serve(listener, routes::router(ctx)).await });
	let response = reqwest::Client::new()
		.delete(format!("http://{addr}/v1/networks/podkit-env-7"))
		.send()
		.await
		.unwrap();
	let status = response.status().as_u16();
	let body = response.text().await.unwrap();
	let disconnects = disconnects.lock().unwrap().clone();
	(status, body, disconnects)
}

async fn delete(refusal: &'static str) -> (u16, String) {
	let (status, body, _) = delete_with(&["podkit-app-1-2"], &[], refusal).await;
	(status, body)
}

#[tokio::test]
async fn a_network_with_containers_is_a_conflict_that_names_them() {
	for refusal in [REFUSAL, "cannot remove network: network is being used"] {
		let (status, body) = delete(refusal).await;
		assert_eq!(status, 409, "{refusal}: {body}");
		assert!(body.contains("podkit-app-1-2"), "{body}");
	}
}

#[tokio::test]
async fn a_stopped_leftover_keeps_the_proxy_attached_and_is_named_in_the_conflict() {
	let (status, body, disconnects) =
		delete_with(&["podkit-traefik"], &["podkit-app-7-1"], REFUSAL).await;
	assert_eq!(status, 409, "{body}");
	assert!(body.contains("podkit-app-7-1"), "{body}");
	assert_eq!(
		disconnects,
		Vec::<String>::new(),
		"the proxy was detached for a delete that could not succeed"
	);
}

#[tokio::test]
async fn the_proxy_alone_is_released_and_the_network_removed() {
	let (status, body, disconnects) = delete_with(&["podkit-traefik"], &[], REFUSAL).await;
	assert_eq!(status, 204, "{body}");
	assert_eq!(disconnects, ["podkit-traefik"]);
}

#[tokio::test]
async fn another_refusal_stays_an_error() {
	let (status, body) = delete("netavark: permission denied").await;
	assert_eq!(status, 500, "{body}");
}
