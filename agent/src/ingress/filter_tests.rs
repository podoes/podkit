use std::sync::{Arc, Mutex};

use axum::body::{Body, Bytes};
use axum::http::{Method, StatusCode, Uri};
use proto::Ingress;

use super::{PODKIT_ONLY, ensure_traefik, unfiltered_routes};
use crate::podman::Podman;

/// A Podman with `routed` containers and, with `cmd`, a Traefik started with it; records the
/// containers it is asked to create.
fn fake(
	routed: &'static str,
	cmd: Option<String>,
) -> (tempfile::TempDir, Podman, Arc<Mutex<Vec<String>>>) {
	let created = Arc::new(Mutex::new(Vec::<String>::new()));
	let seen = created.clone();
	let app = axum::Router::new().fallback(move |method: Method, uri: Uri, body: Bytes| {
		let (seen, cmd) = (seen.clone(), cmd.clone());
		async move {
			let path = uri.path().to_owned();
			let ok = |b: String| (StatusCode::OK, Body::from(b));
			if method == Method::POST && path.ends_with("/containers/create") {
				seen.lock()
					.unwrap()
					.push(String::from_utf8_lossy(&body).into_owned());
				return (
					StatusCode::CREATED,
					Body::from(r#"{"Id":"t","Warnings":[]}"#),
				);
			}
			if path.ends_with("/containers/json") {
				return ok(routed.to_owned());
			}
			if path.ends_with("/containers/podkit-traefik/json") {
				return match cmd {
					Some(cmd) => ok(serde_json::json!({
						"Config": { "Cmd": [cmd], "Labels": {} },
					})
					.to_string()),
					None => (StatusCode::NOT_FOUND, Body::from(r#"{"message":"no"}"#)),
				};
			}
			if path.ends_with("/networks/create") {
				return (
					StatusCode::CREATED,
					Body::from(r#"{"Id":"n","Warning":""}"#),
				);
			}
			if path.contains("/images/") {
				return ok(r#"{"Id":"sha256:aaa","Config":{}}"#.to_owned());
			}
			ok("{}".to_owned())
		}
	});
	let dir = tempfile::tempdir().unwrap();
	let socket = dir.path().join("podman.sock");
	let listener = tokio::net::UnixListener::bind(&socket).unwrap();
	tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	let podman = Podman::connect(&socket.display().to_string()).unwrap();
	(dir, podman, created)
}

const RELAY: &str = r#"[{"Id":"r","Names":["/podkit-dash"],"Labels":{"traefik.enable":"true"}},
		{"Id":"a","Names":["/app-1-x"],"Labels":{"traefik.enable":"true","podkit.service":"app-1"}}]"#;
const OWN: &str = r#"[{"Id":"a","Names":["/app-1-x"],
		"Labels":{"traefik.enable":"true","podkit.service":"app-1"}}]"#;

/// Whether the Traefik that `ensure` created is limited to podkit's containers.
async fn created_filtered(routed: &'static str, cmd: Option<String>) -> bool {
	let (dir, podman, created) = fake(routed, cmd);
	let ingress = Ingress {
		http_port: 80,
		https_port: 443,
		acme_email: None,
		proxy: proto::Proxy::Traefik,
		acme_directory: None,
		acme_ca_file: None,
		dns: Vec::new(),
		private: None,
	};
	ensure_traefik(&podman, &ingress, "/run/podman.sock", dir.path())
		.await
		.unwrap();
	let created = created.lock().unwrap();
	assert_eq!(created.len(), 1);
	assert!(created[0].contains("--providers.docker.exposedbydefault=false"));
	created[0].contains("providers.docker.constraints")
}

#[tokio::test]
async fn the_filter_waits_while_it_would_cut_a_route_off_and_then_stays() {
	assert!(created_filtered(OWN, None).await);
	assert!(!created_filtered(RELAY, None).await);
	assert!(!created_filtered(RELAY, Some("--old".to_owned())).await);
	assert!(created_filtered(RELAY, Some(PODKIT_ONLY.to_owned())).await);
}

#[tokio::test]
async fn only_an_unfiltered_proxy_reports_what_podkit_did_not_make() {
	let (_dir, podman, _) = fake(RELAY, Some("--old".to_owned()));
	assert_eq!(unfiltered_routes(&podman).await.unwrap(), ["podkit-dash"]);
	let (_dir, podman, _) = fake(RELAY, Some(PODKIT_ONLY.to_owned()));
	assert!(unfiltered_routes(&podman).await.unwrap().is_empty());
	let (_dir, podman, _) = fake(RELAY, None);
	assert!(unfiltered_routes(&podman).await.unwrap().is_empty());
}
