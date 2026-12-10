//! Proves the actual ingress mechanism: Traefik discovers an app container
//! via docker-provider labels on the same podman.sock we already talk to,
//! and correctly proxies HTTP to it over the shared `podkit` network, with
//! no host port published on the app container itself.
//!
//! Binds Traefik to a non-privileged test port. Rootless podman on most
//! hosts can't bind :80 without either `net.ipv4.ip_unprivileged_port_start<=80`
//! or rootful podman, so this test exercises the identical code path via the
//! ingress ports.
//!
//! Run explicitly: `cargo test -p agent --test traefik -- --ignored`.

mod common;

use agent::ingress::{self, NETWORK, TRAEFIK_CONTAINER_NAME};
use agent::podman::{ContainerSpec, Podman, local_socket_path};
use proto::Ingress;

const TEST_INGRESS_PORT: u16 = 18080;

/// All tests share the single `podkit-traefik` container and its host ports, so they must not run concurrently.
static TRAEFIK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn connect() -> Podman {
	// reqwest is built with `rustls-no-provider`.
	#[allow(deprecated)]
	let _ = rustls::crypto::ring::default_provider().install_default();
	Podman::connect(&local_socket_path()).expect("connect to podman.sock")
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

#[tokio::test]
#[ignore = "requires a live podman.sock and binds a local test port"]
async fn traefik_routes_to_app_container_via_docker_labels() {
	let _guard = TRAEFIK.lock().await;
	let podman = connect();
	let socket_path = local_socket_path();
	let data = tempfile::tempdir().unwrap();

	podman.remove(TRAEFIK_CONTAINER_NAME).await.unwrap();
	podman.remove("podkit-ingress-test-1").await.unwrap();

	let config = Ingress {
		http_port: TEST_INGRESS_PORT,
		https_port: TEST_INGRESS_PORT + 1,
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
		&socket_path,
		data.path(),
	))
	.await
	.expect("ensure_traefik");

	common::build_busybox_app(
		&podman,
		"podkit-ingress-test:latest",
		"hello-from-ingress-test",
	)
	.await;

	let hostname = "ingress-test.127-0-0-1.sslip.io";
	podman
		.create_container(ContainerSpec {
			name: "podkit-ingress-test-1".to_string(),
			image: "podkit-ingress-test:latest".to_string(),
			// no host publish, reached only via Traefik + the shared network
			network: NETWORK.to_string(),
			labels: ingress::routing_labels("ingress-test", &[hostname.to_string()], 8080),
			..Default::default()
		})
		.await
		.expect("create app container");
	podman
		.start("podkit-ingress-test-1")
		.await
		.expect("start app container");

	let body = get_body(TEST_INGRESS_PORT, hostname)
		.await
		.expect("Traefik never routed to the app container in time");
	assert!(body.contains("hello-from-ingress-test"), "got: {body:?}");

	// a Host with no matching router must not reach the app
	let resp = reqwest::Client::new()
		.get(format!("http://127.0.0.1:{TEST_INGRESS_PORT}/"))
		.header("Host", "unrelated.example.com")
		.send()
		.await
		.expect("request with unmatched Host");
	assert_ne!(resp.status().as_u16(), 200);

	podman.remove("podkit-ingress-test-1").await.unwrap();
	podman.remove(TRAEFIK_CONTAINER_NAME).await.unwrap();
}

/// Sends one HTTP/1.1 request on `stream` and returns the status line of the answer; `None` when
/// the connection was closed or reset instead.
async fn status_line(stream: &mut tokio::net::TcpStream, host: &str) -> Option<String> {
	use tokio::io::{AsyncReadExt, AsyncWriteExt};
	let request = format!("GET / HTTP/1.1\r\nHost: {host}\r\n\r\n");
	stream.write_all(request.as_bytes()).await.ok()?;
	let mut buf = [0u8; 256];
	let n = tokio::time::timeout(std::time::Duration::from_secs(5), stream.read(&mut buf))
		.await
		.ok()?
		.ok()?;
	(n > 0).then(|| {
		String::from_utf8_lossy(&buf[..n])
			.lines()
			.next()
			.unwrap_or_default()
			.to_owned()
	})
}

