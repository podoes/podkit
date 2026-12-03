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
	podman_cli, start_challtestsrv, start_knot, start_pebble,
};
use proto::{DnsConfig, DnsCredentials, DnsHost, DnsKind, DnsResolver, DnsSecret, Ingress, Proxy};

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
	] {
		let _ = std::process::Command::new("podman")
			.args(["rm", "-f", "-t", "0", name])
			.output();
	}
}

fn connect() -> Podman {
	// reqwest is built with `rustls-no-provider`.
	let _ = rustls::crypto::ring::default_provider().install_default();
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

	common::build_busybox_app(podman, "podkit-dns-test:latest", "hello-over-dns").await;
	let mut labels =
		ingress::routing_labels("dns-app", &["dns-app.127-0-0-1.sslip.io".into()], 8080);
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

	// Any single label under the base gets the wildcard, signed by pebble.
	let shown = std::process::Command::new("sh")
		.arg("-c")
		.arg(format!(
			"echo | openssl s_client -connect 127.0.0.1:{HTTPS_PORT} -servername foo.wild.test 2>/dev/null \
			| openssl x509 -noout -subject -issuer -ext subjectAltName"
		))
		.output()
		.unwrap();
	let shown = String::from_utf8_lossy(&shown.stdout).to_string();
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
			ingress::routing_labels(&service, &[format!("{service}.127-0-0-1.sslip.io")], 8080);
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
