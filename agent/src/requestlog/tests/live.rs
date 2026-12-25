//! The proxy half against a real Traefik: the agent's own flags and drain, on a network and
//! containers of the test's own, which it removes.

use std::collections::HashMap;

use proto::Ingress;

use super::*;
use crate::ingress::{
	ACCESS_LOG_DIR, TRAEFIK_IMAGE, pull_missing, routing_labels, traefik_command,
};
use crate::podman::ContainerSpec;

const NAMES: [&str; 2] = ["podkit-test-requests-traefik", "podkit-test-requests-app"];
const NETWORK: &str = "podkit-test-requests";
const PORT: u16 = 18931;

async fn cleanup(podman: &Podman) {
	for name in NAMES {
		let _ = podman.remove(name).await;
	}
	let _ = podman.remove_network(NETWORK).await;
}

async fn get(host: &str, path: &str) -> u16 {
	reqwest::Client::new()
		.get(format!("http://127.0.0.1:{PORT}{path}"))
		.header("Host", host)
		.header("Cookie", "session=COOKIESECRET")
		.header("Authorization", "Bearer AUTHSECRET")
		.send()
		.await
		.map_or(0, |r| r.status().as_u16())
}

async fn start_proxy(podman: &Podman, socket: &str, ingress: &Ingress) {
	pull_missing(podman, TRAEFIK_IMAGE).await.unwrap();
	let mut command = traefik_command(ingress, false, None);
	// Only the test's containers: the host may run other routed ones.
	command.push("--providers.docker.constraints=Label(`podkit.test`,`requests`)".to_owned());
	podman
		.create_container(ContainerSpec {
			name: NAMES[0].to_owned(),
			image: TRAEFIK_IMAGE.to_owned(),
			command: Some(command),
			published_ports: vec![proto::PublishedPort::tcp(PORT, 80)],
			network: NETWORK.to_owned(),
			binds: vec![format!("{socket}:/var/run/docker.sock")],
			tmpfs: vec![(ACCESS_LOG_DIR.to_owned(), 16)],
			..Default::default()
		})
		.await
		.unwrap();
	podman.start(NAMES[0]).await.unwrap();
}

async fn inside(podman: &Podman, script: &str) -> String {
	podman
		.exec_output(NAMES[0], &["sh", "-c", script])
		.await
		.unwrap()
		.1
}

/// Drain loops running in the proxy's container.
async fn loops(podman: &Podman) -> usize {
	// Podman takes a moment to reap one.
	tokio::time::sleep(Duration::from_millis(300)).await;
	inside(
		podman,
		"grep -l 'podkit-[d]rain' /proc/[0-9]*/cmdline 2>/dev/null",
	)
	.await
	.lines()
	.count()
}

/// Execs Podman started in the proxy's container since `since` (unix seconds).
fn execs(socket: &str, since: i64) -> usize {
	let out = std::process::Command::new("podman")
		.args(["--remote", "--url", &format!("unix://{socket}"), "events"])
		.args(["--stream=false", "--since", &since.to_string()])
		.args(["--filter", &format!("container={}", NAMES[0])])
		.args(["--format", "{{.Status}}"])
		.output()
		.expect("the podman CLI");
	assert!(
		out.status.success(),
		"{}",
		String::from_utf8_lossy(&out.stderr)
	);
	String::from_utf8_lossy(&out.stdout)
		.lines()
		.filter(|status| *status == "exec")
		.count()
}

async fn until_answers(host: &str) {
	let deadline = Instant::now() + Duration::from_secs(30);
	while get(host, "/ready").await != 200 {
		assert!(Instant::now() < deadline, "Traefik never routed");
		tokio::time::sleep(Duration::from_millis(300)).await;
	}
}

