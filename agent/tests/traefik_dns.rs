//! Proves a wildcard certificate over DNS-01 end to end, for each kind of provider:
//! `ensure_traefik` renders a resolver from a provider's files, Traefik publishes the TXT record
//! (through a webhook that writes it to challtestsrv, or with a TSIG-signed RFC 2136 update of a
//! Knot name server), pebble validates it against that DNS server, and Traefik serves the
//! wildcard it was issued.
//!
//! Nothing reaches Let's Encrypt: the ingress names pebble as the ACME directory. Binds local
//! test ports and needs the pebble and Knot images and `openssl`.
//!
//! Run explicitly: `cargo test -p agent --test traefik_dns -- --ignored --test-threads=1`.

mod common;

use agent::ingress::{self, NETWORK, TRAEFIK_CONTAINER_NAME};
use agent::podman::{ContainerSpec, Podman, local_socket_path};
use common::{
	CHALLTESTSRV, HOOK, HookAuth, KNOT, PASSWORD, PEBBLE, TSIG, build_hook, container_logs,
	podman_cli, start_challtestsrv, start_knot, start_pebble, start_pebble_with,
};
use proto::{
	DnsConfig, DnsCredentials, DnsHost, DnsKind, DnsResolver, DnsSecret, Ingress, PathRoute, Proxy,
};

const HTTP_PORT: u16 = 18280;
const HTTPS_PORT: u16 = 18281;

/// The tests share the proxy container and its host ports.
static TRAEFIK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
const APP: &str = "podkit-dns-test-1";

fn clean() {
	for name in [
		APP,
		TRAEFIK_CONTAINER_NAME,
		PEBBLE,
		CHALLTESTSRV,
		HOOK,
		KNOT,
		"podkit-path-root",
		"podkit-path-api",
		"podkit-path-raw",
		"podkit-app-78-1",
	] {
		let _ = std::process::Command::new("podman")
			.args(["rm", "-f", "-t", "0", name])
			.output();
	}
}

fn connect() -> Podman {
	// reqwest is built with `rustls-no-provider`.
	outbound::install_ring_provider();
	Podman::connect(&local_socket_path()).expect("connect to podman.sock")
}

/// The ingress of a test proxy that names pebble and the one provider `kind`.
fn ingress_for(ca: &std::path::Path, kind: DnsKind) -> Ingress {
	Ingress {
		http_port: HTTP_PORT,
		https_port: HTTPS_PORT,
		acme_email: Some("test@podkit.dev".to_string()),
		proxy: Proxy::Traefik,
		acme_directory: Some("https://pebble:14000/dir".to_string()),
		acme_ca_file: Some(ca.to_str().unwrap().to_string()),
		dns: vec![DnsResolver {
			id: 1,
			kind,
			zones: vec!["wild.test".to_owned()],
			version: 1,
		}],
		private: None,
	}
}

