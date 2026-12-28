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
const PEBBLE: &str = "podkit-test-pebble";
const PEBBLE_IMAGE: &str = "ghcr.io/letsencrypt/pebble:latest";

/// The tests share the proxy containers and their host ports, so they must not run concurrently.
static PROXY: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn connect() -> Podman {
	// reqwest is built with `rustls-no-provider`.
	outbound::install_ring_provider();
	Podman::connect(&local_socket_path()).expect("connect to podman.sock")
}

fn ingress(port: u16, proxy: Proxy) -> Ingress {
	Ingress {
		http_port: port,
		https_port: port + 1,
		acme_email: None,
		proxy,
		acme_directory: None,
		acme_ca_file: None,
		dns: Vec::new(),
		private: None,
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

/// The app of the sleep test: it goes idle after 5 seconds, and the supervisor owns it.
async fn start_sleeper(podman: &Podman, supervisor: &Supervisor, host: &str) {
	common::build_busybox_app(podman, "podkit-podgate-test:latest", "hello-from-a-sleeper").await;
	let mut labels = ingress::routing_labels("app-9001", &[host.to_string()], 8080);
	labels.push((ingress::NETWORK_LABEL.to_string(), ENV_NETWORK.to_string()));
	labels.push(("podkit.service".to_string(), "app-9001".to_string()));
	labels.extend(ingress::sleep_labels(proto::Sleep {
		idle_secs: 5,
		wake_timeout_secs: 10,
	}));
	podman.remove(APP).await.unwrap();
	podman.create_network(ENV_NETWORK, false).await.unwrap();
	podman
		.create_container(ContainerSpec {
			name: APP.to_string(),
			image: "podkit-podgate-test:latest".to_string(),
			network: ENV_NETWORK.to_string(),
			labels,
			stop_timeout_s: Some(1),
			..Default::default()
		})
		.await
		.expect("create app container");
	supervisor.add(APP).await;
	podman.start(APP).await.expect("start app container");
	ingress::sync_networks(podman)
		.await
		.expect("join the proxy to the app network");
}

/// Quiet for `idle_secs`: podgate says `app_idle`, the agent stops the container and lists it
/// in `sleeping.json`, and podgate's snapshot has no server for it any more.
async fn wait_until_asleep(podman: &Podman, data: &std::path::Path) {
	use agent::podgate_events;
	// Quiet for idle_secs: podgate says app_idle, the agent stops the container.
	let mut asleep = false;
	for _ in 0..60 {
		tokio::time::sleep(std::time::Duration::from_secs(1)).await;
		if !running(podman, APP).await {
			asleep = true;
			break;
		}
	}
	assert!(asleep, "the idle app was never stopped");
	// `sleeping.json` is written right after the stop returns.
	let mut listed = false;
	for _ in 0..20 {
		if podgate_events::sleeping(data).await.contains(APP) {
			listed = true;
			break;
		}
		tokio::time::sleep(std::time::Duration::from_millis(250)).await;
	}
	assert!(listed, "sleeping.json does not list the stopped container");
	wait_until_serverless(data).await;
}

/// podgate's snapshot lags a stop by a few seconds (the provider lists while Podman still
/// reports the address); a request in that window goes to the stopped container.
async fn wait_until_serverless(data: &std::path::Path) {
	for _ in 0..40 {
		let overview = admin_get(
			&data.join("podgate/run/admin.sock"),
			"/v1/overview?app=podkit-app-9001&section=apps",
		)
		.await;
		if overview["apps"]["items"][0]["services"][0]["servers"] == serde_json::json!([]) {
			return;
		}
		tokio::time::sleep(std::time::Duration::from_millis(500)).await;
	}
	panic!("podgate still lists the stopped container as a server");
}

/// What the control plane's Stop does (`POST /v1/containers/{id}/stop`): the container keeps its
/// idle label, but a request must not start it again.
async fn a_stopped_app_stays_stopped(
	podman: &Podman,
	supervisor: &Supervisor,
	data: &std::path::Path,
	port: u16,
	host: &str,
) {
	use agent::podgate_events;
	let ctx = std::sync::Arc::new(agent::Ctx {
		docker: podman.docker().clone(),
		data_dir: data.to_path_buf(),
		podman_socket: local_socket_path(),
		supervisor: supervisor.clone(),
		http: reqwest::Client::new(),
	});
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let addr = listener.local_addr().unwrap();
	tokio::spawn(async move { axum::serve(listener, agent::routes::router(ctx)).await });
	let stopped = reqwest::Client::new()
		.post(format!("http://{addr}/v1/containers/{APP}/stop"))
		.send()
		.await
		.unwrap();
	assert_eq!(stopped.status().as_u16(), 204);
	assert!(!running(podman, APP).await);
	wait_until_serverless(data).await;

	let response = reqwest::Client::builder()
		.timeout(std::time::Duration::from_secs(40))
		.build()
		.unwrap()
		.get(format!("http://127.0.0.1:{port}/"))
		.header("Host", host)
		.send()
		.await
		.expect("request to the stopped app");
	assert_ne!(
		response.status().as_u16(),
		200,
		"nothing serves a stopped app"
	);
	tokio::time::sleep(std::time::Duration::from_secs(2)).await;
	assert!(
		!running(podman, APP).await,
		"a request started a container that was stopped on purpose"
	);
	assert!(!podgate_events::sleeping(data).await.contains(APP));
}

/// podgate counts an app's idle time, the agent stops its container when podgate says so, and a
/// request to the sleeping app is held while the agent starts the container once: every waiting
/// request is answered `200`, and `wake_requested` and the container's `start` happen once.
#[tokio::test]
#[ignore = "requires a live podman.sock, the podgate image and a local test port"]
async fn podgate_sleeps_an_idle_app_and_wakes_it_with_one_start() {
	use agent::podgate_events;
	use proto::PodgateEvent;

	let _guard = PROXY.lock().await;
	let podman = connect();
	let data = tempfile::tempdir().unwrap();
	clean(&podman).await;
	let port = TEST_INGRESS_PORT + 30;
	Box::pin(podgate::ensure(
		&podman,
		&ingress(port, Proxy::Podgate),
		&local_socket_path(),
		data.path(),
	))
	.await
	.expect("ensure podgate");
	let supervisor = Supervisor::start(podman.clone(), data.path()).await;
	let before = podgate_events::log().after(u64::MAX).unwrap().latest;
	podgate_events::spawn(
		podman.clone(),
		supervisor.clone(),
		data.path().to_path_buf(),
	);

	let host = "pg-sleep.127-0-0-1.sslip.io";
	start_sleeper(&podman, &supervisor, host).await;
	let body = get_body(port, host)
		.await
		.expect("podgate never routed to the app");
	assert!(body.contains("hello-from-a-sleeper"), "got: {body:?}");

	wait_until_asleep(&podman, data.path()).await;

	// Three requests meet the sleeping app: one wake, one start, three 200s.
	let since = std::time::SystemTime::now()
		.duration_since(std::time::UNIX_EPOCH)
		.unwrap()
		.as_secs();
	let client = reqwest::Client::builder()
		.timeout(std::time::Duration::from_secs(40))
		.build()
		.unwrap();
	let ask = || async {
		client
			.get(format!("http://127.0.0.1:{port}/"))
			.header("Host", host)
			.send()
			.await
			.expect("request to the sleeping app")
	};
	let (a, b, c) = tokio::join!(ask(), ask(), ask());
	for response in [a, b, c] {
		assert_eq!(response.status().as_u16(), 200);
		assert!(
			response
				.text()
				.await
				.unwrap()
				.contains("hello-from-a-sleeper")
		);
	}
	assert!(running(&podman, APP).await);
	assert!(
		!podgate_events::sleeping(data.path()).await.contains(APP),
		"the container started, so it no longer sleeps"
	);
	let starts = podman_cli(&[
		"events",
		"--stream=false",
		"--since",
		&since.to_string(),
		"--filter",
		&format!("container={APP}"),
		"--filter",
		"event=start",
		"--format",
		"{{.Status}}",
	]);
	assert_eq!(
		starts.lines().count(),
		1,
		"starts since the wake: {starts:?}"
	);
	let logged = podgate_events::log().after(before).unwrap().events;
	let wakes = logged
		.iter()
		.filter(
			|e| matches!(&e.event, PodgateEvent::WakeRequested { app } if app == "podkit-app-9001"),
		)
		.count();
	assert_eq!(wakes, 1, "one wake_requested per wake cycle: {logged:?}");
	assert!(
		logged
			.iter()
			.any(|e| matches!(&e.event, PodgateEvent::AppIdle { app } if app == "podkit-app-9001")),
		"the idle event reaches the control plane's log"
	);

	a_stopped_app_stays_stopped(&podman, &supervisor, data.path(), port, host).await;

	supervisor.remove(APP).await;
	clean(&podman).await;
}

/// `GET path` on podgate's admin socket, as JSON.
async fn admin_get(socket: &std::path::Path, path: &str) -> serde_json::Value {
	use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
	let mut stream = tokio::net::UnixStream::connect(socket).await.unwrap();
	stream
		.write_all(format!("GET {path} HTTP/1.0\r\nHost: podgate\r\n\r\n").as_bytes())
		.await
		.unwrap();
	let mut answer = Vec::new();
	stream.read_to_end(&mut answer).await.unwrap();
	let split = answer.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
	serde_json::from_slice(&answer[split + 4..]).unwrap()
}

fn podman_cli(args: &[&str]) -> String {
	let out = std::process::Command::new("podman")
		.args(args)
		.output()
		.expect("run podman");
	assert!(
		out.status.success(),
		"podman {args:?}: {}",
		String::from_utf8_lossy(&out.stderr)
	);
	String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Starts pebble on the proxy network as `pebble` and returns the path of its root CA file.
fn start_pebble(dir: &std::path::Path) -> std::path::PathBuf {
	podman_cli(&["pull", "-q", PEBBLE_IMAGE]);
	let ca = dir.join("pebble-ca.pem");
	let holder = podman_cli(&["create", PEBBLE_IMAGE]);
	podman_cli(&[
		"cp",
		&format!("{holder}:/test/certs/pebble.minica.pem"),
		ca.to_str().unwrap(),
	]);
	podman_cli(&["rm", &holder]);
	podman_cli(&[
		"run",
		"-d",
		"--name",
		PEBBLE,
		"--network",
		ingress::NETWORK,
		"--network-alias",
		"pebble",
		"-e",
		"PEBBLE_VA_NOSLEEP=1",
		"-e",
		"PEBBLE_VA_ALWAYS_VALID=1",
		PEBBLE_IMAGE,
	]);
	ca
}

/// podkit's own ensure against a CA of its own: with `acme_directory` and `acme_ca_file` set,
/// podgate orders only for the host on the HTTPS router, from pebble, and serves it. pebble
/// answers every challenge (`PEBBLE_VA_ALWAYS_VALID`), so this checks podkit's wiring, not
/// validation. Nothing reaches Let's Encrypt: the provider config names pebble.
#[tokio::test]
#[ignore = "requires a live podman.sock, the podgate and pebble images and a local test port"]
async fn podgate_orders_a_custom_domain_from_the_configured_directory() {
	let _guard = PROXY.lock().await;
	let podman = connect();
	let data = tempfile::tempdir().unwrap();
	clean(&podman).await;
	podman.remove(PEBBLE).await.unwrap();
	podman.ensure_network(ingress::NETWORK).await.unwrap();

	let ca = start_pebble(data.path());

	remove_releases(&podman).await;
	let port = TEST_INGRESS_PORT + 40;
	let mut config = ingress(port, Proxy::Podgate);
	config.acme_email = Some("test@podkit.dev".to_string());
	config.acme_directory = Some("https://pebble:14000/dir".to_string());
	config.acme_ca_file = Some(ca.to_str().unwrap().to_string());
	Box::pin(podgate::ensure(
		&podman,
		&config,
		&local_socket_path(),
		data.path(),
	))
	.await
	.expect("ensure podgate");

	let host = "pg-plain.127-0-0-1.sslip.io";
	let secure = "pg-secure.example.invalid";
	let mut labels = ingress::routing_labels("app-9001", &[host.to_string()], 8080);
	labels.push((ingress::NETWORK_LABEL.to_string(), ENV_NETWORK.to_string()));
	for (key, value) in [
		("entrypoints", "websecure".to_string()),
		("rule", format!("Host(`{secure}`)")),
		("service", "app-9001".to_string()),
		("tls", "true".to_string()),
		("tls.certresolver", "le".to_string()),
	] {
		labels.push((format!("traefik.http.routers.app-9001-secure.{key}"), value));
	}
	common::build_busybox_app(&podman, "podkit-podgate-test:latest", "hello-secure").await;
	podman.create_network(ENV_NETWORK, false).await.unwrap();
	podman
		.create_container(ContainerSpec {
			name: APP.to_string(),
			image: "podkit-podgate-test:latest".to_string(),
			network: ENV_NETWORK.to_string(),
			labels,
			..Default::default()
		})
		.await
		.expect("create app container");
	podman.start(APP).await.expect("start app container");
	ingress::sync_networks(&podman)
		.await
		.expect("join the proxy to the app network");

	let mut issued = String::new();
	for _ in 0..60 {
		tokio::time::sleep(std::time::Duration::from_secs(1)).await;
		issued = podman_cli(&["logs", PODGATE_CONTAINER_NAME]);
		if issued.contains("certificate issued") {
			break;
		}
	}
	assert!(
		issued.contains("pebble:14000"),
		"the directory is pebble's: {issued}"
	);
	assert!(
		issued.contains(&format!(r#""hosts":"{secure}""#)),
		"podgate ordered for the HTTPS host only: {issued}"
	);
	assert!(
		!issued.contains(host),
		"the plain-HTTP host is not ordered: {issued}"
	);
	assert!(
		!issued.contains("letsencrypt"),
		"nothing is sent to Let's Encrypt: {issued}"
	);

	let client = reqwest::Client::builder()
		.danger_accept_invalid_certs(true)
		.resolve(
			secure,
			std::net::SocketAddr::from(([127, 0, 0, 1], port + 1)),
		)
		.build()
		.unwrap();
	let body = client
		.get(format!("https://{secure}:{}/", port + 1))
		.send()
		.await
		.expect("HTTPS request to the custom domain")
		.text()
		.await
		.unwrap();
	assert!(body.contains("hello-secure"), "got: {body:?}");

	podman.remove(PEBBLE).await.unwrap();
	clean(&podman).await;
}

/// Two applications share a host by path with HTTP sent to HTTPS (the default): podgate takes
/// both, instead of refusing the second with `host_conflict` over their identical path-less
/// redirect routers.
#[tokio::test]
#[ignore = "requires a live podman.sock, the podgate and pebble images and local test ports"]
async fn podgate_takes_two_apps_that_share_a_host_by_path_with_the_redirect_on() {
	let _guard = PROXY.lock().await;
	common::two_apps_share_a_host_by_path(
		Proxy::Podgate,
		TEST_INGRESS_PORT + 50,
		TEST_INGRESS_PORT + 51,
	)
	.await;
}

// --- canary rollouts ------------------------------------------------------------------------

/// A busybox that answers every request `500`, so a canary of it must be pulled back.
async fn build_failing_app(podman: &Podman, tag: &str) {
	let dir = tempfile::tempdir().unwrap();
	let dockerfile = "FROM docker.io/library/busybox:1.36\n\
		CMD [\"sh\", \"-c\", \"while true; do printf 'HTTP/1.1 500 Internal Server Error\\\\r\\\\nContent-Length: 4\\\\r\\\\nConnection: close\\\\r\\\\n\\\\r\\\\nboom' | nc -l -p 8080 >/dev/null; done\"]\n";
	let context = common::dockerfile_tar(dir.path(), dockerfile.as_bytes());
	common::build(podman, tag, "Dockerfile", &context).await;
}

fn canary_spec(
	image: &str,
	instance: i64,
	host: &str,
	port: u16,
	canary: Option<proto::Canary>,
) -> proto::DeploySpec {
	proto::DeploySpec {
		service: "app-9001".to_string(),
		instance_id: instance,
		source: proto::Source::Image {
			reference: image.to_string(),
			pull: false,
			auth: None,
		},
		env: vec![],
		command: None,
		container_port: Some(8080),
		routing: Some(proto::Routing {
			http_hosts: vec![host.to_string()],
			https_hosts: vec![],
			dns_hosts: vec![],
			paths: vec![],
			www: vec![],
			https_port: None,
			access: None,
			edge_hosts: vec![],
			tunnel_hosts: vec![],
			request_log: false,
		}),
		network_aliases: vec![],
		volumes: vec![],
		published_ports: vec![],
		memory_bytes: None,
		cpu_cores: None,
		strategy: proto::Strategy::Rolling,
		ingress: ingress(port, Proxy::Podgate),
		gpus: None,
		entrypoint: None,
		shm_bytes: None,
		stop_timeout_s: Some(1),
		networks: vec![],
		options: proto::ContainerOptions::default(),
		attach: vec![],
		health: None,
		replicas: None,
		auto_update: false,
		sleep: None,
		canary,
		egress: None,
		predeploy: None,
		ready: None,
	}
}

/// Runs a deploy the way the route does and returns the log lines and the last event.
async fn deploy(
	ctx: &std::sync::Arc<agent::Ctx>,
	spec: proto::DeploySpec,
) -> (Vec<String>, proto::Event) {
	let (tx, mut rx) = tokio::sync::mpsc::channel(64);
	let ctx = ctx.clone();
	let run = tokio::spawn(async move { agent::deploy::run(ctx, spec, tx).await });
	let mut lines = Vec::new();
	let mut last = None;
	while let Some(event) = rx.recv().await {
		if let proto::Event::Log { line, .. } = &event {
			lines.push(line.clone());
		}
		last = Some(event);
	}
	run.await.unwrap();
	(lines, last.expect("the deploy said nothing"))
}

/// Sends requests to `host` until dropped, so the canary has traffic to be judged by.
struct Load(tokio::task::JoinHandle<()>);

impl Load {
	fn start(port: u16, host: &'static str) -> Self {
		Self(tokio::spawn(async move {
			let client = reqwest::Client::new();
			loop {
				let _ = client
					.get(format!("http://127.0.0.1:{port}/"))
					.header("Host", host)
					.send()
					.await;
				tokio::time::sleep(std::time::Duration::from_millis(20)).await;
			}
		}))
	}
}

impl Drop for Load {
	fn drop(&mut self) {
		self.0.abort();
	}
}

/// The names of the containers of the canary test's service.
async fn release_names(podman: &Podman) -> Vec<String> {
	podman
		.containers_with_labels(&["podkit.service=app-9001".to_string()])
		.await
		.unwrap()
		.iter()
		.filter_map(|c| agent::podman::summary_name(c).map(str::to_owned))
		.collect()
}

/// Removes every container the canary test deploys, whatever release it was.
async fn remove_releases(podman: &Podman) {
	for container in podman
		.containers_with_labels(&["podkit.service=app-9001".to_string()])
		.await
		.unwrap()
	{
		if let Some(name) = agent::podman::summary_name(&container) {
			podman.remove(name).await.unwrap();
		}
	}
}

async fn body_of(port: u16, host: &str) -> (u16, String) {
	let response = reqwest::Client::new()
		.get(format!("http://127.0.0.1:{port}/"))
		.header("Host", host)
		.send()
		.await
		.expect("request");
	(response.status().as_u16(), response.text().await.unwrap())
}

async fn podgate_apps(data: &std::path::Path) -> serde_json::Value {
	admin_get(
		&data.join("podgate/run/admin.sock"),
		"/v1/overview?section=apps&app=podkit-app-9001",
	)
	.await
}

/// A deploy with a canary: the revision that answers `500` is pulled back, the deployment fails
/// with the figure, and the running release still answers `200`. A healthy revision is promoted,
/// replaces the running one, and keeps no canary label.
#[tokio::test]
#[ignore = "requires a live podman.sock, the podgate image and a local test port"]
#[allow(
	clippy::too_many_lines,
	reason = "one scenario: a failing canary, then a healthy one, on the same proxy"
)]
async fn podgate_pulls_back_a_failing_canary_and_promotes_a_healthy_one() {
	let _guard = PROXY.lock().await;
	let podman = connect();
	let data = tempfile::tempdir().unwrap();
	clean(&podman).await;
	let port = TEST_INGRESS_PORT + 40;
	let host = "pg-canary.127-0-0-1.sslip.io";
	common::build_busybox_app(&podman, "podkit-canary-test:v1", "release-one").await;
	common::build_busybox_app(&podman, "podkit-canary-test:v3", "release-three").await;
	build_failing_app(&podman, "podkit-canary-test:bad").await;

	let supervisor = Supervisor::start(podman.clone(), data.path()).await;
	agent::podgate_events::spawn(
		podman.clone(),
		supervisor.clone(),
		data.path().to_path_buf(),
	);
	let ctx = std::sync::Arc::new(agent::Ctx {
		docker: podman.docker().clone(),
		data_dir: data.path().to_path_buf(),
		podman_socket: local_socket_path(),
		supervisor: supervisor.clone(),
		http: reqwest::Client::new(),
	});
	let canary = proto::Canary {
		step_percent: 50,
		interval_secs: 2,
		max_error_permille: 100,
	};

	// Nothing runs yet: the first release goes out directly, the canary has nothing to roll out beside.
	let (lines, last) = deploy(
		&ctx,
		canary_spec("podkit-canary-test:v1", 1, host, port, Some(canary)),
	)
	.await;
	assert!(
		matches!(last, proto::Event::Deployed { .. }),
		"{last:?} {lines:?}"
	);
	assert_eq!(body_of(port, host).await.1.trim(), "release-one");

	// A failing canary under traffic is pulled back.
	let load = Load::start(port, host);
	let (lines, last) = deploy(
		&ctx,
		canary_spec("podkit-canary-test:bad", 2, host, port, Some(canary)),
	)
	.await;
	drop(load);
	let proto::Event::Failed { message } = &last else {
		panic!("a failing canary must fail the deploy: {last:?} {lines:?}");
	};
	assert!(
		message.starts_with("Canary rolled back: ")
			&& message.ends_with("\u{2030} errors, limit 100\u{2030}"),
		"{message}"
	);
	let permille: u64 = message
		.trim_start_matches("Canary rolled back: ")
		.split('\u{2030}')
		.next()
		.unwrap()
		.parse()
		.unwrap();
	assert!(
		permille >= 100,
		"the reported rate is over the limit: {message}"
	);
	assert!(
		lines.iter().any(|l| l.contains("removing the canary")),
		"{lines:?}"
	);
	let names = release_names(&podman).await;
	assert_eq!(
		names,
		["podkit-app-9001-1"],
		"only the running release is left"
	);
	assert_eq!(
		body_of(port, host).await,
		(200, "release-one\n".to_string())
	);
	assert!(
		agent::podgate_events::log()
			.after(0)
			.unwrap()
			.events
			.iter()
			.any(
				|e| matches!(&e.event, proto::PodgateEvent::CanaryRegressed { app, revision, .. }
				if app == "podkit-app-9001" && revision == "d-2c")
			),
		"podgate's canary_regressed reached the agent's log"
	);

	// A healthy canary under traffic is promoted: it is the only release in the end.
	let load = Load::start(port, host);
	let (lines, last) = deploy(
		&ctx,
		canary_spec("podkit-canary-test:v3", 3, host, port, Some(canary)),
	)
	.await;
	drop(load);
	assert!(
		matches!(last, proto::Event::Deployed { .. }),
		"{last:?} {lines:?}"
	);
	let names = release_names(&podman).await;
	assert_eq!(
		names,
		["podkit-app-9001-3"],
		"the canary and the old release are gone"
	);
	// podgate drops the removed containers on its next list; a request in between may still
	// meet one, as in any deploy.
	assert_eq!(
		get_body(port, host)
			.await
			.expect("release three answers")
			.trim(),
		"release-three"
	);
	let shown = podgate_apps(data.path()).await;
	assert!(
		shown["apps"]["items"][0].get("canary").is_none(),
		"no canary label is left: {shown}"
	);

	supervisor.remove("podkit-app-9001-3").await;
	remove_releases(&podman).await;
	clean(&podman).await;
}

/// The agent's start-up sweep removes leftover canary containers of podkit's services and never a
/// container that merely carries the label.
#[tokio::test]
#[ignore = "requires a live podman.sock and a local image"]
async fn the_canary_sweep_leaves_foreign_containers_alone() {
	let _guard = PROXY.lock().await;
	let podman = connect();
	let data = tempfile::tempdir().unwrap();
	common::build_busybox_app(&podman, "podkit-podgate-test:latest", "sweep").await;
	let supervisor = Supervisor::start(podman.clone(), data.path()).await;
	let make = |name: &str, extra: Option<(&str, &str)>| {
		let mut labels = vec![(agent::canary::LABEL.to_string(), "{}".to_string())];
		labels.extend(extra.map(|(k, v)| (k.to_string(), v.to_string())));
		ContainerSpec {
			name: name.to_string(),
			image: "podkit-podgate-test:latest".to_string(),
			labels,
			..Default::default()
		}
	};
	for name in ["podkit-sweep-ours", "podkit-sweep-foreign"] {
		podman.remove(name).await.unwrap();
	}
	podman
		.create_container(make(
			"podkit-sweep-ours",
			Some(("podkit.service", "app-9002")),
		))
		.await
		.unwrap();
	podman
		.create_container(make("podkit-sweep-foreign", None))
		.await
		.unwrap();
	agent::canary::sweep(&podman, &supervisor).await;
	assert!(
		podman.inspect("podkit-sweep-ours").await.unwrap().is_none(),
		"a leftover canary of a podkit service is removed"
	);
	assert!(
		podman
			.inspect("podkit-sweep-foreign")
			.await
			.unwrap()
			.is_some(),
		"a container that only carries the label is not podkit's to remove"
	);
	podman.remove("podkit-sweep-foreign").await.unwrap();
}

/// The same proof as Traefik's for podgate (#326): its daemon publishes its port like Traefik,
/// so leaving a network would reset the connections open through it too. Deleting the last app
/// of a network keeps them, and the network can then be removed.
#[tokio::test]
#[ignore = "requires a live podman.sock, the podgate image and local test ports"]
async fn deleting_the_last_app_of_a_network_keeps_open_connections_on_podgate() {
	let _guard = PROXY.lock().await;
	common::network_handling(
		Proxy::Podgate,
		TEST_INGRESS_PORT + 60,
		"podkit-env-4242006",
		"podkit-env-4242007",
	)
	.await;
}

const RELAY: &str = "podkit-test-dash-relay";

/// The dashboard relay of `docs/dashboard-access.md` (#379): an operator's container on the
/// `podkit` network that carries the `traefik.*` labels of a custom domain, next to an application
/// that owns a DNS-01 wildcard of the same zone. Without `podgate.tls.challenge=dns-01` on the
/// relay the provider drops it (`tls_policy_conflict`: HTTP-01 against DNS-01 under one wildcard)
/// and the wildcard answers for the dashboard host; with it the relay is routed.
#[tokio::test]
#[ignore = "requires a live podman.sock, the podgate and pebble images and local test ports"]
#[allow(clippy::too_many_lines, reason = "one scenario, read top to bottom")]
async fn the_dashboard_relay_is_routed_next_to_a_dns01_wildcard_only_with_the_podgate_labels() {
	let _guard = PROXY.lock().await;
	let podman = connect();
	let data = tempfile::tempdir().unwrap();
	clean(&podman).await;
	podman.remove(RELAY).await.unwrap();
	podman.remove(PEBBLE).await.unwrap();
	podman.ensure_network(ingress::NETWORK).await.unwrap();
	let ca = start_pebble(data.path());

	let zone = "dash-test.example.invalid";
	let hook = proto::DnsCredentials {
		id: 1,
		version: 1,
		zones: vec![zone.to_owned()],
		config: proto::DnsConfig::Webhook {
			url: "https://dns.example.invalid/hook".to_owned(),
		},
		secret: Some(proto::DnsSecret::new("token".to_owned())),
	};
	agent::dns::put(data.path(), &hook).unwrap();
	let port = TEST_INGRESS_PORT + 70;
	let mut config = ingress(port, Proxy::Podgate);
	config.acme_email = Some("test@podkit.dev".to_string());
	config.acme_directory = Some("https://pebble:14000/dir".to_string());
	config.acme_ca_file = Some(ca.to_str().unwrap().to_string());
	config.dns = vec![proto::DnsResolver {
		id: 1,
		kind: proto::DnsKind::Webhook,
		zones: vec![zone.to_owned()],
		version: 1,
	}];
	remove_releases(&podman).await;
	Box::pin(podgate::ensure(
		&podman,
		&config,
		&local_socket_path(),
		data.path(),
	))
	.await
	.expect("ensure podgate");

	// The wildcard application as podkit deploys it for a DNS-01 host.
	let routing = proto::Routing {
		http_hosts: Vec::new(),
		https_hosts: Vec::new(),
		dns_hosts: vec![proto::DnsHost {
			host: format!("*.{zone}"),
			provider: 1,
			cert: None,
		}],
		paths: Vec::new(),
		www: Vec::new(),
		https_port: None,
		access: None,
		edge_hosts: Vec::new(),
		tunnel_hosts: Vec::new(),
		request_log: false,
	};
	let mut app_labels = ingress::routing_labels("app-9001", &[format!("whoami.{zone}")], 8080);
	app_labels.extend(ingress::secure_routing_labels(
		"app-9001",
		&routing.https_hosts,
		&routing.dns_hosts,
	));
	ingress::adapt_labels_for_podgate(&mut app_labels, &routing);
	app_labels.push(("podgate.revision".to_owned(), "d-1".to_owned()));
	app_labels.push((ingress::NETWORK_LABEL.to_string(), ENV_NETWORK.to_string()));
	common::build_busybox_app(
		&podman,
		"podkit-podgate-test:latest",
		"hello-from-the-wildcard-app",
	)
	.await;
	podman.remove(APP).await.unwrap();
	podman.create_network(ENV_NETWORK, false).await.unwrap();
	podman
		.create_container(ContainerSpec {
			name: APP.to_string(),
			image: "podkit-podgate-test:latest".to_string(),
			network: ENV_NETWORK.to_string(),
			labels: app_labels,
			..Default::default()
		})
		.await
		.expect("create the wildcard app");
	podman.start(APP).await.expect("start the wildcard app");

	// The relay as `docs/dashboard-access.md` has it: the labels podkit writes for a custom domain.
	let dash = format!("dash.{zone}");
	common::build_busybox_app(
		&podman,
		"podkit-podgate-relay:latest",
		"hello-from-the-relay",
	)
	.await;
	let relay_labels = |podgate: bool| {
		let mut labels = ingress::routing_labels("podkit-dash", std::slice::from_ref(&dash), 8080);
		labels.extend(ingress::secure_routing_labels(
			"podkit-dash",
			std::slice::from_ref(&dash),
			&[],
		));
		if podgate {
			labels.push(("podgate.tls".to_owned(), "acme".to_owned()));
			labels.push(("podgate.tls.challenge".to_owned(), "dns-01".to_owned()));
		}
		labels
	};
	let start_relay = |labels: Vec<(String, String)>| {
		let podman = podman.clone();
		async move {
			podman.remove(RELAY).await.unwrap();
			podman
				.create_container(ContainerSpec {
					name: RELAY.to_string(),
					image: "podkit-podgate-relay:latest".to_string(),
					network: ingress::NETWORK.to_string(),
					labels,
					..Default::default()
				})
				.await
				.expect("create the relay");
			podman.start(RELAY).await.expect("start the relay");
			ingress::sync_networks(&podman).await.unwrap();
		}
	};
	let check = || {
		let out = std::process::Command::new("podman")
			.args([
				"exec",
				PROVIDER_CONTAINER_NAME,
				"/usr/local/bin/podgate-provider",
				"check",
				"--config",
				"/etc/podgate/provider.toml",
			])
			.output()
			.expect("podman exec");
		format!(
			"{}{}",
			String::from_utf8_lossy(&out.stdout),
			String::from_utf8_lossy(&out.stderr)
		)
	};

	start_relay(relay_labels(false)).await;
	let whoami = get_body(port, &format!("whoami.{zone}")).await;
	let without = get_body_for(port, &dash, "hello-from-the-relay").await;
	let conflict = check();

	start_relay(relay_labels(true)).await;
	let with = get_body_for(port, &dash, "hello-from-the-relay").await;
	let wildcard = get_body(port, &format!("whoami.{zone}")).await;
	let agreed = check();

	podman.remove(RELAY).await.unwrap();
	podman.remove(PEBBLE).await.unwrap();
	clean(&podman).await;
	assert!(
		whoami.is_some_and(|b| b.contains("hello-from-the-wildcard-app")),
		"the wildcard app is served"
	);
	assert!(
		without.is_none() && conflict.contains("tls_policy_conflict"),
		"without the podgate labels the relay is dropped: {without:?} {conflict}"
	);
	assert!(
		with.is_some() && agreed.contains("valid"),
		"with them the relay is routed: {with:?} {agreed}"
	);
	assert!(
		wildcard.is_some_and(|b| b.contains("hello-from-the-wildcard-app")),
		"the wildcard application is still served beside the relay"
	);
}

/// Waits for `host` to answer with a body that contains `marker`.
async fn get_body_for(port: u16, host: &str, marker: &str) -> Option<String> {
	let client = reqwest::Client::new();
	for _ in 0..20 {
		tokio::time::sleep(std::time::Duration::from_millis(500)).await;
		if let Ok(resp) = client
			.get(format!("http://127.0.0.1:{port}/"))
			.header("Host", host)
			.send()
			.await
			&& let Ok(body) = resp.text().await
			&& body.contains(marker)
		{
			return Some(body);
		}
	}
	None
}
