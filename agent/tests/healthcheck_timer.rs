//! A healthcheck run by podman's timer must pass for a container the agent creates.
//!
//! The timer runs under the systemd user manager, whose services start with a higher
//! `oom_score_adj` than a login shell. Podman's compat create writes `oomScoreAdj: 0` into
//! the container spec unless told otherwise, so the timer's exec had to lower the score and
//! crun failed with `write to /proc/self/oom_score_adj: permission denied`.
//!
//! The test only means something when the test process itself starts above 0, as a user
//! service does, so run it under systemd:
//!
//! ```text
//! cargo test -p agent --test healthcheck_timer --no-run
//! systemd-run --user --wait --pipe <test binary> --ignored
//! ```

mod common;

use agent::podman::{ContainerSpec, Podman, local_socket_path};

#[tokio::test]
#[ignore = "requires a live podman.sock and a systemd user manager"]
async fn timer_healthcheck_passes_for_an_agent_created_container() {
	let score: i64 = std::fs::read_to_string("/proc/self/oom_score_adj")
		.unwrap()
		.trim()
		.parse()
		.unwrap();
	assert!(
		score > 0,
		"oom_score_adj is {score}; run the test binary under `systemd-run --user --wait --pipe`"
	);

	let podman = Podman::connect(&local_socket_path()).expect("connect to podman.sock");
	let dir = tempfile::tempdir().unwrap();
	let context = common::dockerfile_tar(
		dir.path(),
		b"FROM docker.io/library/busybox:1.36\nCMD [\"sleep\", \"300\"]\n",
	);
	let tag = "podkit-agent-health-test:latest";
	common::build(&podman, tag, "Dockerfile", &context).await;

	let name = "podkit-agent-health-test";
	podman.remove(name).await.expect("clean slate");
	podman
		.create_container(ContainerSpec {
			name: name.to_string(),
			image: tag.to_string(),
			options: proto::ContainerOptions {
				healthcheck: Some(proto::Healthcheck {
					test: vec!["CMD-SHELL".into(), "true".into()],
					interval_ms: Some(2000),
					timeout_ms: Some(5000),
					retries: Some(2),
					start_period_ms: None,
				}),
				..Default::default()
			},
			..Default::default()
		})
		.await
		.expect("create container");
	podman.start(name).await.expect("start container");

	let mut status = String::new();
	for _ in 0..20 {
		tokio::time::sleep(std::time::Duration::from_secs(1)).await;
		let info = podman
			.inspect(name)
			.await
			.unwrap()
			.expect("container exists");
		status = info
			.state
			.and_then(|s| s.health)
			.and_then(|h| h.status)
			.map(|s| s.to_string())
			.unwrap_or_default();
		if status == "healthy" {
			break;
		}
	}
	podman.remove(name).await.expect("remove");
	assert_eq!(status, "healthy");
}
