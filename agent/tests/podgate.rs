//! Proves podgate as the ingress proxy: the provider reads the same `traefik.*` labels
//! Traefik reads, podgate routes to the app over the shared `podkit` network, its metrics
//! reach the agent's scrape, and the agent switches between the two proxies.
//!
//! Needs the image `agent::podgate::PODGATE_IMAGE` under that name (podoes/podgate#14 has
//! not published it). Binds local test ports.
//!
//! Run explicitly: `cargo test -p agent --test podgate -- --ignored --test-threads=1`.

mod common;

use agent::ingress::{self, TRAEFIK_CONTAINER_NAME};
use agent::podgate::{self, PODGATE_CONTAINER_NAME, PROVIDER_CONTAINER_NAME};
use agent::podman::{ContainerSpec, Podman, local_socket_path};
use agent::prometheus;
use agent::supervisor::Supervisor;
use proto::{Ingress, Proxy};

const TEST_INGRESS_PORT: u16 = 18180;
const APP: &str = "podkit-app-9001-1";
const ENV_NETWORK: &str = "podkit-env-9001";
const STACK_NETWORK: &str = "podkit-stack-9001";

/// The tests share the proxy containers and their host ports, so they must not run concurrently.
static PROXY: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn connect() -> Podman {
	// reqwest is built with `rustls-no-provider`.
	let _ = rustls::crypto::ring::default_provider().install_default();
	Podman::connect(&local_socket_path()).expect("connect to podman.sock")
}

fn ingress(port: u16, proxy: Proxy) -> Ingress {
	Ingress {
		http_port: port,
		https_port: port + 1,
		acme_email: None,
		proxy,
	}
}

async fn get_body(port: u16, host: &str) -> Option<String> {
	let client = reqwest::Client::new();
	for _ in 0..20 {
		tokio::time::sleep(std::time::Duration::from_millis(500)).await;
		let resp = client
			.get(format!("http://127.0.0.1:{port}/"))
			.header("Host", host)
			.send()
			.await;
		if let Ok(resp) = resp
			&& resp.status().is_success()
		{
			return Some(resp.text().await.unwrap());
		}
	}
	None
}

async fn start_app(podman: &Podman, marker: &str, host: &str) {
	start_app_on(podman, marker, host, ENV_NETWORK).await;
}

async fn start_app_on(podman: &Podman, marker: &str, host: &str, network: &str) {
	common::build_busybox_app(podman, "podkit-podgate-test:latest", marker).await;
	let mut labels = ingress::routing_labels("app-9001", &[host.to_string()], 8080);
	// podkit's shape: the app lives on its environment network, named by the label, and the
	// proxy joins that network once the app runs.
	labels.push((ingress::NETWORK_LABEL.to_string(), network.to_string()));
	podman.remove(APP).await.unwrap();
	podman.create_network(network, false).await.unwrap();
	podman
		.create_container(ContainerSpec {
			name: APP.to_string(),
			image: "podkit-podgate-test:latest".to_string(),
			network: network.to_string(),
			labels,
			..Default::default()
		})
		.await
		.expect("create app container");
	podman.start(APP).await.expect("start app container");
	ingress::sync_networks(podman)
		.await
		.expect("join the proxy to the app network");
}

async fn running(podman: &Podman, name: &str) -> bool {
	podman
		.inspect(name)
		.await
		.unwrap()
		.and_then(|i| i.state)
		.and_then(|s| s.running)
		.unwrap_or(false)
}

async fn clean(podman: &Podman) {
	for name in [
		TRAEFIK_CONTAINER_NAME,
		PODGATE_CONTAINER_NAME,
		PROVIDER_CONTAINER_NAME,
		APP,
	] {
		podman.remove(name).await.unwrap();
	}
	let _ = podman.remove_network(ENV_NETWORK).await;
	let _ = podman.remove_network(STACK_NETWORK).await;
}

#[tokio::test]
#[ignore = "requires a live podman.sock, the podgate image and a local test port"]
async fn podgate_routes_to_app_container_via_traefik_labels() {
	let _guard = PROXY.lock().await;
	let podman = connect();
	let data = tempfile::tempdir().unwrap();
	clean(&podman).await;

	let config = ingress(TEST_INGRESS_PORT, Proxy::Podgate);
	Box::pin(podgate::ensure(
		&podman,
		&config,
		&local_socket_path(),
		data.path(),
	))
	.await
	.expect("ensure podgate");

	let host = "pg-test.127-0-0-1.sslip.io";
	start_app(&podman, "hello-from-podgate-test", host).await;

	let body = get_body(TEST_INGRESS_PORT, host)
		.await
		.expect("podgate never routed to the app container in time");
	assert!(body.contains("hello-from-podgate-test"), "got: {body:?}");

	let resp = reqwest::Client::new()
		.get(format!("http://127.0.0.1:{TEST_INGRESS_PORT}/"))
		.header("Host", "unrelated.example.com")
		.send()
		.await
		.expect("request with unmatched Host");
	assert_ne!(resp.status().as_u16(), 200);

	let mut served = 0.0;
	let mut sent = 0.0;
	for _ in 0..20 {
		let stats = prometheus::scrape(&podman, data.path()).await;
		served = stats
			.iter()
			.find(|s| {
				s.resource
					.as_ref()
					.is_some_and(|r| r.kind == "application" && r.id == 9001)
			})
			.map_or(0.0, |s| s.r2xx);
		sent = stats
			.iter()
			.find(|s| {
				s.resource
					.as_ref()
					.is_some_and(|r| r.kind == "application" && r.id == 9001)
			})
			.map_or(0.0, |s| s.bytes_out);
		if served >= 1.0 && sent > 0.0 {
			break;
		}
		tokio::time::sleep(std::time::Duration::from_millis(500)).await;
	}
	assert!(served >= 1.0, "no 2xx counted for application 9001");
	assert!(sent > 0.0, "no response bytes counted for application 9001");

	clean(&podman).await;
}