/// Deleting the last routed container of a network must not cut the connections that are open
/// through Traefik: Podman resets every established connection through a rootless container's
/// published ports when that container leaves a network, and the answer to the DELETE of the
/// application (a client's connection through Traefik) was lost that way. Traefik stays on the
/// network; it leaves only when the network itself is removed.
#[tokio::test]
#[ignore = "requires a live podman.sock and binds local test ports"]
async fn deleting_the_last_app_of_a_network_keeps_open_connections() {
	let _guard = TRAEFIK.lock().await;
	let podman = connect();
	let socket_path = local_socket_path();
	let data = tempfile::tempdir().unwrap();
	let port = TEST_INGRESS_PORT + 20;
	let network = "podkit-env-4242004";
	let app = "podkit-ingress-test-net-1";

	podman.remove(TRAEFIK_CONTAINER_NAME).await.unwrap();
	podman.remove(app).await.unwrap();

	let config = Ingress {
		http_port: port,
		https_port: port + 1,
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
		&socket_path,
		data.path(),
	))
	.await
	.expect("ensure_traefik");

	common::build_busybox_app(&podman, "podkit-ingress-test:latest", "held-open").await;
	podman.create_network(network, false).await.unwrap();
	let hostname = "held-open.127-0-0-1.sslip.io";
	let mut labels = ingress::routing_labels("held-open", &[hostname.to_string()], 8080);
	labels.push((ingress::NETWORK_LABEL.to_string(), network.to_string()));
	podman
		.create_container(ContainerSpec {
			name: app.to_string(),
			image: "podkit-ingress-test:latest".to_string(),
			network: network.to_string(),
			labels,
			..Default::default()
		})
		.await
		.expect("create app container");
	podman.start(app).await.expect("start app container");
	ingress::sync_networks(&podman).await.expect("sync");
	let body = get_body(port, hostname)
		.await
		.expect("Traefik never routed to the app container in time");
	assert!(body.contains("held-open"), "got: {body:?}");

	let mut held = tokio::net::TcpStream::connect(("127.0.0.1", port))
		.await
		.expect("connect");
	assert_eq!(
		status_line(&mut held, hostname).await.as_deref(),
		Some("HTTP/1.1 200 OK"),
		"the connection works before the delete"
	);

	podman.remove(app).await.unwrap();
	ingress::sync_networks(&podman).await.expect("sync");
	let answer = status_line(&mut held, hostname).await;
	assert!(
		answer.is_some_and(|line| line.starts_with("HTTP/1.1 ")),
		"the open connection still gets an answer (404 or 504: the app is gone), it was not reset"
	);

	ingress::release_network(&podman, network)
		.await
		.expect("release");
	podman
		.remove_network(network)
		.await
		.expect("the network can be removed once the proxy let go of it");
	assert!(podman.inspect_network(network).await.unwrap().is_none());
	podman.remove(TRAEFIK_CONTAINER_NAME).await.unwrap();
}

