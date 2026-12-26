//! The visitor's address through the forwarder's socket, with a real Traefik and Podman.
//!
//! Run explicitly: `cargo test -p agent --test forwarder -- --ignored`.

mod common;

use std::path::Path;
use std::time::Duration;

use agent::forwarder;
use agent::ingress::{self, NETWORK, TRAEFIK_CONTAINER_NAME};
use agent::podman::{ContainerSpec, Podman, local_socket_path};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const PORT: u16 = 18180;
const APP: &str = "podkit-forwarder-test-1";
const WHOAMI: &str = "docker.io/traefik/whoami:v1.10";
const HOST: &str = "forwarder-test.127-0-0-1.sslip.io";
const VISITOR: &str = "203.0.113.7";

fn request() -> String {
	format!(
		"PROXY TCP4 {VISITOR} 198.51.100.1 5000 80\r\nGET / HTTP/1.1\r\nHost: {HOST}\r\nConnection: close\r\n\r\n"
	)
}

fn told(answer: &str) -> Option<&str> {
	answer
		.lines()
		.find_map(|l| l.strip_prefix("X-Forwarded-For: "))
		.map(str::trim)
}

async fn through_the_socket(dir: &Path) -> std::io::Result<String> {
	let mut stream = tokio::net::UnixStream::connect(dir.join("http.sock")).await?;
	stream.write_all(request().as_bytes()).await?;
	let mut answer = String::new();
	stream.read_to_string(&mut answer).await?;
	Ok(answer)
}

/// The application is told the address the forwarder names. The same words from a container, sent
/// straight to Traefik, name nobody.
#[tokio::test]
#[ignore = "requires a live podman.sock and binds a local test port"]
async fn only_the_forwarder_names_the_visitor() {
	outbound::install_ring_provider();
	let podman = Podman::connect(&local_socket_path()).expect("connect to podman.sock");
	let data = tempfile::tempdir().unwrap();
	let dir = forwarder::dir(data.path());
	std::fs::create_dir(&dir).unwrap();
	for name in [forwarder::CONTAINER, TRAEFIK_CONTAINER_NAME, APP] {
		podman.remove(name).await.unwrap();
	}

	let config = proto::Ingress {
		http_port: PORT,
		https_port: PORT + 1,
		acme_email: None,
		proxy: proto::Proxy::Traefik,
		acme_directory: None,
		acme_ca_file: None,
		dns: Vec::new(),
		private: None,
	};
	Box::pin(ingress::ensure_traefik(
		&podman,
		&config,
		&local_socket_path(),
		data.path(),
	))
	.await
	.expect("ensure_traefik");
	let ip = forwarder::address(&podman, data.path())
		.await
		.unwrap()
		.expect("the directory turns the forwarder on");
	let agent = Path::new(env!("CARGO_BIN_EXE_podkit-agent"));
	let spec = forwarder::container_spec(agent, "test", &dir, ip);
	for image in [WHOAMI, &spec.image] {
		common::podman_cli(&["pull", "-q", image]);
	}
	podman
		.create_container(ContainerSpec {
			name: APP.to_owned(),
			image: WHOAMI.to_owned(),
			network: NETWORK.to_owned(),
			labels: common::routed_labels("forwarder-test", &[HOST.to_owned()], 80),
			..Default::default()
		})
		.await
		.unwrap();
	podman.start(APP).await.unwrap();
	podman.create_container(spec).await.unwrap();
	podman.start(forwarder::CONTAINER).await.unwrap();

	let mut answer = String::new();
	for _ in 0..40 {
		tokio::time::sleep(Duration::from_millis(500)).await;
		answer = through_the_socket(&dir).await.unwrap_or_default();
		if told(&answer).is_some() {
			break;
		}
	}
	assert_eq!(told(&answer), Some(VISITOR), "{answer}");

	let forged = common::podman_cli(&[
		"run",
		"--rm",
		"--network",
		NETWORK,
		"docker.io/library/busybox:1.37",
		"sh",
		"-c",
		&format!(
			"(printf '%s' '{}'; sleep 2) | nc -w 3 {TRAEFIK_CONTAINER_NAME} 80",
			request()
		),
	]);
	assert!(
		told(&forged).is_some_and(|ip| ip != VISITOR),
		"a container named the visitor: {forged}"
	);

	for name in [forwarder::CONTAINER, TRAEFIK_CONTAINER_NAME, APP] {
		podman.remove(name).await.unwrap();
	}
}
