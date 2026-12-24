//! The pre-deploy command against a real rootless Podman: what a failing, slow or cancelled
//! command leaves behind.

use std::sync::Arc;
use std::time::Duration;

use agent::Ctx;
use agent::podman::Podman;
use agent::supervisor::Supervisor;
use proto::{DeploySpec, Event, Phase, PreDeploy, Source, Strategy};
use tokio::sync::mpsc;

const IMAGE: &str = "docker.io/library/alpine:3.21";

fn spec(service: &str, instance_id: i64, command: &str, timeout_secs: u32) -> DeploySpec {
	let mut spec: DeploySpec = serde_json::from_value(serde_json::json!({
		"service": service,
		"instance_id": instance_id,
		"source": Source::Image { reference: IMAGE.to_owned(), pull: false, auth: None },
		"env": [["GREETING", "hello from the app"]],
		"command": ["sleep", "60"],
		"container_port": null,
		"routing": null,
		"network_aliases": [],
		"volumes": [],
		"published_ports": [],
		"memory_bytes": null,
		"cpu_cores": null,
		"strategy": Strategy::Recreate,
		"ingress": { "http_port": 18080, "https_port": 18443, "acme_email": null },
	}))
	.unwrap();
	spec.predeploy = Some(PreDeploy {
		command: command.to_owned(),
		timeout_secs,
	});
	spec
}

async fn deploy(ctx: &Arc<Ctx>, spec: DeploySpec) -> Vec<Event> {
	let (tx, mut rx) = mpsc::channel(64);
	let run = tokio::spawn(agent::deploy::run(ctx.clone(), spec, tx));
	let mut events = Vec::new();
	while let Some(event) = rx.recv().await {
		events.push(event);
	}
	run.await.unwrap();
	events
}

fn lines(events: &[Event]) -> Vec<&str> {
	events
		.iter()
		.filter_map(|e| match e {
			Event::Log { line, .. } => Some(line.as_str()),
			_ => None,
		})
		.collect()
}

fn phases(events: &[Event]) -> Vec<Phase> {
	events
		.iter()
		.filter_map(|e| match e {
			Event::Phase { phase } => Some(*phase),
			_ => None,
		})
		.collect()
}

/// Names of the service's containers and of its pre-deploy container, whatever their state.
async fn containers(podman: &Podman, service: &str) -> Vec<String> {
	let mut names: Vec<String> = podman
		.list("")
		.await
		.unwrap()
		.iter()
		.filter_map(agent::podman::summary_name)
		.filter(|n| n.contains(service))
		.map(str::to_owned)
		.collect();
	names.sort();
	names
}

async fn setup() -> (Arc<Ctx>, Podman, tempfile::TempDir) {
	outbound::install_ring_provider();
	let socket = std::env::var("PODKIT_LIVE_PODMAN_SOCKET").expect("PODKIT_LIVE_PODMAN_SOCKET");
	let data = tempfile::tempdir().unwrap();
	let podman = Podman::connect(&socket).expect("connect to podman.sock");
	let ctx = Arc::new(Ctx {
		docker: podman.docker().clone(),
		data_dir: data.path().to_path_buf(),
		podman_socket: socket,
		supervisor: Supervisor::start(podman.clone(), data.path()).await,
		http: reqwest::Client::new(),
	});
	(ctx, podman, data)
}

async fn remove_all(podman: &Podman, service: &str) {
	for name in containers(podman, service).await {
		// Podman can fail to drop the last name of a network it is tearing down; the container
		// goes all the same, and nothing is asserted on this clean-up.
		let _ = podman.remove(&name).await;
	}
}

#[tokio::test]
#[ignore = "needs PODKIT_LIVE_PODMAN_SOCKET and the alpine image"]
async fn a_passing_command_starts_the_release_and_a_failing_one_leaves_it_running() {
	let (ctx, podman, _data) = setup().await;
	let service = format!("pd-{}", std::process::id());

	let passed = deploy(&ctx, spec(&service, 1, "echo \"migrating: $GREETING\"", 30)).await;
	let running = containers(&podman, &service).await;
	let failed = deploy(&ctx, spec(&service, 2, "echo broken schema; exit 3", 30)).await;
	let after_failure = containers(&podman, &service).await;
	let old = podman
		.inspect(&format!("podkit-{service}-1"))
		.await
		.unwrap();
	let slow = deploy(&ctx, spec(&service, 3, "echo waiting; sleep 30", 1)).await;
	let after_timeout = containers(&podman, &service).await;
	remove_all(&podman, &service).await;

	assert!(
		matches!(passed.last(), Some(Event::Deployed { .. })),
		"{passed:?}"
	);
	assert_eq!(phases(&passed)[..2], [Phase::PreDeploy, Phase::Starting]);
	assert!(lines(&passed).contains(&"migrating: hello from the app"));
	assert_eq!(running, [format!("podkit-{service}-1")]);

	let Some(Event::Failed { message }) = failed.last() else {
		panic!("{failed:?}")
	};
	assert_eq!(
		message,
		"the pre-deploy command failed with exit code 3\nbroken schema"
	);
	assert_eq!(phases(&failed), [Phase::PreDeploy]);
	assert_eq!(after_failure, running);
	assert_eq!(
		old.and_then(|i| i.state).and_then(|s| s.running),
		Some(true)
	);

	let Some(Event::Failed { message }) = slow.last() else {
		panic!("{slow:?}")
	};
	assert_eq!(
		message,
		"the pre-deploy command ran longer than 1s and was killed\nwaiting"
	);
	assert_eq!(after_timeout, running);
}

#[tokio::test]
#[ignore = "needs PODKIT_LIVE_PODMAN_SOCKET and the alpine image"]
async fn a_cancelled_or_abandoned_command_leaves_no_container() {
	let (ctx, podman, _data) = setup().await;
	let service = format!("pdc-{}", std::process::id());

	// Cancellation is dropping the future, as the route does when the client goes away.
	let (tx, mut rx) = mpsc::channel(64);
	let run = tokio::spawn(agent::deploy::run(
		ctx.clone(),
		spec(&service, 1, "echo started; sleep 60", 60),
		tx,
	));
	while let Some(event) = rx.recv().await {
		if matches!(&event, Event::Log { line, .. } if line == "started") {
			break;
		}
	}
	let during = containers(&podman, &service).await;
	run.abort();
	let _ = run.await;
	let mut after_cancel = containers(&podman, &service).await;
	for _ in 0..100 {
		if after_cancel.is_empty() {
			break;
		}
		tokio::time::sleep(Duration::from_millis(100)).await;
		after_cancel = containers(&podman, &service).await;
	}

	// What an agent that died mid-run leaves: the start-up sweep removes it by its label.
	podman
		.docker()
		.create_container(
			Some(bollard::query_parameters::CreateContainerOptions {
				name: Some(format!("podkit-predeploy-{service}")),
				..Default::default()
			}),
			bollard::models::ContainerCreateBody {
				image: Some(IMAGE.to_owned()),
				labels: Some([("podkit.predeploy".to_owned(), service.clone())].into()),
				..Default::default()
			},
		)
		.await
		.unwrap();
	agent::predeploy::sweep(&podman).await;
	let after_sweep = containers(&podman, &service).await;
	remove_all(&podman, &service).await;

	assert_eq!(during, [format!("podkit-predeploy-{service}")]);
	assert_eq!(after_cancel, Vec::<String>::new());
	assert_eq!(after_sweep, Vec::<String>::new());
}