/// Starts Traefik with `config` and an app routed under `*.wild.test` by provider 1, waits for
/// the wildcard to be issued, and checks what Traefik serves for a name under it.
async fn expect_wildcard(podman: &Podman, data: &std::path::Path, config: &Ingress) {
	agent::dns::check(data, &config.dns).expect("the files match the resolver");
	Box::pin(ingress::ensure_traefik(
		podman,
		config,
		&local_socket_path(),
		data,
	))
	.await
	.expect("ensure_traefik");
	common::wait_for_traefik(HTTP_PORT).await;

	common::build_busybox_app(podman, "podkit-dns-test:latest", "hello-over-dns").await;
	let mut labels = common::routed_labels("dns-app", &["dns-app.127-0-0-1.sslip.io".into()], 8080);
	labels.extend(ingress::secure_routing_labels(
		"dns-app",
		&[],
		&[DnsHost {
			host: "*.wild.test".to_owned(),
			provider: 1,
			cert: None,
		}],
	));
	podman
		.create_container(ContainerSpec {
			name: APP.to_string(),
			image: "podkit-dns-test:latest".to_string(),
			network: NETWORK.to_string(),
			labels,
			..Default::default()
		})
		.await
		.expect("create app container");
	podman.start(APP).await.expect("start app container");

	// Traefik keeps the ACME state of a resolver in `acme-dns-<id>.json`; the wildcard is in it
	// once the order is done.
	let state = data.join("traefik-acme/acme-dns-1.json");
	let mut issued = false;
	for _ in 0..90 {
		tokio::time::sleep(std::time::Duration::from_secs(1)).await;
		if std::fs::read_to_string(&state).is_ok_and(|s| s.contains("*.wild.test")) {
			issued = true;
			break;
		}
	}
	assert!(
		issued,
		"no wildcard in the resolver's storage. Traefik says:\n{}",
		container_logs(TRAEFIK_CONTAINER_NAME)
	);

	// Any single label under the base gets the wildcard, signed by pebble. Traefik writes the
	// storage before it loads the certificate, so it serves its default one for a moment.
	let mut shown = String::new();
	for _ in 0..60 {
		let out = std::process::Command::new("sh")
			.arg("-c")
			.arg(format!(
				"echo | openssl s_client -connect 127.0.0.1:{HTTPS_PORT} -servername foo.wild.test 2>/dev/null \
				| openssl x509 -noout -subject -issuer -ext subjectAltName"
			))
			.output()
			.unwrap();
		shown = String::from_utf8_lossy(&out.stdout).to_string();
		if shown.contains("*.wild.test") {
			break;
		}
		tokio::time::sleep(std::time::Duration::from_secs(1)).await;
	}
	assert!(shown.contains("*.wild.test"), "served certificate: {shown}");
	assert!(shown.contains("Pebble"), "issued by pebble: {shown}");

	let client = reqwest::Client::builder()
		.danger_accept_invalid_certs(true)
		.resolve(
			"foo.wild.test",
			std::net::SocketAddr::from(([127, 0, 0, 1], HTTPS_PORT)),
		)
		.build()
		.unwrap();
	let body = client
		.get(format!("https://foo.wild.test:{HTTPS_PORT}/"))
		.send()
		.await
		.expect("HTTPS request under the wildcard")
		.text()
		.await
		.unwrap();
	assert!(body.contains("hello-over-dns"), "got: {body:?}");
	assert!(
		!podman_cli(&["inspect", TRAEFIK_CONTAINER_NAME]).contains(PASSWORD)
			&& !podman_cli(&["inspect", TRAEFIK_CONTAINER_NAME]).contains(TSIG),
		"no provider secret is in the container's environment"
	);
}

/// Starts challtestsrv, pebble validating against it, and a webhook (basic auth) in front of it,
/// and stores provider 1 for `wild.test` pointing at the webhook. Returns pebble's CA file.
async fn start_webhook_infra(podman: &Podman, dir: &std::path::Path) -> std::path::PathBuf {
	clean();
	podman.ensure_network(NETWORK).await.unwrap();
	start_challtestsrv(NETWORK);
	let ca = start_pebble(dir, NETWORK, "challtestsrv:8053");
	build_hook(podman, dir, HookAuth::Basic).await;
	podman_cli(&[
		"run",
		"-d",
		"--name",
		HOOK,
		"--network",
		NETWORK,
		"--network-alias",
		"dnshook",
		"podkit-dns-hook:latest",
	]);
	agent::dns::put(
		dir,
		&DnsCredentials {
			id: 1,
			version: 1,
			zones: vec!["wild.test".to_owned()],
			config: DnsConfig::Webhook {
				url: "http://dnshook/cgi-bin".to_owned(),
			},
			secret: Some(DnsSecret::new(PASSWORD.to_owned())),
		},
	)
	.unwrap();
	ca
}

