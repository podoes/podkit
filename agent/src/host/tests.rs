//! What the host view refuses, against a fake Podman, and what a prune would take.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Method, StatusCode, Uri};
use bollard::models::{ContainerSummary, ImageSummary, MountPoint, Volume};
use proto::host::HostAction;

use super::{HostError, act, dangling_volumes, inspect, normalized, unused_images};
use crate::managed::Host;
use crate::podman::Podman;

const PLAIN: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const APP: &str = "2222222222222222222222222222222222222222222222222222222222222222";
const ALIAS: &str = "3333333333333333333333333333333333333333333333333333333333333333";

fn host() -> Host {
	Host {
		own_id: None,
		data_dir: PathBuf::from("/var/lib/agent"),
	}
}

/// Answers inspect for [`PLAIN`] (nobody's), [`APP`] (podkit's) and [`ALIAS`] (a name that
/// resolves to another container), and records everything that would change something.
fn fake() -> (tempfile::TempDir, Podman, Arc<Mutex<Vec<String>>>) {
	let writes = Arc::new(Mutex::new(Vec::<String>::new()));
	let seen = writes.clone();
	let app = axum::Router::new().fallback(move |method: Method, uri: Uri| {
		let seen = seen.clone();
		async move {
			let path = uri.path().to_owned();
			if method != Method::GET {
				seen.lock().unwrap().push(format!(
					"{method} {path}?{}",
					uri.query().unwrap_or_default()
				));
				return (StatusCode::NO_CONTENT, Body::empty());
			}
			let found = |id: &str, name: &str, labels: &str| {
				Body::from(format!(
					r#"{{"Id":"{id}","Name":"/{name}","Config":{{"Image":"alpine","Env":["TOKEN=hunter2","PLAIN=1"],"Cmd":["serve","--key=hunter3"],"Labels":{labels}}}}}"#
				))
			};
			let body = if path.ends_with(&format!("/containers/{PLAIN}/json")) {
				found(PLAIN, "web", r#"{"com.example.key":"hunter4"}"#)
			} else if path.ends_with(&format!("/containers/{APP}/json")) {
				found(APP, "web2", r#"{"podkit.service":"app-7"}"#)
			} else if path.ends_with(&format!("/containers/{ALIAS}/json")) {
				found(PLAIN, ALIAS, "{}")
			} else {
				return (StatusCode::NOT_FOUND, Body::from(r#"{"message":"no"}"#));
			};
			(StatusCode::OK, body)
		}
	});
	let dir = tempfile::tempdir().unwrap();
	let socket = dir.path().join("podman.sock");
	let listener = tokio::net::UnixListener::bind(&socket).unwrap();
	tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	let podman = Podman::connect(&socket.display().to_string()).unwrap();
	(dir, podman, writes)
}

#[tokio::test]
async fn nothing_is_done_to_podkits_container_or_to_a_name() {
	let (_dir, podman, writes) = fake();
	let actions = [
		HostAction::Start,
		HostAction::Stop,
		HostAction::Restart,
		HostAction::Remove,
	];
	for action in actions {
		let managed = act(&podman, &host(), APP, action).await;
		assert!(matches!(managed, Err(HostError::Managed)), "{managed:?}");
		let name = act(&podman, &host(), "web", action).await;
		assert!(matches!(name, Err(HostError::NotAnId)), "{name:?}");
		let alias = act(&podman, &host(), ALIAS, action).await;
		assert!(matches!(alias, Err(HostError::NotFound)), "{alias:?}");
	}
	let looked = inspect(&podman, &host(), APP, true).await;
	assert!(matches!(looked, Err(HostError::Managed)), "{looked:?}");
	assert_eq!(*writes.lock().unwrap(), Vec::<String>::new());
}

#[tokio::test]
async fn a_removal_keeps_the_volumes_and_a_stop_names_the_full_id() {
	let (_dir, podman, writes) = fake();
	act(&podman, &host(), PLAIN, HostAction::Stop)
		.await
		.unwrap();
	act(&podman, &host(), PLAIN, HostAction::Remove)
		.await
		.unwrap();
	let writes = writes.lock().unwrap();
	assert_eq!(writes.len(), 2, "{writes:?}");
	assert!(
		writes[0].contains(&format!("/containers/{PLAIN}/stop")),
		"{writes:?}"
	);
	assert!(
		writes[1].starts_with("DELETE ") && writes[1].contains(PLAIN),
		"{writes:?}"
	);
	assert!(
		writes[1].contains("v=false") && writes[1].contains("force=true"),
		"{writes:?}"
	);
}

#[tokio::test]
async fn an_inspect_that_may_not_reveal_carries_no_value() {
	let (_dir, podman, _) = fake();
	let hidden = inspect(&podman, &host(), PLAIN, false).await.unwrap();
	assert_eq!(hidden.env_names, ["PLAIN", "TOKEN"]);
	assert_eq!(hidden.label_names, ["com.example.key"]);
	assert_eq!(hidden.secrets, None);
	let text = serde_json::to_string(&hidden).unwrap();
	assert!(!text.contains("hunter"), "{text}");

	let shown = inspect(&podman, &host(), PLAIN, true).await.unwrap();
	let secrets = shown.secrets.unwrap();
	assert_eq!(secrets.env, ["TOKEN=hunter2", "PLAIN=1"]);
	assert_eq!(secrets.command, ["serve", "--key=hunter3"]);
	assert_eq!(secrets.labels, ["com.example.key=hunter4"]);
}

fn image(id: &str, tags: &[&str], digests: &[&str]) -> ImageSummary {
	ImageSummary {
		id: format!("sha256:{id}"),
		repo_tags: tags.iter().map(|t| (*t).to_owned()).collect(),
		repo_digests: digests.iter().map(|d| (*d).to_owned()).collect(),
		..Default::default()
	}
}

#[test]
fn a_prune_takes_no_image_in_use_of_podkits_or_that_a_rollback_needs() {
	let images = [
		image("free", &["docker.io/library/nginx:1.27"], &[]),
		image("loose", &[], &[]),
		image("stopped", &["docker.io/library/redis:7"], &[]),
		image("built", &["localhost/podkit-app-1:abc"], &[]),
		image("release", &["ghcr.io/podoes/podkit:0.3.0"], &[]),
		image("deployed", &[], &["ghcr.io/acme/api@sha256:d1d1"]),
		image("tagged", &["docker.io/library/postgres:17-alpine"], &[]),
		image("hub", &["docker.io/acme/worker:latest"], &[]),
	];
	let containers = [ContainerSummary {
		image_id: Some("sha256:stopped".to_owned()),
		..Default::default()
	}];
	let keep = [
		"ghcr.io/acme/api@sha256:d1d1".to_owned(),
		"postgres:17-alpine".to_owned(),
		"acme/worker".to_owned(),
	];
	let ids: Vec<&str> = unused_images(&images, &containers, &keep)
		.iter()
		.map(|i| i.id.as_str())
		.collect();
	assert_eq!(ids, ["sha256:free", "sha256:loose"]);
}

#[test]
fn references_compare_written_out_in_full() {
	assert_eq!(normalized("nginx"), "docker.io/library/nginx:latest");
	assert_eq!(normalized("acme/api:2"), "docker.io/acme/api:2");
	assert_eq!(normalized("localhost/x"), "localhost/x:latest");
	assert_eq!(
		normalized("reg.example:5000/a/b"),
		"reg.example:5000/a/b:latest"
	);
	assert_eq!(normalized("ghcr.io/a/b@sha256:ff"), "ghcr.io/a/b@sha256:ff");
}

#[test]
fn a_prune_takes_no_volume_that_is_mounted_or_podkits() {
	let volume = |name: &str| Volume {
		name: name.to_owned(),
		..Default::default()
	};
	let labelled = Volume {
		name: "keep-me".to_owned(),
		labels: [("podkit.backup".to_owned(), "1".to_owned())].into(),
		..Default::default()
	};
	let volumes = [
		volume("orphan"),
		volume("of-a-stopped-container"),
		volume("podkit-db-1-data"),
		volume("podkit-vol-2"),
		volume("podkit-stack-3-data"),
		volume("model-files-4"),
		volume("ts-app-5-state"),
		volume("srv_podkit-db"),
		labelled,
	];
	let containers = [ContainerSummary {
		mounts: Some(vec![MountPoint {
			typ: Some("volume".to_owned()),
			name: Some("of-a-stopped-container".to_owned()),
			..Default::default()
		}]),
		..Default::default()
	}];
	let names: Vec<&str> = dangling_volumes(&volumes, &containers)
		.iter()
		.map(|v| v.name.as_str())
		.collect();
	assert_eq!(names, ["orphan"]);
}