#[tokio::test]
#[ignore = "requires a live podman.sock, the podgate image and a local test port"]
async fn switching_proxies_frees_the_ports() {
	let _guard = PROXY.lock().await;
	let podman = connect();
	let data = tempfile::tempdir().unwrap();
	let port = TEST_INGRESS_PORT + 10;
	let socket = local_socket_path();
	clean(&podman).await;
	let supervisor = Supervisor::start(podman.clone(), data.path()).await;

	let host = "pg-switch.127-0-0-1.sslip.io";
	start_app(&podman, "hello-from-the-switch", host).await;

	let traefik = ingress(port, Proxy::Traefik);
	let podgate = ingress(port, Proxy::Podgate);

	Box::pin(ingress::ensure(
		&podman,
		&supervisor,
		&traefik,
		&socket,
		data.path(),
	))
	.await
	.expect("ensure traefik");
	assert!(running(&podman, TRAEFIK_CONTAINER_NAME).await);
	let body = get_body(port, host).await.expect("Traefik did not route");
	assert!(body.contains("hello-from-the-switch"), "got: {body:?}");

	Box::pin(ingress::ensure(
		&podman,
		&supervisor,
		&podgate,
		&socket,
		data.path(),
	))
	.await
	.expect("switch to podgate");
	assert!(
		podman
			.inspect(TRAEFIK_CONTAINER_NAME)
			.await
			.unwrap()
			.is_none()
	);
	assert!(running(&podman, PODGATE_CONTAINER_NAME).await);
	assert!(running(&podman, PROVIDER_CONTAINER_NAME).await);
	let body = get_body(port, host).await.expect("podgate did not route");
	assert!(body.contains("hello-from-the-switch"), "got: {body:?}");

	Box::pin(ingress::ensure(
		&podman,
		&supervisor,
		&traefik,
		&socket,
		data.path(),
	))
	.await
	.expect("switch back to traefik");
	assert!(running(&podman, TRAEFIK_CONTAINER_NAME).await);
	assert!(
		podman
			.inspect(PODGATE_CONTAINER_NAME)
			.await
			.unwrap()
			.is_none()
	);
	assert!(
		podman
			.inspect(PROVIDER_CONTAINER_NAME)
			.await
			.unwrap()
			.is_none()
	);
	let body = get_body(port, host)
		.await
		.expect("Traefik did not route again");
	assert!(body.contains("hello-from-the-switch"), "got: {body:?}");

	supervisor.remove(TRAEFIK_CONTAINER_NAME).await;
	clean(&podman).await;
}

#[tokio::test]
#[ignore = "requires a live podman.sock, the podgate image and a local test port"]
async fn podgate_routes_an_app_on_a_stack_network() {
	let _guard = PROXY.lock().await;
	let podman = connect();
	let data = tempfile::tempdir().unwrap();
	clean(&podman).await;
	let config = ingress(TEST_INGRESS_PORT + 20, Proxy::Podgate);
	Box::pin(podgate::ensure(
		&podman,
		&config,
		&local_socket_path(),
		data.path(),
	))
	.await
	.expect("ensure podgate");

	let host = "pg-stack.127-0-0-1.sslip.io";
	start_app_on(&podman, "hello-from-a-stack", host, STACK_NETWORK).await;
	let body = get_body(TEST_INGRESS_PORT + 20, host)
		.await
		.expect("podgate never routed to the app on a stack network");
	assert!(body.contains("hello-from-a-stack"), "got: {body:?}");
	clean(&podman).await;
}

/// With an ACME email set, an app that has no HTTPS host must cause no order (podoes/podgate#29).
/// The host is a `.invalid` name, so a regression is refused by the CA at once instead of failing a
/// validation against a real domain.
#[tokio::test]
#[ignore = "requires a live podman.sock, the podgate image and a local test port"]
async fn podgate_orders_no_certificate_for_an_http_only_app() {
	let _guard = PROXY.lock().await;
	let podman = connect();
	let data = tempfile::tempdir().unwrap();
	clean(&podman).await;
	let mut config = ingress(TEST_INGRESS_PORT + 30, Proxy::Podgate);
	config.acme_email = Some("test@podkit.dev".to_string());
	Box::pin(podgate::ensure(
		&podman,
		&config,
		&local_socket_path(),
		data.path(),
	))
	.await
	.expect("ensure podgate");

	let host = "pg-http-only.example.invalid";
	start_app(&podman, "hello-http-only", host).await;
	let body = get_body(TEST_INGRESS_PORT + 30, host)
		.await
		.expect("podgate never routed to the app");
	assert!(body.contains("hello-http-only"), "got: {body:?}");

	// The issuer retries a failed order every 60 s: wait past one round.
	tokio::time::sleep(std::time::Duration::from_secs(75)).await;
	let logs = std::process::Command::new("podman")
		.args(["logs", PODGATE_CONTAINER_NAME])
		.output()
		.expect("podman logs");
	let text =
		String::from_utf8_lossy(&logs.stdout).into_owned() + &String::from_utf8_lossy(&logs.stderr);
	assert!(
		!text.contains("acme: order"),
		"podgate ordered a certificate for an HTTP-only app:\n{text}"
	);
	clean(&podman).await;
}