#[tokio::test]
#[ignore = "requires a live podman.sock, the traefik and pebble images, openssl and local test ports"]
async fn traefik_issues_a_wildcard_over_dns_from_a_webhook_provider() {
	let _guard = TRAEFIK.lock().await;
	let podman = connect();
	let data = tempfile::tempdir().unwrap();
	let ca = start_webhook_infra(&podman, data.path()).await;

	expect_wildcard(&podman, data.path(), &ingress_for(&ca, DnsKind::Webhook)).await;

	// The webhook is behind basic auth, so the calls prove the password came from its file.
	let calls = podman_cli(&["exec", HOOK, "cat", "/tmp/calls"]);
	assert!(
		calls.contains("present _acme-challenge.wild.test."),
		"the challenge is for the wildcard's base, published through the webhook: {calls}"
	);
	assert!(
		calls.contains("cleanup _acme-challenge.wild.test."),
		"the record is removed afterwards: {calls}"
	);
	clean();
}

#[tokio::test]
#[ignore = "requires a live podman.sock, the traefik, pebble and knot images, openssl and local test ports"]
async fn traefik_issues_a_wildcard_over_dns_from_an_rfc2136_provider() {
	let _guard = TRAEFIK.lock().await;
	let podman = connect();
	let data = tempfile::tempdir().unwrap();
	clean();
	podman.ensure_network(NETWORK).await.unwrap();

	start_knot(data.path(), NETWORK);
	let ca = start_pebble(data.path(), NETWORK, "knot:53");

	agent::dns::put(
		data.path(),
		&DnsCredentials {
			id: 1,
			version: 1,
			zones: vec!["wild.test".to_owned()],
			config: DnsConfig::Rfc2136 {
				server: "knot:53".to_owned(),
				key_name: "acme.".to_owned(),
				algorithm: "hmac-sha256".to_owned(),
			},
			secret: Some(DnsSecret::new(TSIG.to_owned())),
		},
	)
	.unwrap();

	expect_wildcard(&podman, data.path(), &ingress_for(&ca, DnsKind::Rfc2136)).await;
	clean();
}

/// Ten applications, each routed at `pr-<n>-web.wild.test` under the wildcard certificate that
/// covers it, as the previews of one application are. Returns the container names.
async fn start_previews(podman: &Podman) -> Vec<String> {
	common::build_busybox_app(podman, "podkit-dns-test:latest", "hello-preview").await;
	let names: Vec<String> = (1..=10).map(|n| format!("podkit-dns-pr-{n}")).collect();
	for (n, name) in (1..=10).zip(&names) {
		let service = format!("pr-{n}-web");
		let mut labels =
			common::routed_labels(&service, &[format!("{service}.127-0-0-1.sslip.io")], 8080);
		labels.extend(ingress::secure_routing_labels(
			&service,
			&[],
			&[DnsHost {
				host: format!("{service}.wild.test"),
				provider: 1,
				cert: Some("*.wild.test".to_owned()),
			}],
		));
		podman
			.create_container(ContainerSpec {
				name: name.clone(),
				image: "podkit-dns-test:latest".to_string(),
				network: NETWORK.to_string(),
				labels,
				..Default::default()
			})
			.await
			.expect("create preview container");
		podman.start(name).await.expect("start preview container");
	}
	names
}

