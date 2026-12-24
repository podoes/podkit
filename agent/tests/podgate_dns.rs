//! Proves a wildcard certificate over DNS-01 through podgate: the provider configuration and the
//! daemon environment podkit renders for a provider make the real podgate image publish the TXT
//! record by a TSIG-signed RFC 2136 update of a Knot name server, pebble validate it against
//! that server, and the daemon serve the wildcard.
//!
//! The daemon and the provider are started here with the settings `agent::podgate` renders, under
//! names and a network of their own, so that a running podkit-podgate is never touched. The
//! route is the Docker labels the deployer renders for a wildcard (`podgate.tls.challenge=dns-01`
//! among them), read by the provider's Docker source.
//!
//! Nothing reaches Let's Encrypt: the ingress names pebble as the ACME directory. Binds local
//! test ports and needs the podgate, pebble and Knot images and `openssl`.
//!
//! Run explicitly: `cargo test -p agent --test podgate_dns -- --ignored --test-threads=1`.

mod common;

use agent::ingress;
use agent::podgate::{self, PODGATE_IMAGE};
use agent::podman::local_socket_path;
use common::{
	CHALLTESTSRV, HOOK, HookAuth, KNOT, PASSWORD, PEBBLE, TSIG, build_hook, container_logs,
	podman_cli, start_challtestsrv, start_knot, start_pebble,
};
use proto::{DnsConfig, DnsCredentials, DnsResolver, DnsSecret, Ingress, Proxy};

const NETWORK: &str = "podkit-env-dnstest";
const DAEMON: &str = "podkit-test-pg-daemon";
const PROVIDER: &str = "podkit-test-pg-provider";
const APP: &str = "podkit-test-pg-app";
const HTTP_PORT: u16 = 18380;
const HTTPS_PORT: u16 = 18381;

fn clean() {
	for name in [PROVIDER, DAEMON, APP, PEBBLE, KNOT, CHALLTESTSRV, HOOK] {
		let _ = std::process::Command::new("podman")
			.args(["rm", "-f", "-t", "0", name])
			.output();
	}
	let _ = std::process::Command::new("podman")
		.args(["network", "rm", "-f", NETWORK])
		.output();
}

fn ip_of(container: &str) -> String {
	podman_cli(&[
		"inspect",
		"-f",
		&format!("{{{{(index .NetworkSettings.Networks \"{NETWORK}\").IPAddress}}}}"),
		container,
	])
}

/// The ingress of the test proxy, naming provider 1 of `creds`.
fn ingress_for(ca: &std::path::Path, creds: &DnsCredentials) -> Ingress {
	Ingress {
		http_port: HTTP_PORT,
		https_port: HTTPS_PORT,
		acme_email: Some("test@podkit.dev".to_string()),
		proxy: Proxy::Podgate,
		acme_directory: Some("https://pebble:14000/dir".to_string()),
		acme_ca_file: Some(ca.to_str().unwrap().to_string()),
		dns: vec![DnsResolver {
			id: 1,
			kind: creds.config.kind(),
			zones: vec!["wild.test".to_owned()],
			version: 1,
		}],
		private: None,
	}
}

