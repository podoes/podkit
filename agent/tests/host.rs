//! The host view against a real rootless Podman, on containers made here and removed here.
//!
//! `PODKIT_LIVE_PODMAN_SOCKET` may be a Podman in use: nothing is pruned there. The prune test
//! takes `PODKIT_PRUNE_PODMAN_SOCKET`, which must be a service with a store of its own
//! (`podman --root <dir> --runroot <dir> system service`), since it removes what is unused.
//!
//! Run with `cargo test -p agent --test host -- --ignored --test-threads=1`.

use std::collections::HashMap;
use std::sync::Arc;

use agent::Ctx;
use agent::host::{self, HostError};
use agent::podman::Podman;
use agent::supervisor::Supervisor;
use bollard::models::{ContainerCreateBody, HostConfig, VolumeCreateRequest};
use bollard::query_parameters::CreateContainerOptions;
use proto::host::{HostAction, PruneRequest};

const IMAGE: &str = "docker.io/library/alpine:3.21";

async fn create(podman: &Podman, name: &str, labels: &[(&str, &str)], script: &str) -> String {
	let id = podman
		.docker()
		.create_container(
			Some(CreateContainerOptions {
				name: Some(name.to_owned()),
				..Default::default()
			}),
			ContainerCreateBody {
				image: Some(IMAGE.to_owned()),
				cmd: Some(vec!["sh".to_owned(), "-c".to_owned(), script.to_owned()]),
				env: Some(vec!["SECRET=hunter2".to_owned()]),
				labels: Some(
					labels
						.iter()
						.map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
						.collect::<HashMap<_, _>>(),
				),
				volumes: Some(vec!["/scratch".to_owned()]),
				stop_timeout: Some(1),
				host_config: Some(HostConfig::default()),
				..Default::default()
			},
		)
		.await
		.unwrap()
		.id;
	podman.start(&id).await.unwrap();
	id
}

#[tokio::test]
#[ignore = "needs PODKIT_LIVE_PODMAN_SOCKET and the alpine image"]
async fn a_plain_container_is_listed_read_stopped_and_removed_and_podkits_is_left_alone() {
	outbound::install_ring_provider();
	let socket = std::env::var("PODKIT_LIVE_PODMAN_SOCKET").expect("PODKIT_LIVE_PODMAN_SOCKET");
	let data = tempfile::tempdir().unwrap();
	let podman = Podman::connect(&socket).unwrap();
	let ctx = Arc::new(Ctx {
		docker: podman.docker().clone(),
		data_dir: data.path().to_path_buf(),
		podman_socket: socket,
		supervisor: Supervisor::start(podman.clone(), data.path()).await,
		http: reqwest::Client::new(),
	});
	let host = host::host_of(&ctx);
	let pid = std::process::id();
	let (plain_name, mine_name) = (
		format!("hostlive-{pid}"),
		format!("hostlive-{pid}-labelled"),
	);
	let script = "echo hello from the host; sleep 120";
	let plain = create(&podman, &plain_name, &[], script).await;
	let mine = create(&podman, &mine_name, &[("podkit.service", "app-1")], script).await;
	let scratch: Vec<String> = podman
		.inspect(&plain)
		.await
		.unwrap()
		.unwrap()
		.mounts
		.unwrap()
		.into_iter()
		.filter_map(|m| m.name)
		.collect();

	let listed = host::list(&ctx.podman(), &host).await.unwrap();
	// The logs through the agent's own route, over its own socket.
	let api = data.path().join("agent.sock");
	let listener = tokio::net::UnixListener::bind(&api).unwrap();
	let router = agent::routes::router(ctx.clone());
	tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
	let client = reqwest::Client::builder().unix_socket(api).build().unwrap();
	let logs = |id: String| {
		let client = client.clone();
		async move {
			let url = format!("http://agent/v1/host/containers/{id}/logs?tail=10");
			let answer = client.get(url).send().await.unwrap();
			(answer.status().as_u16(), answer.text().await.unwrap())
		}
	};
	let (plain_status, plain_logs) = logs(plain.clone()).await;
	let (mine_status, mine_logs) = logs(mine.clone()).await;
	let looked = host::inspect(&ctx.podman(), &host, &plain, false)
		.await
		.unwrap();
	let mut refused = Vec::new();
	for action in [HostAction::Stop, HostAction::Restart, HostAction::Remove] {
		refused.push(host::act(&ctx.podman(), &host, &mine, action).await);
	}
	let stopped = host::act(&ctx.podman(), &host, &plain, HostAction::Stop).await;
	let after_stop = podman.inspect(&plain).await.unwrap().unwrap();
	let removed = host::act(&ctx.podman(), &host, &plain, HostAction::Remove).await;
	let after_remove = podman.inspect(&plain).await.unwrap();
	let labelled = podman.inspect(&mine).await.unwrap().unwrap();
	let kept = match scratch.first() {
		Some(name) => podman.docker().inspect_volume(name).await.is_ok(),
		None => false,
	};

	let _ = podman.remove(&mine).await;
	let _ = podman.remove(&plain).await;
	for name in &scratch {
		let _ = podman.remove_volume(name).await;
	}

	let entry = |id: &str| listed.containers.iter().find(|c| c.id == id).unwrap();
	assert_eq!(entry(&plain).name, plain_name);
	assert!(entry(&plain).managed.is_none());
	assert!(entry(&plain).mem_used.is_some_and(|m| m > 0));
	assert!(entry(&mine).managed.is_some());
	assert!(
		listed.user.is_some() && listed.rootless == Some(true),
		"{listed:?}"
	);
	assert_eq!(plain_status, 200);
	assert!(plain_logs.contains("hello from the host"), "{plain_logs}");
	assert_eq!(mine_status, 409, "{mine_logs}");
	assert!(!mine_logs.contains("hello from the host"), "{mine_logs}");
	assert!(looked.env_names.contains(&"SECRET".to_owned()));
	assert!(!format!("{looked:?}").contains("hunter2"), "{looked:?}");
	for result in refused {
		assert!(matches!(result, Err(HostError::Managed)), "{result:?}");
	}
	stopped.unwrap();
	assert_eq!(after_stop.state.and_then(|s| s.running), Some(false));
	removed.unwrap();
	assert!(after_remove.is_none());
	assert_eq!(labelled.state.and_then(|s| s.running), Some(true));
	assert!(kept, "the anonymous volume stays: {scratch:?}");
}

