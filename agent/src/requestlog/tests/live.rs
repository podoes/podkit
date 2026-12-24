//! The proxy half against a real Traefik: the agent's own flags and drain, on a network and
//! containers of the test's own, which it removes.

use std::collections::HashMap;

use proto::Ingress;

use super::*;
use crate::ingress::{ACCESS_LOG_DIR, TRAEFIK_IMAGE, routing_labels, traefik_command};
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
	let mut command = traefik_command(&ingress, false, None);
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
	let serve = "while true; do printf 'HTTP/1.1 200 OK\\r\\nContent-Length: 2\\r\\nConnection: \
		close\\r\\n\\r\\nok' | nc -l -p 8000 >/dev/null; done";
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
	let deadline = Instant::now() + Duration::from_secs(30);
	while get("logged.test", "/ready").await != 200 {
		assert!(Instant::now() < deadline, "Traefik never routed");
		tokio::time::sleep(Duration::from_millis(300)).await;
	}
	drain(&podman, NAMES[0], &store, &logs).await;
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

	drain(&podman, NAMES[0], &store, &logs).await;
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
	let (_, left) = podman
		.exec_output(NAMES[0], &["sh", "-c", "cat /run/podkit-access/*"])
		.await
		.unwrap();
	assert_eq!(left, "", "the proxy's copy is gone once taken");

	// Still writing into the new file after the old one was taken.
	assert_eq!(get("logged.test", "/again").await, 200);
	tokio::time::sleep(Duration::from_millis(500)).await;
	drain(&podman, NAMES[0], &store, &logs).await;
	assert_eq!(search(&store, 1).entries.last().unwrap().path, "/again");

	cleanup(&podman).await;
}