#[tokio::test]
#[allow(clippy::too_many_lines, reason = "one story against one proxy")]
#[ignore = "needs PODKIT_LIVE_PODMAN_SOCKET, the pinned Traefik and alpine:3.21"]
async fn requests_reach_the_disk_only_masked_and_only_for_the_router_that_logs() {
	outbound::install_ring_provider();
	let socket = std::env::var("PODKIT_LIVE_PODMAN_SOCKET").expect("PODKIT_LIVE_PODMAN_SOCKET");
	let podman = Podman::connect(&socket).unwrap();
	cleanup(&podman).await;
	podman.ensure_network(NETWORK).await.unwrap();

	let ingress = Ingress {
		http_port: PORT,
		https_port: 443,
		acme_email: None,
		proxy: proto::Proxy::Traefik,
		acme_directory: None,
		acme_ca_file: None,
		dns: Vec::new(),
		private: None,
	};
	start_proxy(&podman, &socket, &ingress).await;

	let mut labels: HashMap<String, String> =
		routing_labels("app-1", &["logged.test".to_owned()], 8000)
			.into_iter()
			.chain(routing_labels("app-2", &["quiet.test".to_owned()], 8000))
			.collect();
	labels.insert(
		"traefik.http.routers.app-1.observability.accesslogs".to_owned(),
		"true".to_owned(),
	);
	labels.insert("traefik.docker.network".to_owned(), NETWORK.to_owned());
	labels.insert("podkit.test".to_owned(), "requests".to_owned());
	// A server per connection, so none is refused between two.
	let serve = r#"printf '%s\n' '#!/bin/sh' 'while read -r l && [ ${#l} -gt 1 ]; do :; done' \
		"printf 'HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok'" > /serve
		chmod +x /serve && exec nc -lk -p 8000 -e /serve"#;
	podman
		.create_container(ContainerSpec {
			name: NAMES[1].to_owned(),
			image: "docker.io/library/alpine:3.21".to_owned(),
			command: Some(vec!["sh".to_owned(), "-c".to_owned(), serve.to_owned()]),
			network: NETWORK.to_owned(),
			labels: labels.into_iter().collect(),
			..Default::default()
		})
		.await
		.unwrap();
	podman.start(NAMES[1]).await.unwrap();

	let dir = tempfile::tempdir().unwrap();
	let store = for_dir(dir.path());
	let logs = crate::logstore::for_dir(dir.path());
	store
		.set_config(RequestLogConfig {
			max_bytes: MIN_MAX_BYTES,
			apps: vec![app(1), app(2)],
		})
		.unwrap();
	until_answers("logged.test").await;
	let mut drainer = Drainer::new(NAMES[0]);
	drainer.tick(&podman, &store, &logs).await;
	assert_eq!(get("logged.test", "/a%20b?token=QUERYSECRET").await, 200);
	assert_eq!(get("quiet.test", "/quiet").await, 200);
	assert_eq!(get("nobody.test", "/unrouted").await, 404);
	tokio::time::sleep(Duration::from_millis(500)).await;

	// What Traefik holds is the unmasked line of the logging router alone, in memory.
	let (_, raw) = podman
		.exec_output(
			NAMES[0],
			&[
				"sh",
				"-c",
				"cat /run/podkit-access/access.log; grep ' /run/podkit-access ' /proc/mounts",
			],
		)
		.await
		.unwrap();
	assert!(raw.contains("QUERYSECRET"), "{raw}");
	assert!(raw.contains("tmpfs /run/podkit-access tmpfs"), "{raw}");
	for absent in ["/quiet", "/unrouted", "COOKIESECRET", "AUTHSECRET"] {
		assert!(!raw.contains(absent), "{absent}: {raw}");
	}

	drainer.tick(&podman, &store, &logs).await;
	let found = search(&store, 1);
	let last = found.entries.last().unwrap();
	assert_eq!(
		(last.path.as_str(), last.status, last.bytes),
		("/a%20b", 200, 2)
	);
	assert_eq!(last.host, "logged.test");
	assert_eq!(last.router, "app-1@docker");
	assert!(last.client.ends_with(".0"), "{}", last.client);
	assert!(search(&store, 2).entries.is_empty());
	let disk = on_disk(&dir.path().join("requests"));
	for secret in ["QUERYSECRET", "COOKIESECRET", "AUTHSECRET", "/quiet"] {
		assert!(!disk.contains(secret), "{secret} reached the disk");
	}
	let left = inside(
		&podman,
		"cat /run/podkit-access/access.log /run/podkit-access/batch 2>/dev/null",
	)
	.await;
	assert_eq!(left, "", "the proxy's copy is gone once taken");
	assert_eq!(loops(&podman).await, 1);

	// Still writing into the new file after the old one was taken.
	assert_eq!(get("logged.test", "/again").await, 200);
	tokio::time::sleep(Duration::from_millis(500)).await;
	drainer.tick(&podman, &store, &logs).await;
	assert_eq!(search(&store, 1).entries.last().unwrap().path, "/again");

	// One exec serves every turn.
	let since = now() / 1000 + 1;
	tokio::time::sleep(Duration::from_secs(1)).await;
	for turn in 0..15 {
		assert_eq!(get("logged.test", &format!("/turn{turn}")).await, 200);
		tokio::time::sleep(DRAIN).await;
		drainer.tick(&podman, &store, &logs).await;
	}
	let started = execs(&socket, since);
	println!(
		"execs in {} s with a log on: {started}",
		now() / 1000 - since
	);
	assert_eq!(started, 0);
	// The count does see an exec.
	let since = now() / 1000 + 1;
	tokio::time::sleep(Duration::from_secs(1)).await;
	inside(&podman, "true").await;
	assert_eq!(execs(&socket, since), 1);
	assert_eq!(search(&store, 1).entries.last().unwrap().path, "/turn14");

	// A batch larger than a stream frame arrives whole.
	let long = "x".repeat(900);
	for n in 0..400 {
		assert_eq!(get("logged.test", &format!("/big{n}/{long}")).await, 200);
	}
	let before = search(&store, 1).summary.matched;
	drainer.tick(&podman, &store, &logs).await;
	assert_eq!(search(&store, 1).summary.matched, before + 400);

	// An agent restarted without ending its loop leaves one, not two.
	let abandoned = std::mem::replace(&mut drainer, Drainer::new(NAMES[0]));
	drainer.tick(&podman, &store, &logs).await;
	assert_eq!(loops(&podman).await, 1);
	drop(abandoned);

	// The proxy is killed and replaced under a running drain.
	podman.remove(NAMES[0]).await.unwrap();
	drainer.tick(&podman, &store, &logs).await;
	start_proxy(&podman, &socket, &ingress).await;
	until_answers("logged.test").await;
	assert_eq!(get("logged.test", "/replaced").await, 200);
	let deadline = Instant::now() + Duration::from_secs(40);
	while search(&store, 1).entries.last().unwrap().path != "/replaced" {
		assert!(Instant::now() < deadline, "the drain never came back");
		tokio::time::sleep(DRAIN).await;
		drainer.tick(&podman, &store, &logs).await;
	}
	assert_eq!(loops(&podman).await, 1);

	// With no application logging, nothing stays behind in the proxy.
	let mut off = app(1);
	off.enabled = false;
	store
		.set_config(RequestLogConfig {
			max_bytes: MIN_MAX_BYTES,
			apps: vec![off],
		})
		.unwrap();
	drainer.tick(&podman, &store, &logs).await;
	assert_eq!(loops(&podman).await, 0);

	cleanup(&podman).await;
}