/// Proves Traefik accepts and starts cleanly with ACME configured, and that
/// plain-HTTP routing still works alongside it. A real Let's Encrypt HTTP-01
/// challenge cannot succeed on loopback, so that part is out of reach here.
#[tokio::test]
#[ignore = "requires a live podman.sock and binds local test ports"]
async fn traefik_starts_cleanly_with_acme_configured() {
	let _guard = TRAEFIK.lock().await;
	let podman = connect();
	let socket_path = local_socket_path();
	let data = tempfile::tempdir().unwrap();
	let ingress_port = TEST_INGRESS_PORT + 10;

	podman.remove(TRAEFIK_CONTAINER_NAME).await.unwrap();
	podman.remove("podkit-acme-test-1").await.unwrap();

	let config = Ingress {
		http_port: ingress_port,
		https_port: TEST_INGRESS_PORT + 11,
		acme_email: Some("test@podkit.dev".to_string()),
		proxy: proto::Proxy::Traefik,
		acme_directory: None,
		acme_ca_file: None,
		dns: Vec::new(),
		private: None,
	};
	Box::pin(ingress::ensure_traefik(
		&podman,
		&config,
		&socket_path,
		data.path(),
	))
	.await
	.expect("ensure_traefik with acme");

	tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
	let running = podman
		.inspect(TRAEFIK_CONTAINER_NAME)
		.await
		.unwrap()
		.and_then(|i| i.state)
		.and_then(|s| s.running);
	assert_eq!(
		running,
		Some(true),
		"traefik did not stay running with acme configured, bad cli flags would crash it immediately"
	);

	common::build_busybox_app(&podman, "podkit-acme-test:latest", "acme-sibling-ok").await;

	let hostname = "acme-test.127-0-0-1.sslip.io";
	let mut labels = ingress::routing_labels("acme-test", &[hostname.to_string()], 8080);
	labels.extend(ingress::secure_routing_labels(
		"acme-test",
		&["acme-test.example.invalid".to_string()],
		&[],
	));
	podman
		.create_container(ContainerSpec {
			name: "podkit-acme-test-1".to_string(),
			image: "podkit-acme-test:latest".to_string(),
			network: NETWORK.to_string(),
			labels,
			..Default::default()
		})
		.await
		.expect("create app container");
	podman
		.start("podkit-acme-test-1")
		.await
		.expect("start app container");

	let body = get_body(ingress_port, hostname)
		.await
		.expect("plain HTTP router never came up alongside ACME config");
	assert!(body.contains("acme-sibling-ok"), "got: {body:?}");

	podman.remove("podkit-acme-test-1").await.unwrap();
	podman.remove(TRAEFIK_CONTAINER_NAME).await.unwrap();
}

/// A running Traefik is kept while its config hash matches and replaced when it changes.
#[tokio::test]
#[ignore = "requires a live podman.sock and binds local test ports"]
async fn traefik_is_recreated_when_config_changes() {
	let _guard = TRAEFIK.lock().await;
	let podman = connect();
	let socket_path = local_socket_path();
	let data = tempfile::tempdir().unwrap();
	podman.remove(TRAEFIK_CONTAINER_NAME).await.unwrap();

	let id_of = |podman: Podman| async move {
		podman
			.inspect(TRAEFIK_CONTAINER_NAME)
			.await
			.unwrap()
			.and_then(|i| i.id)
			.expect("traefik exists")
	};

	let first = Ingress {
		http_port: TEST_INGRESS_PORT + 20,
		https_port: TEST_INGRESS_PORT + 21,
		acme_email: None,
		proxy: proto::Proxy::Traefik,
		acme_directory: None,
		acme_ca_file: None,
		dns: Vec::new(),
		private: None,
	};
	Box::pin(ingress::ensure_traefik(
		&podman,
		&first,
		&socket_path,
		data.path(),
	))
	.await
	.unwrap();
	let id = id_of(podman.clone()).await;

	Box::pin(ingress::ensure_traefik(
		&podman,
		&first,
		&socket_path,
		data.path(),
	))
	.await
	.unwrap();
	assert_eq!(
		id,
		id_of(podman.clone()).await,
		"same config must keep the container"
	);

	let second = Ingress {
		http_port: TEST_INGRESS_PORT + 22,
		..first
	};
	Box::pin(ingress::ensure_traefik(
		&podman,
		&second,
		&socket_path,
		data.path(),
	))
	.await
	.unwrap();
	assert_ne!(
		id,
		id_of(podman.clone()).await,
		"changed config must recreate it"
	);

	podman.remove(TRAEFIK_CONTAINER_NAME).await.unwrap();
}