#[tokio::test]
#[ignore = "needs PODKIT_PRUNE_PODMAN_SOCKET, a Podman with a store of its own, and alpine in it"]
async fn a_prune_removes_what_was_previewed_and_is_still_unused() {
	outbound::install_ring_provider();
	let socket = std::env::var("PODKIT_PRUNE_PODMAN_SOCKET").expect("PODKIT_PRUNE_PODMAN_SOCKET");
	let podman = Podman::connect(&socket).unwrap();
	for name in [
		"orphan",
		"reused",
		"unasked",
		"podkit-db-1-data",
		"model-files-2",
	] {
		podman
			.docker()
			.create_volume(VolumeCreateRequest {
				name: Some(name.to_owned()),
				..Default::default()
			})
			.await
			.unwrap();
	}

	let preview = host::reclaimable(&podman, &[]).await.unwrap();
	let mut names: Vec<&str> = preview.volumes.iter().map(|v| v.name.as_str()).collect();
	names.sort_unstable();
	assert_eq!(names, ["orphan", "reused", "unasked"]);
	assert!(
		preview.volumes.iter().all(|v| v.size.is_some()),
		"{preview:?}"
	);
	let image = preview
		.images
		.first()
		.expect("the unused alpine")
		.id
		.clone();
	let kept = host::reclaimable(&podman, &[IMAGE.to_owned()])
		.await
		.unwrap();
	assert!(kept.images.iter().all(|i| i.id != image), "{kept:?}");

	// One of the previewed volumes comes into use before the confirmation.
	podman
		.docker()
		.create_container(
			Some(CreateContainerOptions {
				name: Some("holder".to_owned()),
				..Default::default()
			}),
			ContainerCreateBody {
				image: Some(IMAGE.to_owned()),
				host_config: Some(HostConfig {
					binds: Some(vec!["reused:/data".to_owned()]),
					..Default::default()
				}),
				..Default::default()
			},
		)
		.await
		.unwrap();
	let pruned = host::prune(
		&podman,
		&PruneRequest {
			keep_images: Vec::new(),
			images: vec![image.clone()],
			volumes: ["orphan", "reused", "podkit-db-1-data"]
				.map(str::to_owned)
				.to_vec(),
		},
	)
	.await
	.unwrap();

	let gone: Vec<&str> = pruned.volumes.iter().map(|v| v.name.as_str()).collect();
	assert_eq!(gone, ["orphan"]);
	// The holder uses the image now.
	assert_eq!(pruned.skipped, [&image, "reused", "podkit-db-1-data"]);
	for left in ["reused", "unasked", "podkit-db-1-data", "model-files-2"] {
		assert!(podman.docker().inspect_volume(left).await.is_ok(), "{left}");
	}

	podman.remove("holder").await.unwrap();
	let pruned = host::prune(
		&podman,
		&PruneRequest {
			images: vec![image.clone()],
			..Default::default()
		},
	)
	.await
	.unwrap();
	assert_eq!(pruned.images.len(), 1, "{pruned:?}");
	assert!(podman.inspect_image(IMAGE).await.unwrap().is_none());
}
