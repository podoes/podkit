//! Runtime classes against a real rootless Podman.
//!
//! It uses the user's Podman unless `PODKIT_TEST_PODMAN_SOCKET` names another API socket (one
//! started with `CONTAINERS_CONF_OVERRIDE` to add a runtime, say), needs the alpine image or the
//! network for it, and removes every container, network and volume it makes.
//! `PODKIT_TEST_RUNTIME` picks the class the hardened container runs in (`crun` by default).
//!
//! Run with `cargo test -p agent --test runtimes -- --ignored --nocapture`.

use std::path::Path;

use agent::podman::{self, ContainerSpec, Podman};
use agent::runtimes::{self, ClassSpec};
use futures_util::StreamExt as _;

const IMAGE: &str = "docker.io/library/alpine:3.20";
const MEMORY: i64 = 128 << 20;
const PIDS: i64 = 64;

fn connect() -> Podman {
	outbound::install_ring_provider();
	let socket =
		std::env::var("PODKIT_TEST_PODMAN_SOCKET").unwrap_or_else(|_| podman::local_socket_path());
	Podman::connect(&socket).expect("podman socket")
}

fn class() -> String {
	std::env::var("PODKIT_TEST_RUNTIME").unwrap_or_else(|_| "crun".to_owned())
}

async fn ensure_image(podman: &Podman) {
	if podman.inspect_image(IMAGE).await.unwrap().is_none() {
		let mut pull = std::pin::pin!(podman.pull_image(IMAGE));
		while let Some(item) = pull.next().await {
			item.expect("pull");
		}
	}
}

fn sleeper(name: &str, class: &str) -> ClassSpec {
	ClassSpec {
		container: ContainerSpec {
			name: name.to_owned(),
			image: IMAGE.to_owned(),
			command: Some(vec!["sleep".to_owned(), "600".to_owned()]),
			stop_timeout_s: Some(0),
			..Default::default()
		},
		runtime: class.to_owned(),
		..Default::default()
	}
}

async fn sh(podman: &Podman, name: &str, script: &str) -> (i64, String) {
	let (code, out) = podman
		.exec_output(name, &["sh", "-c", script])
		.await
		.expect("exec");
	(code, out.trim().to_owned())
}

#[tokio::test]
#[ignore = "needs a rootless Podman"]
async fn runtimes_live_probe_lists_what_starts_and_leaves_nothing() {
	let podman = connect();
	// The probe image is empty, so an agent linked to the host's glibc cannot run in it.
	let agent = std::env::var("PODKIT_LIVE_STATIC_AGENT")
		.unwrap_or_else(|_| env!("CARGO_BIN_EXE_podkit-agent").to_owned());
	runtimes::probe(&podman, Path::new(&agent)).await;

	let started = runtimes::started();
	println!("started classes: {started:?}");
	assert!(started.contains(&"crun".to_owned()), "{started:?}");
	for class in &started {
		assert!(["crun", "runc", "runsc"].contains(&class.as_str()));
		let installed = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
			.any(|dir| dir.join(class).exists());
		assert!(installed || class != "runsc", "{class} is not on this host");
	}
	for class in ["crun", "runc", "runsc"] {
		let name = format!("podkit-runtime-probe-{class}");
		assert!(podman.inspect(&name).await.unwrap().is_none(), "{name}");
	}
	assert!(
		podman
			.inspect_image("localhost/podkit-runtime-probe")
			.await
			.unwrap()
			.is_none()
	);
}

#[tokio::test]
#[ignore = "needs a rootless Podman"]
async fn runtimes_live_a_class_the_host_lacks_is_named_and_nothing_is_created() {
	let podman = connect();
	ensure_image(&podman).await;
	let name = "podkit-rt-bogus";

	let err = podman
		.create_in_class(sleeper(name, "no-such-runtime"))
		.await
		.unwrap_err();

	assert!(err.to_string().contains("no-such-runtime"), "{err}");
	assert!(podman.inspect(name).await.unwrap().is_none());
}

#[tokio::test]
#[ignore = "needs a rootless Podman"]
async fn runtimes_live_a_hardened_container_has_its_limits_exec_and_files() {
	let podman = connect();
	ensure_image(&podman).await;
	let name = "podkit-rt-hard";
	podman.remove(name).await.unwrap();
	let mut spec = sleeper(name, &class());
	spec.container.no_network = true;
	spec.container.memory_bytes = Some(MEMORY);
	spec.container.cpu_cores = Some(0.5);
	spec.container.tmpfs = vec![("/scratch".to_owned(), 8)];
	spec.container.options.user = Some("65534:65534".to_owned());
	spec.container.options.cap_drop = vec!["ALL".to_owned()];
	// Orphans of the fork test are reaped, or their zombies would keep the limit reached.
	spec.container.options.init = true;
	spec.no_new_privileges = true;
	spec.pids_limit = Some(PIDS);
	spec.no_swap = true;

	podman.create_in_class(spec).await.expect("create");
	let outcome = std::panic::AssertUnwindSafe(hardened(&podman, name));
	let outcome = futures_util::FutureExt::catch_unwind(outcome).await;
	podman.remove(name).await.unwrap();
	if let Err(panic) = outcome {
		std::panic::resume_unwind(panic);
	}
}