/// Ten previews under one wildcard: each application has its own router, all of them name the
/// wildcard certificate, and Traefik orders it once. No order is made per host.
#[tokio::test]
#[ignore = "requires a live podman.sock, the traefik and pebble images, openssl and local test ports"]
async fn ten_previews_under_a_wildcard_cost_one_certificate() {
	let _guard = TRAEFIK.lock().await;
	let podman = connect();
	let data = tempfile::tempdir().unwrap();
	let ca = start_webhook_infra(&podman, data.path()).await;
	let config = ingress_for(&ca, DnsKind::Webhook);
	Box::pin(ingress::ensure_traefik(
		&podman,
		&config,
		&local_socket_path(),
		data.path(),
	))
	.await
	.expect("ensure_traefik");
	common::wait_for_traefik(HTTP_PORT).await;

	let names = start_previews(&podman).await;

	let state = data.path().join("traefik-acme/acme-dns-1.json");
	let mut issued = false;
	for _ in 0..90 {
		tokio::time::sleep(std::time::Duration::from_secs(1)).await;
		if std::fs::read_to_string(&state).is_ok_and(|s| s.contains("*.wild.test")) {
			issued = true;
			break;
		}
	}
	assert!(
		issued,
		"no wildcard issued. Traefik says:\n{}",
		container_logs(TRAEFIK_CONTAINER_NAME)
	);
	// Give a second order, were there going to be one, time to start.
	tokio::time::sleep(std::time::Duration::from_secs(15)).await;

	let stored: serde_json::Value =
		serde_json::from_str(&std::fs::read_to_string(&state).unwrap()).unwrap();
	let certificates = stored["le-dns-1"]["Certificates"].as_array().unwrap();
	assert_eq!(
		certificates.len(),
		1,
		"one certificate for ten previews: {stored}"
	);
	assert_eq!(certificates[0]["domain"]["main"], "*.wild.test");
	let calls = podman_cli(&["exec", HOOK, "cat", "/tmp/calls"]);
	assert_eq!(
		calls.lines().filter(|l| l.starts_with("present ")).count(),
		1,
		"the challenge is published once, for the one order: {calls}"
	);

	let client = reqwest::Client::builder()
		.danger_accept_invalid_certs(true)
		.resolve(
			"pr-1-web.wild.test",
			std::net::SocketAddr::from(([127, 0, 0, 1], HTTPS_PORT)),
		)
		.resolve(
			"pr-10-web.wild.test",
			std::net::SocketAddr::from(([127, 0, 0, 1], HTTPS_PORT)),
		)
		.build()
		.unwrap();
	for host in ["pr-1-web.wild.test", "pr-10-web.wild.test"] {
		let body = client
			.get(format!("https://{host}:{HTTPS_PORT}/"))
			.send()
			.await
			.expect("HTTPS request to a preview")
			.text()
			.await
			.unwrap();
		assert!(body.contains("hello-preview"), "{host}: {body:?}");
		let shown = std::process::Command::new("sh")
			.arg("-c")
			.arg(format!(
				"echo | openssl s_client -connect 127.0.0.1:{HTTPS_PORT} -servername {host} 2>/dev/null | openssl x509 -noout -issuer -ext subjectAltName"
			))
			.output()
			.unwrap();
		let shown = String::from_utf8_lossy(&shown.stdout).to_string();
		assert!(
			shown.contains("*.wild.test") && shown.contains("Pebble"),
			"{host}: {shown}"
		);
	}
	for name in &names {
		let _ = std::process::Command::new("podman")
			.args(["rm", "-f", "-t", "0", name])
			.output();
	}
	clean();
}

/// The root, `/api` (prefix stripped) and `/raw` (prefix kept) applications of `host`, proven by
/// provider 1. Returns the container names.
async fn start_path_apps(podman: &Podman, host: &str) -> Vec<String> {
	let route = |prefix: &str, strip: bool| PathRoute {
		host: host.to_owned(),
		prefix: prefix.to_owned(),
		strip,
		provider: Some(1),
		upstream_host: None,
	};
	common::build_busybox_app(podman, "podkit-path-root:latest", "root").await;
	common::build_busybox_app(podman, "podkit-path-api:latest", "api").await;
	common::build_busybox_app_at(podman, "podkit-path-raw:latest", "raw", "/raw").await;
	let apps = [
		("root", vec![]),
		("api", vec![route("/api", true)]),
		("raw", vec![route("/raw", false)]),
	];
	let mut names = Vec::new();
	for (service, paths) in &apps {
		let mut labels = common::routed_labels(service, &[], 8080);
		if *service == "root" {
			labels.extend(ingress::secure_routing_labels(
				service,
				&[],
				&[DnsHost {
					host: host.to_owned(),
					provider: 1,
					cert: None,
				}],
			));
		}
		labels.extend(ingress::path_labels(service, paths));
		let name = format!("podkit-path-{service}");
		podman
			.create_container(ContainerSpec {
				name: name.clone(),
				image: format!("podkit-path-{service}:latest"),
				network: NETWORK.to_string(),
				labels,
				..Default::default()
			})
			.await
			.expect("create app container");
		podman.start(&name).await.expect("start app container");
		names.push(name);
	}
	names
}

