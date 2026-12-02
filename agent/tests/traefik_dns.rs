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
use proto::{DnsConfig, DnsCredentials, DnsHost, DnsKind, DnsResolver, DnsSecret, Ingress, Proxy};

const HTTP_PORT: u16 = 18280;
const HTTPS_PORT: u16 = 18281;
const CHALLTESTSRV: &str = "podkit-test-challtestsrv";
const CHALLTESTSRV_IMAGE: &str = "ghcr.io/letsencrypt/pebble-challtestsrv:latest";
const PEBBLE: &str = "podkit-test-pebble-dns";
const PEBBLE_IMAGE: &str = "ghcr.io/letsencrypt/pebble:latest";
const HOOK: &str = "podkit-test-dnshook";
const KNOT: &str = "podkit-test-knot";
const KNOT_IMAGE: &str = "docker.io/cznic/knot:latest";
/// base64 of "podkit-tsig-secret-for-the-test", the TSIG key of the Knot zone.
const TSIG: &str = "cG9ka2l0LXRzaWctc2VjcmV0LWZvci10aGUtdGVzdA==";

/// The tests share the proxy container and its host ports.
static TRAEFIK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
const APP: &str = "podkit-dns-test-1";
const PASSWORD: &str = "hunter2-webhook-password";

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

/// Everything a container wrote, stdout and stderr (Traefik logs to stderr).
fn container_logs(name: &str) -> String {
	let out = std::process::Command::new("podman")
		.args(["logs", name])
		.output()
		.expect("run podman");
	format!(
		"{}{}",
		String::from_utf8_lossy(&out.stdout),
		String::from_utf8_lossy(&out.stderr)
	)
}

/// The webhook lego's `httpreq` solver talks to, standing in for a DNS provider's API. busybox
/// `httpd` with HTTP basic auth (user `podkit`, the secret as password) in front of a CGI script
/// that publishes the record in challtestsrv, whose DNS server pebble validates against, and
/// logs each call to `/tmp/calls`.
async fn build_hook(podman: &Podman, dir: &std::path::Path) {
	let script = "#!/bin/sh\n\
		action=\"${SCRIPT_NAME##*/}\"\n\
		body=$(head -c \"$CONTENT_LENGTH\")\n\
		fqdn=$(echo \"$body\" | sed 's/.*\"fqdn\":\"\\([^\"]*\\)\".*/\\1/')\n\
		value=$(echo \"$body\" | sed 's/.*\"value\":\"\\([^\"]*\\)\".*/\\1/')\n\
		echo \"$action $fqdn\" >> /tmp/calls\n\
		json='Content-Type: application/json'\n\
		if [ \"$action\" = present ]; then\n\
		wget -q -O- --header \"$json\" --post-data \"{\\\"host\\\":\\\"$fqdn\\\",\\\"value\\\":\\\"$value\\\"}\" http://challtestsrv:8055/set-txt\n\
		else\n\
		wget -q -O- --header \"$json\" --post-data \"{\\\"host\\\":\\\"$fqdn\\\"}\" http://challtestsrv:8055/clear-txt\n\
		fi\n\
		printf 'Content-Type: text/plain\\r\\n\\r\\nok\\n'\n";
	let src = dir.join("hook");
	std::fs::create_dir_all(&src).unwrap();
	std::fs::write(src.join("present"), script).unwrap();
	std::fs::write(src.join("httpd.conf"), format!("/:podkit:{PASSWORD}\n")).unwrap();
	std::fs::write(
		src.join("Dockerfile"),
		"FROM docker.io/library/busybox:1.36\n\
		RUN mkdir -p /www/cgi-bin\n\
		COPY present /www/cgi-bin/present\n\
		COPY httpd.conf /etc/httpd.conf\n\
		RUN chmod 755 /www/cgi-bin/present && cp /www/cgi-bin/present /www/cgi-bin/cleanup\n\
		CMD [\"httpd\", \"-f\", \"-p\", \"80\", \"-h\", \"/www\", \"-c\", \"/etc/httpd.conf\"]\n",
	)
	.unwrap();
	let tar = dir.join("hook.tar");
	common::directory_tar(&src, &tar);
	common::build(podman, "podkit-dns-hook:latest", "Dockerfile", &tar).await;
}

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

/// Starts pebble on the proxy network as `pebble`, validating DNS-01 against `dns_server`, and
/// returns the path of its root CA file.
fn start_pebble(dir: &std::path::Path, dns_server: &str) -> std::path::PathBuf {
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
		NETWORK,
		"--network-alias",
		"pebble",
		"-e",
		"PEBBLE_VA_NOSLEEP=1",
		PEBBLE_IMAGE,
		"-dnsserver",
		dns_server,
	]);
	ca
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

#[tokio::test]
#[ignore = "requires a live podman.sock, the traefik and pebble images, openssl and local test ports"]
async fn traefik_issues_a_wildcard_over_dns_from_a_webhook_provider() {
	let _guard = TRAEFIK.lock().await;
	let podman = connect();
	let data = tempfile::tempdir().unwrap();
	clean();
	podman.ensure_network(NETWORK).await.unwrap();

	podman_cli(&["pull", "-q", CHALLTESTSRV_IMAGE]);
	podman_cli(&[
		"run",
		"-d",
		"--name",
		CHALLTESTSRV,
		"--network",
		NETWORK,
		"--network-alias",
		"challtestsrv",
		CHALLTESTSRV_IMAGE,
		"-http01",
		"",
		"-https01",
		"",
		"-tlsalpn01",
		"",
		"-doh",
		"",
	]);
	let ca = start_pebble(data.path(), "challtestsrv:8053");

	build_hook(&podman, data.path()).await;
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
		data.path(),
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

	// A name server for wild.test that takes dynamic updates signed with the TSIG key `acme.`
	// and nothing else.
	podman_cli(&["pull", "-q", KNOT_IMAGE]);
	let conf = data.path().join("knot.conf");
	std::fs::write(
		&conf,
		format!(
			"server:\n    listen: 0.0.0.0@53\n\
			key:\n  - id: acme.\n    algorithm: hmac-sha256\n    secret: {TSIG}\n\
			acl:\n  - id: acme_update\n    key: acme.\n    action: update\n\
			zone:\n  - domain: wild.test\n    storage: /storage\n    file: wild.test.zone\n    acl: acme_update\n"
		),
	)
	.unwrap();
	let zone = data.path().join("wild.test.zone");
	std::fs::write(
		&zone,
		"$ORIGIN wild.test.\n$TTL 60\n\
		@ SOA ns.wild.test. admin.wild.test. 1 3600 600 86400 60\n\
		@ NS ns.wild.test.\nns A 127.0.0.1\n",
	)
	.unwrap();
	podman_cli(&[
		"create",
		"--name",
		KNOT,
		"--network",
		NETWORK,
		"--network-alias",
		"knot",
		KNOT_IMAGE,
		"knotd",
		"-c",
		"/config/knot.conf",
	]);
	podman_cli(&[
		"cp",
		conf.to_str().unwrap(),
		&format!("{KNOT}:/config/knot.conf"),
	]);
	podman_cli(&[
		"cp",
		zone.to_str().unwrap(),
		&format!("{KNOT}:/storage/wild.test.zone"),
	]);
	podman_cli(&["start", KNOT]);
	let ca = start_pebble(data.path(), "knot:53");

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