async fn hardened(podman: &Podman, name: &str) {
	podman.start(name).await.expect("start");

	// exec, as the non-root user, without capabilities or a way to gain them.
	assert_eq!(sh(podman, name, "id -u").await, (0, "65534".to_owned()));
	let status = sh(podman, name, "cat /proc/self/status").await.1;
	let field = |key: &str| {
		status
			.lines()
			.find_map(|l| l.strip_prefix(key))
			.map_or_else(|| panic!("no {key} in {status}"), str::trim)
			.to_owned()
	};
	assert_eq!(field("CapEff:"), "0000000000000000");
	assert_eq!(field("CapBnd:"), "0000000000000000");
	assert_eq!(field("NoNewPrivs:"), "1");

	// network none: loopback only.
	assert_eq!(
		sh(podman, name, "ls /sys/class/net").await,
		(0, "lo".to_owned())
	);
	assert_ne!(sh(podman, name, "nc -w2 -z 1.1.1.1 443").await.0, 0);

	// tmpfs and a file in and out.
	assert_eq!(
		sh(
			podman,
			name,
			"grep -c ' /scratch tmpfs .*size=8192k' /proc/mounts"
		)
		.await,
		(0, "1".to_owned())
	);
	let mut archive = tar::Builder::new(Vec::new());
	let mut header = tar::Header::new_gnu();
	header.set_size(5);
	header.set_mode(0o644);
	archive
		.append_data(&mut header, "in.txt", &b"hello"[..])
		.unwrap();
	podman
		.docker()
		.upload_to_container(
			name,
			Some(bollard::query_parameters::UploadToContainerOptions {
				path: "/tmp".to_owned(),
				..Default::default()
			}),
			bollard::body_full(archive.into_inner().unwrap().into()),
		)
		.await
		.expect("upload");
	assert_eq!(
		sh(podman, name, "cat /tmp/in.txt").await,
		(0, "hello".to_owned())
	);
	let mut out = Vec::new();
	let mut download = std::pin::pin!(podman.docker().download_from_container(
		name,
		Some(bollard::query_parameters::DownloadFromContainerOptions {
			path: "/tmp/in.txt".to_owned(),
		}),
	));
	while let Some(chunk) = download.next().await {
		out.extend_from_slice(&chunk.expect("download"));
	}
	assert!(out.windows(5).any(|w| w == b"hello"));

	// The limits as the kernel holds them.
	let cgroup = sh(
		podman,
		name,
		"cd /sys/fs/cgroup && cat memory.max memory.swap.max pids.max cpu.max",
	)
	.await
	.1;
	assert_eq!(cgroup, format!("{MEMORY}\n0\n{PIDS}\n50000 100000"));

	// The process limit holds. The shell dies when it cannot fork, so the kernel's count of
	// refused forks is read once the sleepers are gone.
	sh(
		podman,
		name,
		"for i in $(seq 1 200); do sleep 2 & done 2>/dev/null",
	)
	.await;
	tokio::time::sleep(std::time::Duration::from_secs(3)).await;
	let events = sh(podman, name, "cat /sys/fs/cgroup/pids.events").await.1;
	let refused: u64 = events
		.strip_prefix("max ")
		.and_then(|n| n.lines().next())
		.and_then(|n| n.parse().ok())
		.unwrap_or_else(|| panic!("{events:?}"));
	assert!(refused > 0, "no fork was refused");
}

