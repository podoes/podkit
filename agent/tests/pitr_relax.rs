//! A restore to a time drops its recovery target only when the server's log says why it stopped,
//! and the deploy that saw it stop has already removed the container.

use std::sync::Arc;

use agent::Ctx;
use agent::podman::Podman;
use agent::supervisor::Supervisor;
use proto::{DeploySpec, Event, PitrRelaxRequest, Source, Strategy, VolumeMount};
use tokio::sync::mpsc;

const IMAGE: &str = "docker.io/library/postgres:17-alpine";
const DATA: &str = "/var/lib/postgresql/data";

async fn events(mut rx: mpsc::Receiver<Event>) -> Vec<Event> {
	let mut all = Vec::new();
	while let Some(event) = rx.recv().await {
		all.push(event);
	}
	all
}

#[allow(clippy::too_many_lines, reason = "one spec written out, then one flow")]
#[tokio::test]
#[ignore = "needs PODKIT_LIVE_PODMAN_SOCKET and the network"]
async fn pitr_relax_confirms_the_reason_after_the_failed_container_is_gone() {
	outbound::install_ring_provider();
	let socket = std::env::var("PODKIT_LIVE_PODMAN_SOCKET").expect("PODKIT_LIVE_PODMAN_SOCKET");
	let dir = tempfile::tempdir().unwrap();
	let podman = Podman::connect(&socket).expect("connect to podman.sock");
	let ctx = Arc::new(Ctx {
		docker: podman.docker().clone(),
		data_dir: dir.path().to_path_buf(),
		podman_socket: socket,
		supervisor: Supervisor::start(podman.clone(), dir.path()).await,
		http: reqwest::Client::new(),
	});
	let service = format!("db-{}", std::process::id());
	let volume = format!("podkit-{service}-data");
	let spec = DeploySpec {
		service: service.clone(),
		instance_id: 1,
		source: Source::Image {
			reference: IMAGE.to_owned(),
			pull: true,
			auth: None,
		},
		env: vec![],
		command: Some(vec![
			"sh".to_owned(),
			"-c".to_owned(),
			format!(
				"touch {DATA}/postgresql.auto.conf; echo 'FATAL:  recovery ended before configured recovery target was reached' >&2; exit 1"
			),
		]),
		container_port: None,
		routing: None,
		network_aliases: vec![],
		volumes: vec![VolumeMount {
			name: volume.clone(),
			path: DATA.to_owned(),
			read_only: false,
			source: proto::VolumeSource::default(),
		}],
		published_ports: vec![],
		memory_bytes: None,
		cpu_cores: None,
		strategy: Strategy::Recreate,
		ingress: proto::Ingress {
			http_port: 18_080,
			https_port: 18_443,
			acme_email: None,
			proxy: proto::Proxy::default(),
			acme_directory: None,
			acme_ca_file: None,
			dns: Vec::new(),
			private: None,
		},
		gpus: None,
		entrypoint: None,
		shm_bytes: None,
		stop_timeout_s: None,
		networks: Vec::new(),
		options: proto::ContainerOptions::default(),
		attach: Vec::new(),
		health: None,
		replicas: None,
		auto_update: false,
		sleep: None,
		canary: None,
		egress: None,
		predeploy: None,
		ready: None,
	};

	let (tx, rx) = mpsc::channel(64);
	let ((), deployed) = tokio::join!(agent::deploy::run(Arc::clone(&ctx), spec, tx), events(rx));
	assert!(
		matches!(deployed.last(), Some(Event::Failed { .. })),
		"the server exits, so its deploy fails: {deployed:?}"
	);
	assert!(
		podman
			.list(&format!("podkit-{service}-"))
			.await
			.unwrap()
			.is_empty(),
		"the failed container is gone before relax runs"
	);

	let (tx, rx) = mpsc::channel(64);
	let relax = PitrRelaxRequest {
		service,
		image: IMAGE.to_owned(),
		data_volume: volume.clone(),
		data_path: DATA.to_owned(),
		wal_volume: None,
		wal: Vec::new(),
	};
	let ((), relaxed) = tokio::join!(agent::pitr::relax(ctx, relax, tx), events(rx));
	let _ = podman
		.docker()
		.remove_volume(
			&volume,
			None::<bollard::query_parameters::RemoveVolumeOptions>,
		)
		.await;
	assert!(
		matches!(relaxed.last(), Some(Event::Done)),
		"relax reads why the removed server stopped: {relaxed:?}"
	);
}