/// The access rules of #217 through a real Traefik, deployed by the agent's own route: a regex
/// redirect, HTTP to HTTPS for a custom domain, a custom request header (seen by the
/// application), custom response headers, and a hand-written middleware that joins the chain.
#[allow(
	clippy::too_many_lines,
	reason = "one deploy and its requests, read top to bottom"
)]
#[tokio::test]
#[ignore = "requires a live podman.sock and binds local test ports"]
async fn redirects_headers_and_raw_labels_work_through_a_real_traefik() {
	use std::sync::Arc;

	use agent::supervisor::Supervisor;
	use agent::{Ctx, routes};
	use proto::{AccessRules, DeploySpec, Event, RegexRedirect, Routing, Source, Strategy};

	let _guard = TRAEFIK.lock().await;
	let podman = connect();
	let data = tempfile::tempdir().unwrap();
	let port = TEST_INGRESS_PORT + 20;
	podman.remove(TRAEFIK_CONTAINER_NAME).await.unwrap();
	podman.remove("podkit-app-77-1").await.unwrap();
	common::build_busybox_env_app(&podman, "podkit-access-test:latest", "access-ok").await;

	let supervisor = Supervisor::start(podman.clone(), data.path()).await;
	let ctx = Arc::new(Ctx {
		docker: podman.docker().clone(),
		data_dir: data.path().to_path_buf(),
		podman_socket: local_socket_path(),
		supervisor,
		http: reqwest::Client::new(),
	});
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let addr = listener.local_addr().unwrap();
	tokio::spawn(async move { axum::serve(listener, routes::router(ctx)).await });

	let spec = DeploySpec {
		service: "app-77".to_string(),
		instance_id: 1,
		source: Source::Image {
			reference: "podkit-access-test:latest".to_string(),
			pull: false,
			auth: None,
		},
		env: vec![],
		command: None,
		container_port: Some(8080),
		routing: Some(Routing {
			http_hosts: vec!["app.test".to_string()],
			https_hosts: vec!["shop.example.com".to_string()],
			dns_hosts: vec![],
			paths: vec![],
			www: vec![],
			https_port: Some(port + 1),
			edge_hosts: Vec::new(),
			tunnel_hosts: Vec::new(),
			access: Some(AccessRules {
				redirect_https: true,
				redirect_permanent: true,
				redirect_rules: vec![RegexRedirect {
					regex: "^http://app.test/old/(.*)".to_string(),
					replacement: "http://app.test/new/${1}".to_string(),
				}],
				request_headers: [("X-Team".to_string(), "blue".to_string())].into(),
				response_headers: [("X-Robots-Tag".to_string(), "noindex".to_string())].into(),
				raw_labels: vec![
					"traefik.http.middlewares.app-77-raw-extra.headers.customresponseheaders.X-Raw=yes"
						.to_string(),
					"traefik.http.routers.app-77.middlewares=app-77-raw-extra".to_string(),
				],
				..Default::default()
			}),
		}),
		network_aliases: vec![],
		volumes: vec![],
		published_ports: vec![],
		memory_bytes: None,
		cpu_cores: None,
		strategy: Strategy::Recreate,
		ingress: Ingress {
			http_port: port,
			https_port: port + 1,
			acme_email: None,
			proxy: proto::Proxy::Traefik,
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
	};
	let body = reqwest::Client::new()
		.post(format!("http://{addr}/v1/deploy"))
		.header("content-type", "application/json")
		.body(serde_json::to_vec(&spec).unwrap())
		.send()
		.await
		.expect("post /v1/deploy")
		.text()
		.await
		.unwrap();
	let last: Event = serde_json::from_str(body.lines().last().expect("an event")).unwrap();
	assert!(matches!(last, Event::Deployed { .. }), "{body}");

	let client = reqwest::Client::builder()
		.redirect(reqwest::redirect::Policy::none())
		.build()
		.unwrap();
	let get = |host: &'static str, path: &'static str| {
		let client = client.clone();
		async move {
			for _ in 0..30 {
				tokio::time::sleep(std::time::Duration::from_millis(500)).await;
				if let Ok(r) = client
					.get(format!("http://127.0.0.1:{port}{path}"))
					.header("Host", host)
					.send()
					.await
					&& r.status().as_u16() != 404
				{
					return r;
				}
			}
			panic!("Traefik never routed {host}{path}");
		}
	};

	let env = get("app.test", "/cgi-bin/env").await;
	assert_eq!(env.status().as_u16(), 200);
	assert_eq!(env.headers()["x-robots-tag"], "noindex");
	assert_eq!(
		env.headers()["x-raw"],
		"yes",
		"the raw middleware joined the chain"
	);
	let env = env.text().await.unwrap();
	assert!(
		env.contains("HTTP_X_TEAM=blue"),
		"the application sees the header: {env}"
	);

	let old = get("app.test", "/old/page").await;
	assert_eq!(old.status().as_u16(), 301);
	assert_eq!(old.headers()["location"], "http://app.test/new/page");

	let plain = get("shop.example.com", "/cart?x=1").await;
	assert_eq!(plain.status().as_u16(), 301);
	assert_eq!(
		plain.headers()["location"],
		format!("https://shop.example.com:{}/cart?x=1", port + 1)
	);

	podman.remove("podkit-app-77-1").await.unwrap();
	podman.remove(TRAEFIK_CONTAINER_NAME).await.unwrap();
}

/// HTTP-01 with the redirect on: Traefik must still answer pebble's challenge on port 80 while a
/// router on `web` sends every other plain-HTTP request for the host to HTTPS. pebble validates
/// for real (the host resolves to Traefik through challtestsrv, validation goes to port 80), so
/// the certificate only exists when the challenge won over the redirect router.
#[tokio::test]
#[ignore = "requires a live podman.sock, the traefik, pebble and challtestsrv images, openssl and local test ports"]
#[allow(
	clippy::too_many_lines,
	reason = "one deploy and its requests, read top to bottom"
)]
async fn http_01_is_issued_while_plain_http_redirects_to_https() {
	use std::sync::Arc;

	use agent::supervisor::Supervisor;
	use agent::{Ctx, routes};
	use common::{CHALLTESTSRV, PEBBLE, podman_cli, start_challtestsrv, start_pebble_http01};
	use proto::{AccessRules, DeploySpec, Event, Routing, Source, Strategy};

	const HOST: &str = "redirect.example.test";
	const APP: &str = "podkit-app-79-1";

	let _guard = TRAEFIK.lock().await;
	let podman = connect();
	let data = tempfile::tempdir().unwrap();
	let plain_port = TEST_INGRESS_PORT + 30;
	let secure_port = TEST_INGRESS_PORT + 31;
	let clean = || {
		for name in [APP, TRAEFIK_CONTAINER_NAME, PEBBLE, CHALLTESTSRV] {
			let _ = std::process::Command::new("podman")
				.args(["rm", "-f", "-t", "0", name])
				.output();
		}
	};
	clean();
	podman.ensure_network(NETWORK).await.unwrap();
	start_challtestsrv(NETWORK);
	let ca = start_pebble_http01(data.path(), NETWORK, "challtestsrv:8053");
	common::build_busybox_app(&podman, "podkit-redirect-test:latest", "redirect-app").await;

	let config = Ingress {
		http_port: plain_port,
		https_port: secure_port,
		acme_email: Some("test@podkit.dev".to_string()),
		proxy: proto::Proxy::Traefik,
		acme_directory: Some("https://pebble:14000/dir".to_string()),
		acme_ca_file: Some(ca.to_str().unwrap().to_string()),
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
	common::wait_for_traefik(plain_port).await;
	let traefik_ip = podman_cli(&[
		"inspect",
		"-f",
		&format!("{{{{(index .NetworkSettings.Networks \"{NETWORK}\").IPAddress}}}}"),
		TRAEFIK_CONTAINER_NAME,
	]);
	assert!(
		!traefik_ip.is_empty(),
		"Traefik has an address on {NETWORK}"
	);
	// challtestsrv's management API is only on the network: ask from a container on it.
	let record = format!(r#"{{"host":"{HOST}","addresses":["{traefik_ip}"]}}"#);
	podman_cli(&[
		"run",
		"--rm",
		"--network",
		NETWORK,
		"podkit-redirect-test:latest",
		"wget",
		"-q",
		"-O",
		"-",
		&format!("--post-data={record}"),
		"http://challtestsrv:8055/add-a",
	]);

	let supervisor = Supervisor::start(podman.clone(), data.path()).await;
	let ctx = Arc::new(Ctx {
		docker: podman.docker().clone(),
		data_dir: data.path().to_path_buf(),
		podman_socket: local_socket_path(),
		supervisor,
		http: reqwest::Client::new(),
	});
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let addr = listener.local_addr().unwrap();
	tokio::spawn(async move { axum::serve(listener, routes::router(ctx)).await });

	let spec = DeploySpec {
		service: "app-79".to_string(),
		instance_id: 1,
		source: Source::Image {
			reference: "podkit-redirect-test:latest".to_string(),
			pull: false,
			auth: None,
		},
		env: vec![],
		command: None,
		container_port: Some(8080),
		routing: Some(Routing {
			http_hosts: vec![],
			https_hosts: vec![HOST.to_string()],
			dns_hosts: vec![],
			paths: vec![],
			www: vec![],
			https_port: Some(secure_port),
			edge_hosts: Vec::new(),
			tunnel_hosts: Vec::new(),
			access: Some(AccessRules {
				redirect_https: true,
				redirect_permanent: true,
				..Default::default()
			}),
		}),
		network_aliases: vec![],
		volumes: vec![],
		published_ports: vec![],
		memory_bytes: None,
		cpu_cores: None,
		strategy: Strategy::Recreate,
		ingress: config,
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
	};
	let body = reqwest::Client::new()
		.post(format!("http://{addr}/v1/deploy"))
		.header("content-type", "application/json")
		.body(serde_json::to_vec(&spec).unwrap())
		.send()
		.await
		.expect("post /v1/deploy")
		.text()
		.await
		.unwrap();
	let last: Event = serde_json::from_str(body.lines().last().expect("an event")).unwrap();
	assert!(matches!(last, Event::Deployed { .. }), "{body}");

	let client = reqwest::Client::builder()
		.danger_accept_invalid_certs(true)
		.redirect(reqwest::redirect::Policy::none())
		.resolve(
			HOST,
			std::net::SocketAddr::from(([127, 0, 0, 1], plain_port)),
		)
		.build()
		.unwrap();
	let mut plain = None;
	for _ in 0..60 {
		tokio::time::sleep(std::time::Duration::from_millis(500)).await;
		if let Ok(r) = client
			.get(format!("http://{HOST}:{plain_port}/cart?x=1"))
			.send()
			.await
			&& r.status().as_u16() != 404
		{
			plain = Some(r);
			break;
		}
	}
	let plain = plain.expect("the redirect router never came up");
	assert_eq!(plain.status().as_u16(), 301);
	assert_eq!(
		plain.headers()["location"],
		format!("https://{HOST}:{secure_port}/cart?x=1")
	);

	let mut shown = String::new();
	for _ in 0..90 {
		tokio::time::sleep(std::time::Duration::from_secs(1)).await;
		let out = std::process::Command::new("sh")
			.arg("-c")
			.arg(format!(
				"echo | openssl s_client -connect 127.0.0.1:{secure_port} -servername {HOST} 2>/dev/null | openssl x509 -noout -issuer -ext subjectAltName"
			))
			.output()
			.unwrap();
		shown = String::from_utf8_lossy(&out.stdout).to_string();
		if shown.contains("Pebble") {
			break;
		}
	}
	assert!(
		shown.contains("Pebble") && shown.contains(HOST),
		"no certificate from pebble for {HOST} with the redirect on: {shown}\nTraefik says:\n{}\npebble says:\n{}",
		common::container_logs(TRAEFIK_CONTAINER_NAME),
		common::container_logs(PEBBLE)
	);

	let tls = reqwest::Client::builder()
		.danger_accept_invalid_certs(true)
		.resolve(
			HOST,
			std::net::SocketAddr::from(([127, 0, 0, 1], secure_port)),
		)
		.build()
		.unwrap();
	let served = tls
		.get(format!("https://{HOST}:{secure_port}/"))
		.send()
		.await
		.expect("the domain answers over TLS")
		.text()
		.await
		.unwrap();
	assert!(served.contains("redirect-app"), "{served:?}");

	clean();
}

/// The same two applications on Traefik: a redirect router per path, each answered by its own
/// application.
#[tokio::test]
#[ignore = "requires a live podman.sock, the traefik and pebble images and local test ports"]
async fn traefik_serves_two_apps_that_share_a_host_by_path_with_the_redirect_on() {
	let _guard = TRAEFIK.lock().await;
	common::two_apps_share_a_host_by_path(
		proto::Proxy::Traefik,
		TEST_INGRESS_PORT + 50,
		TEST_INGRESS_PORT + 51,
	)
	.await;
}