/// An image with a health check of its own, built with the `podman` command and removed with
/// the containers.
#[tokio::test]
#[ignore = "needs a rootless Podman and the podman command"]
async fn runtimes_live_no_health_check_of_the_image_runs() {
	let podman = connect();
	ensure_image(&podman).await;
	let image = format!("localhost/podkit-live-health-{}", std::process::id());
	let dir = tempfile::tempdir().unwrap();
	std::fs::write(
		dir.path().join("Containerfile"),
		format!("FROM {IMAGE}\nHEALTHCHECK --interval=1s CMD true\n"),
	)
	.unwrap();
	let cli = |args: &[&str]| {
		std::process::Command::new("podman")
			.args(args)
			.output()
			.expect("podman runs")
	};
	let built = cli(&[
		"build",
		"--format",
		"docker",
		"-t",
		&image,
		&dir.path().display().to_string(),
	]);
	assert!(
		built.status.success(),
		"{}",
		String::from_utf8_lossy(&built.stderr)
	);

	let pid = std::process::id();
	let (classed, plain) = (
		format!("podkit-health-class-{pid}"),
		format!("podkit-health-plain-{pid}"),
	);
	let mut spec = sleeper(&classed, &class());
	spec.container.image.clone_from(&image);
	let mut ordinary = spec.container.clone();
	ordinary.name.clone_from(&plain);
	podman.create_in_class(spec).await.unwrap();
	podman.create_container(ordinary).await.unwrap();
	for name in [&classed, &plain] {
		podman.start(name).await.unwrap();
	}
	// Shorter than the 5 seconds after which an idle, socket-activated Podman API closes.
	tokio::time::sleep(std::time::Duration::from_secs(3)).await;
	let mut ran = Vec::new();
	for name in [&classed, &plain] {
		let log = podman
			.inspect(name)
			.await
			.unwrap()
			.and_then(|c| c.state)
			.and_then(|s| s.health)
			.and_then(|h| h.log)
			.unwrap_or_default();
		ran.push(!log.is_empty());
		podman.remove(name).await.unwrap();
	}
	cli(&["rmi", &image]);
	assert_eq!(
		ran,
		[false, true],
		"the ordinary one shows checks do run here"
	);
}

/// Memory: a process that outgrows the limit is killed.
#[tokio::test]
#[ignore = "needs a rootless Podman"]
async fn runtimes_live_outgrowing_the_memory_limit_is_killed() {
	let podman = connect();
	ensure_image(&podman).await;
	let name = "podkit-rt-oom";
	podman.remove(name).await.unwrap();
	let mut spec = sleeper(name, &class());
	spec.container.command = Some(vec!["tail".to_owned(), "/dev/zero".to_owned()]);
	spec.container.memory_bytes = Some(32 << 20);
	spec.no_swap = true;

	podman.create_in_class(spec).await.expect("create");
	podman.start(name).await.expect("start");
	let mut wait = podman.docker().wait_container(
		name,
		None::<bollard::query_parameters::WaitContainerOptions>,
	);
	let exit = tokio::time::timeout(std::time::Duration::from_secs(60), wait.next()).await;
	let state = podman.inspect(name).await.unwrap().unwrap().state.unwrap();
	podman.remove(name).await.unwrap();

	assert!(exit.is_ok(), "still running");
	assert_eq!(state.exit_code, Some(137), "{state:?}");
}

/// Networks, aliases and named volumes of the libpod body are the ones the compatible create
/// makes.
#[tokio::test]
#[ignore = "needs a rootless Podman"]
async fn runtimes_live_networks_and_volumes_are_those_of_the_spec() {
	let podman = connect();
	ensure_image(&podman).await;
	let (network, other, volume) = ("podkit-rt-net", "podkit-rt-net2", "podkit-rt-vol");
	let names = ["podkit-rt-server", "podkit-rt-client"];
	for name in names {
		podman.remove(name).await.unwrap();
	}
	podman.create_network(network, false).await.unwrap();
	podman.create_network(other, false).await.unwrap();
	podman.ensure_volume(volume).await.unwrap();

	let mut server = sleeper(names[0], &class());
	server.container.network = network.to_owned();
	server.container.aliases = vec!["peer".to_owned()];
	server.container.extra_networks = vec![(other.to_owned(), Vec::new())];
	server.container.binds = vec![format!("{volume}:/data")];
	server.container.labels = vec![("podkit.test".to_owned(), "runtimes".to_owned())];
	podman.create_in_class(server).await.expect("create");
	podman.start(names[0]).await.expect("start");
	let mut client = sleeper(names[1], &class());
	client.container.network = network.to_owned();
	podman.create_in_class(client).await.expect("create");
	podman.start(names[1]).await.expect("start");

	let written = sh(&podman, names[0], "echo kept > /data/f && cat /data/f").await;
	// The name server learns a new alias a moment after the start.
	let reached = sh(
		&podman,
		names[1],
		"for i in 1 2 3 4 5; do ping -c1 -W3 peer >/dev/null && exit 0; sleep 1; done; exit 1",
	)
	.await
	.0;
	let info = podman.inspect(names[0]).await.unwrap().unwrap();
	for name in names {
		podman.remove(name).await.unwrap();
	}
	podman.remove_network(network).await.unwrap();
	podman.remove_network(other).await.unwrap();
	podman.remove_volume(volume).await.unwrap();

	assert_eq!(written, (0, "kept".to_owned()));
	assert_eq!(reached, 0, "the alias resolves and answers");
	let mut joined: Vec<String> = info
		.network_settings
		.and_then(|n| n.networks)
		.unwrap()
		.into_keys()
		.collect();
	joined.sort();
	assert_eq!(joined, [network, other]);
	assert_eq!(
		info.config.and_then(|c| c.labels).unwrap()["podkit.test"],
		"runtimes"
	);
}
