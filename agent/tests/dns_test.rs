//! The provider test against what a provider really talks to: a Knot name server (an
//! implementation of RFC 2136 and TSIG that is not ours) for RFC 2136, and a webhook that checks
//! its caller's credentials, for both proxies. Knot is read with `kdig`, so that "no record left
//! behind" is not our own parser's word.
//!
//! Binds 127.0.0.1:15353 and needs the Knot image. Run explicitly:
//! `cargo test -p agent --test dns_test -- --ignored --test-threads=1`.

mod common;

use std::sync::{Arc, Mutex};

use agent::dns;
use axum::Router;
use axum::http::{HeaderMap, StatusCode};
use common::{KNOT, TSIG, podman_cli, start_knot_published};
use proto::{
	DnsConfig, DnsCredentials, DnsSecret, DnsTestReport, DnsTestRequest, DnsTestStatus,
	DnsTestStepKind, Proxy,
};

const PORT: u16 = 15353;
const RECORD: &str = "_acme-challenge-podkit-test.wild.test";

fn clean() {
	let _ = std::process::Command::new("podman")
		.args(["rm", "-f", "-t", "0", KNOT])
		.output();
}

fn client() -> reqwest::Client {
	#[allow(deprecated)]
	let _ = rustls::crypto::ring::default_provider().install_default();
	reqwest::Client::new()
}

fn provider(dir: &std::path::Path, config: DnsConfig, secret: Option<&str>, zone: &str) {
	dns::put(
		dir,
		&DnsCredentials {
			id: 1,
			version: 1,
			zones: vec![zone.to_owned()],
			config,
			secret: secret.map(|s| DnsSecret::new(s.to_owned())),
		},
	)
	.unwrap();
}

fn rfc2136(server: &str, key: &str, algorithm: &str) -> DnsConfig {
	DnsConfig::Rfc2136 {
		server: server.to_owned(),
		key_name: key.to_owned(),
		algorithm: algorithm.to_owned(),
	}
}

async fn test(dir: &std::path::Path, zone: &str, proxy: Proxy) -> DnsTestReport {
	agent::dns_test::run(
		dir,
		&client(),
		1,
		&DnsTestRequest {
			zone: zone.to_owned(),
			proxy,
		},
		false,
	)
	.await
	.expect("the provider is held")
}

fn status(report: &DnsTestReport, kind: DnsTestStepKind) -> DnsTestStatus {
	report
		.steps
		.iter()
		.find(|s| s.step == kind)
		.unwrap_or_else(|| panic!("no {kind:?} step in {report:#?}"))
		.status
}

fn detail(report: &DnsTestReport, kind: DnsTestStepKind) -> &str {
	&report.steps.iter().find(|s| s.step == kind).unwrap().detail
}

/// What Knot itself answers for the test name.
fn kdig() -> String {
	podman_cli(&[
		"exec",
		KNOT,
		"kdig",
		"@127.0.0.1",
		RECORD,
		"TXT",
		"+short",
		"+tcp",
	])
}