const FOREIGN: [&str; 4] = [
	"podkit-test-foreign-traefik",
	"podkit-test-foreign-app",
	"podkit-test-foreign-joins",
	"podkit-test-foreign-grabs",
];
const FOREIGN_NETWORK: &str = "podkit-test-foreign";
const FOREIGN_PORT: u16 = 18932;

async fn cleanup_foreign(podman: &Podman) {
	for name in FOREIGN {
		let _ = podman.remove(name).await;
	}
	let _ = podman.remove_network(FOREIGN_NETWORK).await;
}

/// Containers podkit did not make, labelled to join an application's load balancer, to reuse its
/// router name and to outrank its host: the proxy must not read them.
#[tokio::test]
#[ignore = "needs PODKIT_LIVE_PODMAN_SOCKET, the pinned Traefik and alpine:3.21"]
async fn a_foreign_containers_labels_cannot_take_an_applications_route() {
	outbound::install_ring_provider();
	let socket = std::env::var("PODKIT_LIVE_PODMAN_SOCKET").expect("PODKIT_LIVE_PODMAN_SOCKET");
	let podman = Podman::connect(&socket).unwrap();
	cleanup_foreign(&podman).await;
	let outcome = tokio::spawn(foreign_story(podman.clone(), socket)).await;
	cleanup_foreign(&podman).await;
	outcome.unwrap();
}

