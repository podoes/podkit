//! Sourced mounts against a real rootless Podman: what a container can read and write, and that
//! a folder below one another container can write to is refused.

use std::sync::Arc;

use agent::Ctx;
use agent::podman::Podman;
use agent::supervisor::Supervisor;
use proto::{DeploySpec, Event, Source, Strategy, VolumeMount, VolumeSource};
use tokio::sync::mpsc;

const IMAGE: &str = "docker.io/library/alpine:3.21";

fn mount(root: &std::path::Path, subpath: &str, path: &str, read_only: bool) -> VolumeMount {
	VolumeMount {
		name: "source:1".to_owned(),
		path: path.to_owned(),
		read_only,
		source: VolumeSource::HostPath {
			root: root.to_str().unwrap().to_owned(),
			subpath: subpath.to_owned(),
			relabel: false,
		},
	}
}

fn spec(service: &str, command: &str, volumes: &[VolumeMount]) -> DeploySpec {
	serde_json::from_value(serde_json::json!({
		"service": service,
		"instance_id": 1,
		"source": Source::Image { reference: IMAGE.to_owned(), pull: false, auth: None },
		"env": [],
		"command": ["sh", "-c", command],
		"container_port": null,
		"routing": null,
		"network_aliases": [],
		"volumes": volumes,
		"published_ports": [],
		"memory_bytes": null,
		"cpu_cores": null,
		"strategy": Strategy::Recreate,
		"ingress": { "http_port": 18080, "https_port": 18443, "acme_email": null },
	}))
	.unwrap()
}

async fn deploy(ctx: &Arc<Ctx>, spec: DeploySpec) -> Event {
	let (tx, mut rx) = mpsc::channel(64);
	let run = tokio::spawn(agent::deploy::run(ctx.clone(), spec, tx));
	let mut last = None;
	while let Some(event) = rx.recv().await {
		last = Some(event);
	}
	run.await.unwrap();
	last.expect("a deploy ends with an event")
}

#[tokio::test]
#[ignore = "needs PODKIT_LIVE_PODMAN_SOCKET and the alpine image"]
async fn a_rootless_container_mounts_a_host_path_and_a_read_only_library() {
	outbound::install_ring_provider();
	let socket = std::env::var("PODKIT_LIVE_PODMAN_SOCKET").expect("PODKIT_LIVE_PODMAN_SOCKET");
	let data = tempfile::tempdir().unwrap();
	let storage = tempfile::tempdir().unwrap();
	let root = storage.path().canonicalize().unwrap();
	std::fs::create_dir(root.join("media")).unwrap();
	std::fs::write(root.join("media/film"), "frames").unwrap();
	let podman = Podman::connect(&socket).expect("connect to podman.sock");
	let ctx = Arc::new(Ctx {
		docker: podman.docker().clone(),
		data_dir: data.path().to_path_buf(),
		podman_socket: socket,
		supervisor: Supervisor::start(podman.clone(), data.path()).await,
		http: reqwest::Client::new(),
	});
	let service = format!("vs-{}", std::process::id());
	let other = format!("vs2-{}", std::process::id());

	let command = "cat /media/film > /data/copy; touch /media/new || echo ro > /data/ro; \
		df -k /scratch | tail -1 > /data/df; sleep 30";
	let mut tmpfs = mount(&root, "", "/scratch", false);
	tmpfs.source = VolumeSource::Tmpfs { size_mb: 8 };
	let first = deploy(
		&ctx,
		spec(
			&service,
			command,
			&[
				mount(&root, "team-1/web", "/data", false),
				mount(&root.join("media"), "", "/media", true),
				tmpfs,
			],
		),
	)
	.await;
	let nested = deploy(
		&ctx,
		spec(
			&other,
			"sleep 30",
			&[mount(&root, "team-1/web/sub", "/data", false)],
		),
	)
	.await;
	let others = podman.service_containers(&other).await.unwrap().len();
	for c in podman.service_containers(&service).await.unwrap() {
		let name = agent::podman::summary_name(&c).unwrap();
		podman.remove(name).await.unwrap();
	}

	assert!(matches!(first, Event::Deployed { .. }), "{first:?}");
	let web = root.join("team-1/web");
	assert_eq!(std::fs::read_to_string(web.join("copy")).unwrap(), "frames");
	assert_eq!(std::fs::read_to_string(web.join("ro")).unwrap(), "ro\n");
	assert!(!root.join("media/new").exists());
	let df = std::fs::read_to_string(web.join("df")).unwrap();
	assert!(df.contains("8192"), "{df}");
	assert!(
		matches!(&nested, Event::Failed { message } if message.contains("overlaps")),
		"{nested:?}"
	);
	assert_eq!(others, 0);
}