/// Three applications on one host: the root, `/api` (prefix stripped) and `/raw` (prefix kept).
/// The longest prefix answers, `/apix` is not under `/api`, and the stripped application sees
/// the path without its prefix.
#[tokio::test]
#[ignore = "requires a live podman.sock, the traefik and pebble images, openssl and local test ports"]
async fn applications_share_a_host_by_path() {
	let _guard = TRAEFIK.lock().await;
	let podman = connect();
	let data = tempfile::tempdir().unwrap();
	let ca = start_webhook_infra(&podman, data.path()).await;
	let config = ingress_for(&ca, DnsKind::Webhook);
	Box::pin(ingress::ensure_traefik(
		&podman,
		&config,
		&local_socket_path(),
		data.path(),
	))
	.await
	.expect("ensure_traefik");
	common::wait_for_traefik(HTTP_PORT).await;

	let host = "shared.wild.test";
	let names = start_path_apps(&podman, host).await;

	let client = reqwest::Client::builder()
		.danger_accept_invalid_certs(true)
		.resolve(
			host,
			std::net::SocketAddr::from(([127, 0, 0, 1], HTTPS_PORT)),
		)
		.build()
		.unwrap();
	let get = |path: &'static str| {
		let client = client.clone();
		async move {
			let response = client
				.get(format!("https://{host}:{HTTPS_PORT}{path}"))
				.send()
				.await
				.expect("HTTPS request");
			let status = response.status().as_u16();
			(status, response.text().await.unwrap().trim().to_owned())
		}
	};
	// The certificate takes a moment: wait for the first answer.
	let mut first = None;
	for _ in 0..90 {
		tokio::time::sleep(std::time::Duration::from_secs(1)).await;
		if let Ok(r) = client
			.get(format!("https://{host}:{HTTPS_PORT}/probe.txt"))
			.send()
			.await
			&& r.status().is_success()
		{
			first = Some(r.text().await.unwrap());
			break;
		}
	}
	assert_eq!(
		first.as_deref().map(str::trim),
		Some("root"),
		"no answer. Traefik says:\n{}\npebble says:\n{}\nthe hook was called:\n{}\ncontainers:\n{}",
		container_logs(TRAEFIK_CONTAINER_NAME),
		container_logs(PEBBLE),
		podman_cli(&["exec", HOOK, "sh", "-c", "cat /tmp/calls || true"]),
		podman_cli(&["ps", "-a", "--format", "{{.Names}} {{.Status}}"])
	);
	assert_eq!(get("/api/probe.txt").await, (200, "api".to_owned()));
	assert_eq!(
		get("/api").await,
		(200, "api".to_owned()),
		"the prefix itself, stripped to /"
	);
	assert_eq!(get("/raw/probe.txt").await, (200, "raw".to_owned()), "kept");
	let (status, body) = get("/apix/probe.txt").await;
	assert_eq!(status, 404, "/apix is not under /api");
	assert_ne!(body, "api");
	for name in &names {
		let _ = std::process::Command::new("podman")
			.args(["rm", "-f", "-t", "0", name])
			.output();
	}
	clean();
}