#[allow(clippy::too_many_lines, reason = "one live run, told in order")]
async fn foreign_story(podman: Podman, socket: String) {
	// A name no application on this host has.
	const APP: &str = "app-990007";
	pull_missing(&podman, TRAEFIK_IMAGE).await.unwrap();
	podman.ensure_network(FOREIGN_NETWORK).await.unwrap();
	let on_network = |mut labels: Vec<(String, String)>| {
		labels.push(("traefik.enable".to_owned(), "true".to_owned()));
		labels.push((
			"traefik.docker.network".to_owned(),
			FOREIGN_NETWORK.to_owned(),
		));
		labels
	};
	let label = |key: String, value: &str| (key, value.to_owned());

	let mut app = routing_labels(APP, &["app.test".to_owned()], 8000);
	app.push(label("podkit.service".to_owned(), APP));
	app.push(label("traefik.docker.network".to_owned(), FOREIGN_NETWORK));
	let joins = on_network(vec![label(
		format!("traefik.http.services.{APP}.loadbalancer.server.port"),
		"8000",
	)]);
	let grabs = on_network(vec![
		label(
			format!("traefik.http.routers.{APP}.rule"),
			"Host(`other.test`)",
		),
		label(
			"traefik.http.routers.grab.rule".to_owned(),
			"Host(`app.test`)",
		),
		label("traefik.http.routers.grab.priority".to_owned(), "1000000"),
		label("traefik.http.routers.grab.service".to_owned(), "grab"),
		label(
			"traefik.http.services.grab.loadbalancer.server.port".to_owned(),
			"8000",
		),
	]);
	for (name, body, labels) in [
		(FOREIGN[1], "own", app),
		(FOREIGN[2], "foreign", joins),
		(FOREIGN[3], "foreign", grabs),
	] {
		let serve = format!(
			r#"printf '%s\n' '#!/bin/sh' 'while read -r l && [ ${{#l}} -gt 1 ]; do :; done' \
		"printf 'HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}'" > /serve
		chmod +x /serve && exec nc -lk -p 8000 -e /serve"#,
			body.len()
		);
		podman
			.create_container(ContainerSpec {
				name: name.to_owned(),
				image: "docker.io/library/alpine:3.21".to_owned(),
				command: Some(vec!["sh".to_owned(), "-c".to_owned(), serve]),
				network: FOREIGN_NETWORK.to_owned(),
				labels,
				..Default::default()
			})
			.await
			.unwrap();
		podman.start(name).await.unwrap();
	}

	let ingress = Ingress {
		http_port: FOREIGN_PORT,
		https_port: 443,
		acme_email: None,
		proxy: proto::Proxy::Traefik,
		acme_directory: None,
		acme_ca_file: None,
		dns: Vec::new(),
		private: None,
	};
	podman
		.create_container(ContainerSpec {
			name: FOREIGN[0].to_owned(),
			image: TRAEFIK_IMAGE.to_owned(),
			// The agent's own flags and nothing else: their filter is what is under test.
			command: Some(traefik_command(&ingress, false, None)),
			published_ports: vec![proto::PublishedPort::tcp(FOREIGN_PORT, 80)],
			network: FOREIGN_NETWORK.to_owned(),
			binds: vec![format!("{socket}:/var/run/docker.sock")],
			tmpfs: vec![(ACCESS_LOG_DIR.to_owned(), 16)],
			..Default::default()
		})
		.await
		.unwrap();
	podman.start(FOREIGN[0]).await.unwrap();

	let client = reqwest::Client::new();
	let ask = || async {
		let response = client
			.get(format!("http://127.0.0.1:{FOREIGN_PORT}/"))
			.header("Host", "app.test")
			.send()
			.await
			.ok()?;
		response.status().is_success().then_some(())?;
		response.text().await.ok()
	};
	let deadline = Instant::now() + Duration::from_secs(30);
	while ask().await.is_none() {
		assert!(Instant::now() < deadline, "the application is not routed");
		tokio::time::sleep(Duration::from_millis(300)).await;
	}
	for _ in 0..8 {
		assert_eq!(ask().await.as_deref(), Some("own"));
	}
}