#[tokio::test]
#[allow(clippy::too_many_lines, reason = "one Knot start serves every case")]
#[ignore = "requires a live podman.sock, the Knot image and local port 15353"]
async fn the_test_publishes_reads_and_removes_a_record_on_a_real_name_server() {
	clean();
	let data = tempfile::tempdir().unwrap();
	start_knot_published(data.path(), PORT);
	let server = format!("127.0.0.1:{PORT}");
	let wait = std::time::Instant::now();
	while std::net::TcpStream::connect(&server).is_err() {
		assert!(wait.elapsed().as_secs() < 30, "knot did not start");
		std::thread::sleep(std::time::Duration::from_millis(250));
	}
	std::thread::sleep(std::time::Duration::from_secs(1));
	let dir = tempfile::tempdir().unwrap();

	// A working provider: every step passes and Knot holds nothing afterwards.
	provider(
		dir.path(),
		rfc2136(&server, "acme.", "hmac-sha256"),
		Some(TSIG),
		"wild.test",
	);
	let report = test(dir.path(), "wild.test", Proxy::Traefik).await;
	assert!(report.ok() && !report.left_behind, "{report:#?}");
	assert_eq!(report.record, RECORD);
	assert_eq!(report.steps.len(), 5, "{report:#?}");
	assert!(report.steps.iter().all(|s| s.status == DnsTestStatus::Ok));
	assert_eq!(
		kdig(),
		"",
		"Knot still holds a record the test said it removed"
	);

	// A zone below the real one: the zone is found from the server's SOA.
	provider(
		dir.path(),
		rfc2136(&server, "acme.", "hmac-sha256"),
		Some(TSIG),
		"sub.wild.test",
	);
	let report = test(dir.path(), "sub.wild.test", Proxy::Traefik).await;
	assert!(report.ok(), "{report:#?}");
	assert!(detail(&report, DnsTestStepKind::Zone).ends_with("serves the zone wild.test"));
	assert_eq!(
		podman_cli(&[
			"exec",
			KNOT,
			"kdig",
			"@127.0.0.1",
			"_acme-challenge-podkit-test.sub.wild.test",
			"TXT",
			"+short",
			"+tcp"
		]),
		""
	);

	// A wrong secret: Knot refuses the signature, and the test says that.
	let wrong = "d3JvbmctdHNpZy1zZWNyZXQ=";
	provider(
		dir.path(),
		rfc2136(&server, "acme.", "hmac-sha256"),
		Some(wrong),
		"wild.test",
	);
	let report = test(dir.path(), "wild.test", Proxy::Traefik).await;
	assert!(!report.ok() && !report.left_behind, "{report:#?}");
	assert_eq!(status(&report, DnsTestStepKind::Zone), DnsTestStatus::Ok);
	assert_eq!(
		status(&report, DnsTestStepKind::Publish),
		DnsTestStatus::Failed
	);
	assert!(
		detail(&report, DnsTestStepKind::Publish).contains("rejected the signature"),
		"{report:#?}"
	);
	assert_eq!(
		status(&report, DnsTestStepKind::Remove),
		DnsTestStatus::Skipped
	);
	assert_eq!(kdig(), "");

	// A key the server does not know.
	provider(
		dir.path(),
		rfc2136(&server, "other.", "hmac-sha256"),
		Some(TSIG),
		"wild.test",
	);
	let report = test(dir.path(), "wild.test", Proxy::Traefik).await;
	assert!(
		detail(&report, DnsTestStepKind::Publish).contains("did not accept the key other:"),
		"{report:#?}"
	);

	// The right key under another algorithm is a bad signature too.
	provider(
		dir.path(),
		rfc2136(&server, "acme.", "hmac-sha512"),
		Some(TSIG),
		"wild.test",
	);
	let report = test(dir.path(), "wild.test", Proxy::Traefik).await;
	assert_eq!(
		status(&report, DnsTestStepKind::Publish),
		DnsTestStatus::Failed,
		"{report:#?}"
	);

	// A server nobody listens on.
	provider(
		dir.path(),
		rfc2136("127.0.0.1:1", "acme.", "hmac-sha256"),
		Some(TSIG),
		"wild.test",
	);
	let report = test(dir.path(), "wild.test", Proxy::Traefik).await;
	assert_eq!(
		status(&report, DnsTestStepKind::Zone),
		DnsTestStatus::Failed
	);
	assert!(
		detail(&report, DnsTestStepKind::Zone).starts_with("cannot connect to 127.0.0.1:1"),
		"{report:#?}"
	);

	// A zone the server does not hold.
	provider(
		dir.path(),
		rfc2136(&server, "acme.", "hmac-sha256"),
		Some(TSIG),
		"elsewhere.test",
	);
	let report = test(dir.path(), "elsewhere.test", Proxy::Traefik).await;
	assert_eq!(
		status(&report, DnsTestStepKind::Zone),
		DnsTestStatus::Failed,
		"{report:#?}"
	);
	assert!(
		detail(&report, DnsTestStepKind::Zone).contains("does not serve this zone")
			|| detail(&report, DnsTestStepKind::Zone).contains("holds no zone"),
		"{report:#?}"
	);
	assert_eq!(kdig(), "");
	clean();
}

/// What the webhook of the tests does with a call whose credential is right.
#[derive(Clone, Copy, PartialEq)]
enum Mode {
	/// Answers 200 and writes nothing.
	Nothing,
	/// Writes the record to Knot on `present` and removes it on `cleanup`.
	Real,
	/// Writes on `present`, and answers 200 to `cleanup` without removing.
	KeepOnCleanup,
}

/// Adds or removes a TXT record in Knot with Knot's own `knsupdate`.
fn knsupdate(add: bool, fqdn: &str, value: &str) {
	use std::io::Write;
	let line = if add {
		format!("update add {fqdn} 60 TXT \"{value}\"")
	} else {
		format!("update delete {fqdn} TXT \"{value}\"")
	};
	let mut child = std::process::Command::new("podman")
		.args([
			"exec",
			"-i",
			KNOT,
			"knsupdate",
			"-y",
			&format!("hmac-sha256:acme.:{TSIG}"),
		])
		.stdin(std::process::Stdio::piped())
		.spawn()
		.expect("run knsupdate");
	child
		.stdin
		.take()
		.unwrap()
		.write_all(format!("server 127.0.0.1 53\nzone wild.test\n{line}\nsend\n").as_bytes())
		.unwrap();
	assert!(child.wait().unwrap().success(), "knsupdate {line}");
}