/// The `www` redirect over TLS: Traefik gets a certificate for the other spelling of a custom
/// domain (pebble, with its validation off: this is about what is served, the proofs are tested
/// above), and a request to it is sent to the domain with its path and query, on the HTTPS port.
/// Deployed through the agent's own route, like an application.
#[tokio::test]
#[ignore = "requires a live podman.sock, the traefik and pebble images and local test ports"]
#[allow(
	clippy::too_many_lines,
	reason = "one deploy and its requests, read top to bottom"
)]
async fn www_redirect_sends_the_other_spelling_to_the_domain_over_tls() {
	use std::sync::Arc;

	use agent::supervisor::Supervisor;
	use agent::{Ctx, routes};
	use proto::{AccessRules, DeploySpec, Event, Routing, Source, Strategy, WwwRedirect};

	let _guard = TRAEFIK.lock().await;
	let podman = connect();
	let data = tempfile::tempdir().unwrap();
	clean();
	podman.ensure_network(NETWORK).await.unwrap();
	start_challtestsrv(NETWORK);
	let ca = start_pebble_with(
		data.path(),
		NETWORK,
		"challtestsrv:8053",
		&["PEBBLE_VA_ALWAYS_VALID=1"],
	);
	common::build_busybox_app(&podman, "podkit-www-test:latest", "www-app").await;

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
		service: "app-78".to_string(),
		instance_id: 1,
		source: Source::Image {
			reference: "podkit-www-test:latest".to_string(),
			pull: false,
			auth: None,
		},
		env: vec![],
		command: None,
		container_port: Some(8080),
		routing: Some(Routing {
			http_hosts: vec![],
			https_hosts: vec!["shop.example.test".to_string()],
			dns_hosts: vec![],
			paths: vec![],
			www: vec![WwwRedirect {
				from: "www.shop.example.test".to_string(),
				to: "shop.example.test".to_string(),
			}],
			https_port: Some(HTTPS_PORT),
			edge_hosts: Vec::new(),
			tunnel_hosts: Vec::new(),
			request_log: false,
			access: Some(AccessRules {
				redirect_www: true,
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
		ingress: Ingress {
			http_port: HTTP_PORT,
			https_port: HTTPS_PORT,
			acme_email: Some("test@podkit.dev".to_string()),
			proxy: Proxy::Traefik,
			acme_directory: Some("https://pebble:14000/dir".to_string()),
			acme_ca_file: Some(ca.to_str().unwrap().to_string()),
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

	let mut builder = reqwest::Client::builder()
		.danger_accept_invalid_certs(true)
		.redirect(reqwest::redirect::Policy::none());
	for host in ["shop.example.test", "www.shop.example.test"] {
		builder = builder.resolve(
			host,
			std::net::SocketAddr::from(([127, 0, 0, 1], HTTPS_PORT)),
		);
	}
	let client = builder.build().unwrap();
	let mut redirected = None;
	for _ in 0..90 {
		tokio::time::sleep(std::time::Duration::from_secs(1)).await;
		if let Ok(r) = client
			.get(format!(
				"https://www.shop.example.test:{HTTPS_PORT}/cart?x=1"
			))
			.send()
			.await
			&& r.status().as_u16() != 404
		{
			redirected = Some(r);
			break;
		}
	}
	let redirected = redirected.unwrap_or_else(|| {
		panic!(
			"no answer on the other spelling. Traefik says:\n{}",
			container_logs(TRAEFIK_CONTAINER_NAME)
		)
	});
	assert_eq!(redirected.status().as_u16(), 301);
	assert_eq!(
		redirected.headers()["location"],
		format!("https://shop.example.test:{HTTPS_PORT}/cart?x=1")
	);
	// The domain itself serves the application, with a certificate from the same CA.
	let served = client
		.get(format!("https://shop.example.test:{HTTPS_PORT}/"))
		.send()
		.await
		.expect("the domain answers over TLS")
		.text()
		.await
		.unwrap();
	assert!(served.contains("www-app"), "{served:?}");
	// Traefik answers with its default certificate until the other spelling's is issued.
	let mut shown = String::new();
	for _ in 0..90 {
		let out = std::process::Command::new("sh")
			.arg("-c")
			.arg(format!(
				"echo | openssl s_client -connect 127.0.0.1:{HTTPS_PORT} -servername www.shop.example.test 2>/dev/null | openssl x509 -noout -issuer -ext subjectAltName"
			))
			.output()
			.unwrap();
		shown = String::from_utf8_lossy(&out.stdout).to_string();
		if shown.contains("Pebble") {
			break;
		}
		tokio::time::sleep(std::time::Duration::from_secs(1)).await;
	}
	assert!(
		shown.contains("www.shop.example.test") && shown.contains("Pebble"),
		"a certificate of its own for the other spelling: {shown}"
	);
	let _ = std::process::Command::new("podman")
		.args(["rm", "-f", "-t", "0", "podkit-app-78-1"])
		.output();
	clean();
}
