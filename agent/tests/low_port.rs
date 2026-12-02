//! A container the agent creates can bind port 80 as a non-root user.
//!
//! Rootless podman keeps `net.ipv4.ip_unprivileged_port_start` at the host's 1024, so an
//! image built for Docker (which lowers it to 0) fails with `Permission denied` when its
//! server, running as a non-root user, binds port 80 or 443. The agent lowers it for every
//! container it creates unless the spec sets it.
//!
//! Run with `cargo test -p agent --test low_port -- --ignored`.

mod common;

use std::time::Duration;

use agent::podman::{ContainerSpec, Podman, local_socket_path};

const NAME: &str = "podkit-agent-low-port-test";
const TAG: &str = "podkit-agent-low-port-test:latest";

/// Whether a container made from the test image with `options` is still running a few
/// seconds after it starts.
async fn still_running(podman: &Podman, options: proto::ContainerOptions) -> bool {
	podman.remove(NAME).await.expect("clean slate");
	podman
		.create_container(ContainerSpec {
			name: NAME.to_string(),
			image: TAG.to_string(),
			options,
			..Default::default()
		})
		.await
		.expect("create container");
	podman.start(NAME).await.expect("start container");
	tokio::time::sleep(Duration::from_secs(3)).await;
	let running = podman
		.inspect(NAME)
		.await
		.unwrap()
		.and_then(|info| info.state)
		.and_then(|state| state.running)
		.unwrap_or(false);
	podman.remove(NAME).await.expect("remove");
	running
}

#[tokio::test]
#[ignore = "requires a live podman.sock"]
async fn a_non_root_container_can_bind_port_80() {
	let podman = Podman::connect(&local_socket_path()).expect("connect to podman.sock");
	let dir = tempfile::tempdir().unwrap();
	let context = common::dockerfile_tar(
		dir.path(),
		b"FROM docker.io/library/busybox:1.36\nUSER 65534\nCMD [\"httpd\", \"-f\", \"-p\", \"80\", \"-h\", \"/tmp\"]\n",
	);
	common::build(&podman, TAG, "Dockerfile", &context).await;

	assert!(
		still_running(&podman, proto::ContainerOptions::default()).await,
		"the server binds port 80 by default"
	);

	let pinned = proto::ContainerOptions {
		sysctls: vec![("net.ipv4.ip_unprivileged_port_start".into(), "1024".into())],
		..Default::default()
	};
	assert!(
		!still_running(&podman, pinned).await,
		"a spec that sets the floor itself is respected, and httpd cannot bind"
	);
}