type Calls = Arc<Mutex<Vec<String>>>;

/// A webhook that answers `present` and `cleanup` only for the credential `expect`, acts on them
/// as `mode` says, and keeps what it was asked.
async fn hook(expect: &'static str, mode: Arc<Mutex<Mode>>) -> (String, Calls) {
	let calls = Arc::new(Mutex::new(Vec::new()));
	let seen = Arc::clone(&calls);
	let handler = move |axum::extract::Path(action): axum::extract::Path<String>,
	                    headers: HeaderMap,
	                    axum::Json(body): axum::Json<serde_json::Value>| {
		let (seen, mode) = (Arc::clone(&seen), Arc::clone(&mode));
		async move {
			let auth = headers
				.get("authorization")
				.and_then(|v| v.to_str().ok())
				.unwrap_or_default()
				.to_owned();
			if auth != expect {
				seen.lock().unwrap().push(format!("{action} denied"));
				return StatusCode::UNAUTHORIZED;
			}
			let fqdn = body["fqdn"].as_str().unwrap_or_default().to_owned();
			let value = body["value"].as_str().unwrap_or_default().to_owned();
			seen.lock().unwrap().push(format!("{action} {fqdn}"));
			let mode = *mode.lock().unwrap();
			let write = match (mode, action.as_str()) {
				(Mode::Nothing, _) | (Mode::KeepOnCleanup, "cleanup") => None,
				(_, "present") => Some(true),
				(_, _) => Some(false),
			};
			if let Some(add) = write {
				tokio::task::spawn_blocking(move || knsupdate(add, &fqdn, &value))
					.await
					.unwrap();
			}
			StatusCode::OK
		}
	};
	let app = Router::new().route("/acme/{action}", axum::routing::post(handler));
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = format!("http://{}/acme", listener.local_addr().unwrap());
	tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	(url, calls)
}

async fn test_in(
	env: &agent::dns_test::Env,
	dir: &std::path::Path,
	zone: &str,
	proxy: Proxy,
) -> DnsTestReport {
	agent::dns_test::run_in(
		env,
		dir,
		&client(),
		1,
		&DnsTestRequest {
			zone: zone.to_owned(),
			proxy,
		},
	)
	.await
	.expect("the provider is held")
}