/// Writes what the provider reads under `root`: the configuration podkit renders for `ingress`
/// and the skew key. `check_resolver` is the DNS server (`ip:port`) the provider
/// asks to confirm a record: a private zone has no NS records to find, a public one needs
/// nothing.
fn write_settings(
	root: &std::path::Path,
	data: &std::path::Path,
	ingress: &Ingress,
	kind: &str,
	check_resolver: &str,
) {
	agent::dns::check(data, &ingress.dns).expect("the files match the resolver");
	let dns = podgate::resolve_dns(data, ingress).expect("podgate takes the provider");
	let mut config = podgate::provider_config(ingress, &dns);
	assert!(config.contains(&format!(
		"[[acme.dns]]\nzone = \"wild.test\"\nkind = \"{kind}\""
	)));
	config = config.replace(
		"zone = \"wild.test\"\n",
		&format!("zone = \"wild.test\"\ncheck_resolvers = [\"{check_resolver}\"]\n"),
	);
	std::fs::create_dir_all(root.join("run")).unwrap();
	std::fs::create_dir_all(root.join("provider")).unwrap();
	let skew = root.join("provider/skew.key");
	std::fs::write(
		&skew,
		"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
	)
	.unwrap();
	std::fs::set_permissions(&skew, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
	std::fs::write(root.join("provider.toml"), &config).unwrap();
}

/// The labels the deployer puts on a container whose application has the wildcard `*.wild.test`
/// proven by provider 1, on a podgate server.
fn wildcard_labels() -> Vec<(String, String)> {
	let routing = proto::Routing {
		http_hosts: Vec::new(),
		https_hosts: Vec::new(),
		dns_hosts: vec![proto::DnsHost {
			host: "*.wild.test".to_owned(),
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
	let mut labels = ingress::routing_labels("app-1", &["app.127-0-0-1.sslip.io".to_owned()], 8080);
	labels.extend(ingress::secure_routing_labels(
		"app-1",
		&routing.https_hosts,
		&routing.dns_hosts,
	));
	ingress::adapt_labels_for_podgate(&mut labels, &routing);
	labels.push(("podgate.revision".to_owned(), "d-1".to_owned()));
	labels
}

/// Starts the daemon and the provider the way `agent::podgate` does, from what it renders.
fn start_podgate(
	root: &std::path::Path,
	data: &std::path::Path,
	ca: &std::path::Path,
	ingress: &Ingress,
) {
	let zones = podgate::acme_dns_zones(ingress).expect("the daemon is told the zones");
	podman_cli(&[
		"run",
		"-d",
		"--name",
		DAEMON,
		"--network",
		NETWORK,
		"--user",
		"0:0",
		"-p",
		&format!("{HTTP_PORT}:8080"),
		"-p",
		&format!("{HTTPS_PORT}:8443"),
		"-e",
		"NODE_NAME=podkit",
		"-e",
		"PROXY_TLS_ADDR=0.0.0.0:8443",
		"-e",
		"ACME_CA_FILE=/acme-ca.pem",
		"-e",
		&format!("ACME_DNS_ZONES={zones}"),
		"-v",
		&format!("{}:/run/podgate", root.join("run").display()),
		"-v",
		&format!("{}:/acme-ca.pem:ro", ca.display()),
		PODGATE_IMAGE,
	]);
	podman_cli(&[
		"run",
		"-d",
		"--name",
		PROVIDER,
		"--network",
		NETWORK,
		"--user",
		"0:0",
		"--entrypoint",
		"/usr/local/bin/podgate-provider",
		"-v",
		&format!("{}:/var/run/docker.sock", local_socket_path()),
		"-v",
		&format!("{}:/run/podgate", root.join("run").display()),
		"-v",
		&format!(
			"{}:/var/lib/podgate-provider",
			root.join("provider").display()
		),
		"-v",
		&format!(
			"{}:/etc/podgate/provider.toml:ro",
			root.join("provider.toml").display()
		),
		"-v",
		&agent::dns::secret_bind(data, 1),
		PODGATE_IMAGE,
		"run",
		"--config",
		"/etc/podgate/provider.toml",
	]);
}

/// The certificate the daemon serves for a name under the wildcard, once it is the wildcard.
async fn wait_for_wildcard() -> String {
	let mut shown = String::new();
	for _ in 0..120 {
		tokio::time::sleep(std::time::Duration::from_secs(1)).await;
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
	}
	shown
}

/// Runs podgate with what podkit renders for `creds` (provider 1) and waits for pebble's wildcard
/// to be served. `secret` must appear nowhere it should not.
async fn expect_wildcard(
	data: &tempfile::TempDir,
	ca: &std::path::Path,
	creds: DnsCredentials,
	check_resolver: &str,
	secret: &str,
) {
	let root = data.path().join("podgate");
	common::build_busybox_app(
		&agent::podman::Podman::connect(&local_socket_path()).expect("connect to podman.sock"),
		"podkit-dns-test:latest",
		"hello-over-dns",
	)
	.await;
	let mut run = vec![
		"run".to_owned(),
		"-d".to_owned(),
		"--name".to_owned(),
		APP.to_owned(),
		"--network".to_owned(),
		NETWORK.to_owned(),
	];
	for (key, value) in wildcard_labels() {
		run.push("-l".to_owned());
		run.push(format!("{key}={value}"));
	}
	run.push("podkit-dns-test:latest".to_owned());
	podman_cli(&run.iter().map(String::as_str).collect::<Vec<_>>());
	agent::dns::put(data.path(), &creds).unwrap();
	let ingress = ingress_for(ca, &creds);
	let kind = match creds.config.kind() {
		proto::DnsKind::Rfc2136 => "rfc2136",
		proto::DnsKind::Webhook => "webhook",
	};
	write_settings(&root, data.path(), &ingress, kind, check_resolver);
	start_podgate(&root, data.path(), ca, &ingress);

	let shown = wait_for_wildcard().await;
	let logs = format!(
		"provider:\n{}\ndaemon:\n{}\nknot:\n{}",
		container_logs(PROVIDER),
		container_logs(DAEMON),
		container_logs(KNOT)
	);
	assert!(
		shown.contains("*.wild.test") && shown.contains("Pebble"),
		"served certificate: {shown}\n{logs}"
	);
	for container in [DAEMON, PROVIDER] {
		assert!(
			!podman_cli(&["inspect", container]).contains(secret),
			"{container}: the secret is not in its environment"
		);
	}
	assert!(!logs.contains(secret), "the secret is in no log");
	assert!(
		!std::fs::read_to_string(root.join("provider.toml"))
			.unwrap()
			.contains(secret),
		"the secret is in no configuration"
	);
}

#[tokio::test]
#[ignore = "requires a live podman.sock, the podgate, pebble and knot images, openssl and local test ports"]
async fn podgate_issues_a_wildcard_over_dns_from_an_rfc2136_provider() {
	let data = tempfile::tempdir().unwrap();
	clean();
	podman_cli(&["network", "create", NETWORK]);
	start_knot(data.path(), NETWORK);
	let ca = start_pebble(data.path(), NETWORK, "knot:53");
	let creds = DnsCredentials {
		id: 1,
		version: 1,
		zones: vec!["wild.test".to_owned()],
		config: DnsConfig::Rfc2136 {
			server: "knot:53".to_owned(),
			key_name: "acme.".to_owned(),
			algorithm: "hmac-sha256".to_owned(),
		},
		secret: Some(DnsSecret::new(TSIG.to_owned())),
	};
	let knot = format!("{}:53", ip_of(KNOT));
	expect_wildcard(&data, &ca, creds, &knot, TSIG).await;
	clean();
}

/// podgate calls a webhook with `Authorization: Bearer <token>`, where Traefik's `httpreq` sends
/// basic auth: the same stored secret serves as either.
#[tokio::test]
#[ignore = "requires a live podman.sock, the podgate and pebble images, openssl and local test ports"]
async fn podgate_issues_a_wildcard_over_dns_from_a_webhook_provider() {
	let data = tempfile::tempdir().unwrap();
	clean();
	podman_cli(&["network", "create", NETWORK]);
	start_challtestsrv(NETWORK);
	let ca = start_pebble(data.path(), NETWORK, "challtestsrv:8053");
	let podman =
		agent::podman::Podman::connect(&local_socket_path()).expect("connect to podman.sock");
	build_hook(&podman, data.path(), HookAuth::Bearer).await;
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
	let creds = DnsCredentials {
		id: 1,
		version: 1,
		zones: vec!["wild.test".to_owned()],
		config: DnsConfig::Webhook {
			url: "http://dnshook/cgi-bin".to_owned(),
		},
		secret: Some(DnsSecret::new(PASSWORD.to_owned())),
	};
	let challtestsrv = format!("{}:8053", ip_of(CHALLTESTSRV));
	expect_wildcard(&data, &ca, creds, &challtestsrv, PASSWORD).await;

	let calls = podman_cli(&["exec", HOOK, "cat", "/tmp/calls"]);
	assert!(
		calls.contains("present _acme-challenge.wild.test.")
			&& calls.contains("cleanup _acme-challenge.wild.test."),
		"the token was accepted and the record published and removed: {calls}"
	);
	assert!(!calls.contains("denied"), "{calls}");
	clean();
}