#[tokio::test]
#[allow(clippy::too_many_lines, reason = "one Knot start serves every case")]
#[ignore = "requires a live podman.sock, the Knot image and local port 15353"]
async fn the_test_calls_a_webhook_as_the_proxy_does_and_looks_for_what_it_wrote() {
	use base64::Engine as _;
	use std::time::Duration;
	clean();
	let data = tempfile::tempdir().unwrap();
	start_knot_published(data.path(), PORT);
	let server = format!("127.0.0.1:{PORT}");
	let wait = std::time::Instant::now();
	while std::net::TcpStream::connect(&server).is_err() {
		assert!(wait.elapsed().as_secs() < 30, "knot did not start");
		std::thread::sleep(Duration::from_millis(250));
	}
	std::thread::sleep(Duration::from_secs(1));
	let dir = tempfile::tempdir().unwrap();
	let basic = format!(
		"Basic {}",
		base64::engine::general_purpose::STANDARD.encode("podkit:hunter2")
	);
	let mode = Arc::new(Mutex::new(Mode::Real));
	let (url, calls) = hook(Box::leak(basic.into_boxed_str()), Arc::clone(&mode)).await;
	// Knot stands in for the resolver, which answers for its own zone, and for the zone's name
	// server, which the NS record and its glue name.
	let env = agent::dns_test::Env {
		resolvers: vec![server.clone()],
		ns_port: PORT,
		webhook_settle: Duration::from_secs(3),
		rootless: false,
	};
	provider(
		dir.path(),
		DnsConfig::Webhook { url: url.clone() },
		Some("hunter2"),
		"wild.test",
	);

	// A webhook that writes the record: it is found on the name server, and gone after cleanup.
	let report = test_in(&env, dir.path(), "wild.test", Proxy::Traefik).await;
	assert!(report.ok() && !report.left_behind, "{report:#?}");
	assert_eq!(report.steps.len(), 5, "{report:#?}");
	assert!(report.steps.iter().all(|s| s.status == DnsTestStatus::Ok));
	assert!(
		detail(&report, DnsTestStepKind::Zone).contains("ns.wild.test"),
		"{report:#?}"
	);
	assert_eq!(
		*calls.lock().unwrap(),
		[
			"present _acme-challenge-podkit-test.wild.test.",
			"cleanup _acme-challenge-podkit-test.wild.test."
		]
	);
	assert_eq!(kdig(), "");

	// A webhook that answers 200 and writes nothing: the 2xx is not taken for a record.
	*mode.lock().unwrap() = Mode::Nothing;
	let report = test_in(&env, dir.path(), "wild.test", Proxy::Traefik).await;
	assert!(!report.ok() && !report.left_behind, "{report:#?}");
	assert_eq!(status(&report, DnsTestStepKind::Publish), DnsTestStatus::Ok);
	assert_eq!(
		status(&report, DnsTestStepKind::Visible),
		DnsTestStatus::Failed
	);
	assert!(
		detail(&report, DnsTestStepKind::Visible).contains("Nothing was published there"),
		"{report:#?}"
	);

	// A webhook whose cleanup does nothing: the record is left behind, and the result names it.
	*mode.lock().unwrap() = Mode::KeepOnCleanup;
	let report = test_in(&env, dir.path(), "wild.test", Proxy::Traefik).await;
	assert!(report.left_behind && !report.ok(), "{report:#?}");
	assert_eq!(
		status(&report, DnsTestStepKind::Gone),
		DnsTestStatus::Failed
	);
	assert!(
		kdig().contains(&report.value),
		"Knot holds the record the test said it left"
	);
	knsupdate(false, &format!("{}.", report.record), &report.value);
	assert_eq!(kdig(), "");

	// Without a resolver the zone's name servers are not found: the hook is still called, and the
	// read-back is reported as not made, not as passed.
	let blind = agent::dns_test::Env {
		resolvers: vec![],
		ns_port: PORT,
		webhook_settle: Duration::from_secs(3),
		rootless: false,
	};
	*mode.lock().unwrap() = Mode::Nothing;
	calls.lock().unwrap().clear();
	let report = test_in(&blind, dir.path(), "example.com", Proxy::Traefik).await;
	assert!(report.ok() && !report.left_behind, "{report:#?}");
	assert_eq!(
		status(&report, DnsTestStepKind::Zone),
		DnsTestStatus::Skipped
	);
	assert_eq!(
		status(&report, DnsTestStepKind::Visible),
		DnsTestStatus::Skipped
	);
	assert_eq!(
		status(&report, DnsTestStepKind::Gone),
		DnsTestStatus::Skipped
	);
	assert_eq!(calls.lock().unwrap().len(), 2);

	// podgate sends a bearer token, which this webhook does not accept: the test says what it sent.
	calls.lock().unwrap().clear();
	let report = test_in(&blind, dir.path(), "example.com", Proxy::Podgate).await;
	assert_eq!(
		status(&report, DnsTestStepKind::Publish),
		DnsTestStatus::Failed
	);
	assert!(
		detail(&report, DnsTestStepKind::Publish).contains("sent as a bearer token"),
		"{report:#?}"
	);
	assert!(!report.left_behind);
	assert_eq!(*calls.lock().unwrap(), ["present denied"]);

	// A wrong password.
	provider(
		dir.path(),
		DnsConfig::Webhook { url: url.clone() },
		Some("wrong"),
		"example.com",
	);
	let report = test_in(&blind, dir.path(), "example.com", Proxy::Traefik).await;
	assert!(
		detail(&report, DnsTestStepKind::Publish).contains("basic authentication, user podkit"),
		"{report:#?}"
	);

	// A URL without the endpoints, and one nobody serves.
	provider(
		dir.path(),
		DnsConfig::Webhook {
			url: url.replace("/acme", "/nothing"),
		},
		Some("hunter2"),
		"example.com",
	);
	let report = test_in(&blind, dir.path(), "example.com", Proxy::Traefik).await;
	assert!(
		detail(&report, DnsTestStepKind::Publish).contains("has no /present"),
		"{report:#?}"
	);
	provider(
		dir.path(),
		DnsConfig::Webhook {
			url: "http://127.0.0.1:1/acme".to_owned(),
		},
		None,
		"example.com",
	);
	let report = test_in(&blind, dir.path(), "example.com", Proxy::Traefik).await;
	assert!(
		detail(&report, DnsTestStepKind::Publish)
			.starts_with("cannot reach the webhook for /present"),
		"{report:#?}"
	);
	clean();
}
