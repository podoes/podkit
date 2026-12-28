//! The proxy and its networks through the real `podkit-agent`, as the server drives it (#326):
//! the agent deploys two apps on two environment networks behind Traefik or podgate, the last
//! app of one network is deleted with `DELETE /v1/services/{service}` while connections are
//! open through the proxy, and the emptied network is removed with `DELETE /v1/networks/{name}`.
//!
//! `PODKIT_AGENT_BIN` names the agent to run instead of the one built here, for example the
//! release binary out of the published image. Binds local test ports.
//!
//! Run explicitly: `cargo test -p agent --test proxy_networks -- --ignored --test-threads=1`.

mod common;

use std::time::Duration;

use agent::podman::Podman;
use common::real_agent::Agent;
use common::{HELD, NetworkRow, answers, cut_count, first_200, gone_kind, hold_open, unanswered};
use proto::{AccessRules, DeploySpec, Ingress, NetworkAttach, Proxy, Routing, Source, Strategy};

const PORT: u16 = 18080 + 70;
const NET_A: &str = "podkit-env-4242010";
const NET_B: &str = "podkit-env-4242011";
const SERVICE_A: &str = "app-4242010";
const SERVICE_B: &str = "app-4242011";
const HOST_A: &str = "route-a.127-0-0-1.sslip.io";
const HOST_B: &str = "route-b.127-0-0-1.sslip.io";

static PROXY: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn spec(service: &str, host: &str, network: &str, ingress: &Ingress) -> DeploySpec {
	DeploySpec {
		service: service.to_string(),
		instance_id: 1,
		source: Source::Image {
			reference: "podkit-netmatrix:latest".to_string(),
			pull: false,
			auth: None,
		},
		env: vec![],
		command: None,
		container_port: Some(8080),
		routing: Some(Routing {
			http_hosts: vec![host.to_string()],
			https_hosts: vec![],
			dns_hosts: vec![],
			paths: vec![],
			www: vec![],
			https_port: None,
			edge_hosts: vec![],
			tunnel_hosts: vec![],
			request_log: false,
			access: Some(AccessRules::default()),
		}),
		network_aliases: vec![],
		volumes: vec![],
		published_ports: vec![],
		memory_bytes: None,
		cpu_cores: None,
		strategy: Strategy::Recreate,
		ingress: ingress.clone(),
		gpus: None,
		entrypoint: None,
		shm_bytes: None,
		stop_timeout_s: Some(1),
		networks: vec![],
		options: proto::ContainerOptions::default(),
		attach: vec![NetworkAttach {
			name: network.to_string(),
			aliases: vec![],
			internal: false,
		}],
		health: None,
		replicas: None,
		auto_update: false,
		sleep: None,
		canary: None,
		egress: None,
		predeploy: None,
		ready: None,
	}
}

#[allow(clippy::too_many_lines, reason = "one scenario, read top to bottom")]
async fn through_the_agent(proxy: Proxy, port: u16) {
	outbound::install_ring_provider();
	let socket = common::podman_socket();
	let podman = Podman::connect(&socket).expect("connect to podman.sock");
	let proxy_name = match proxy {
		Proxy::Traefik => agent::ingress::TRAEFIK_CONTAINER_NAME,
		Proxy::Podgate => agent::podgate::PODGATE_CONTAINER_NAME,
	};
	common::clean_proxy_networks(&podman, &[], &[NET_A, NET_B]).await;
	for service in [SERVICE_A, SERVICE_B] {
		for name in podman.service_containers(service).await.unwrap() {
			podman
				.remove(name.names.unwrap_or_default()[0].trim_start_matches('/'))
				.await
				.unwrap();
		}
	}
	common::build_busybox_app(&podman, "podkit-netmatrix:latest", "netmatrix").await;

	let data = tempfile::tempdir().unwrap();
	let agent = Agent::start(data.path(), &socket).await;
	let ingress = Ingress {
		http_port: port,
		https_port: port + 1,
		acme_email: None,
		proxy,
		acme_directory: None,
		acme_ca_file: None,
		dns: Vec::new(),
		private: None,
	};
	let (status, body) = agent.post("/v1/ingress/ensure", &ingress).await;
	assert_eq!(status, 204, "ensure: {body}");
	common::wait_for_traefik(port).await;
	agent
		.deploy(&spec(SERVICE_A, HOST_A, NET_A, &ingress))
		.await;
	agent
		.deploy(&spec(SERVICE_B, HOST_B, NET_B, &ingress))
		.await;

	let joined = std::time::Instant::now();
	let waited = Duration::from_secs(60);
	first_200(port, HOST_A, waited).await.expect("app A routed");
	let join_to_200 = joined.elapsed();
	first_200(port, HOST_B, waited).await.expect("app B routed");

	let mut held_a = hold_open(port, HOST_A).await;
	let mut held_b = hold_open(port, HOST_B).await;
	let delete = async |path: String| agent.send(reqwest::Method::DELETE, &path, Vec::new()).await;

	let (status, body) = delete(format!("/v1/services/{SERVICE_A}")).await;
	assert_eq!(status, 204, "delete service: {body}");
	let gone = answers(&mut held_a, HOST_A).await;
	let cut_a = cut_count(&gone);
	let cut_b = unanswered(&mut held_b, HOST_B).await;
	assert_eq!(
		cut_b, 0,
		"deleting the last app of {NET_A} through the agent cut {cut_b} of {HELD} open connections to the other app"
	);
	if proxy == Proxy::Traefik {
		assert_eq!(
			cut_a, 0,
			"Traefik answers on a connection to the deleted app: {gone:?}"
		);
	}

	let (status, body) = delete(format!("/v1/networks/{NET_B}")).await;
	// The agent refuses first, with its own 409 ("still has containers on it"); a Podman that
	// is asked anyway answers 500 "has associated containers", not the 409 of its docs.
	assert!(
		[409, 500].contains(&status)
			&& (body.contains("still has containers") || body.contains("associated containers")),
		"a network that holds an app is refused: {status} {body}"
	);
	let on_b = podman.inspect_network(NET_B).await.unwrap().expect("net_b");
	assert!(
		on_b.containers.iter().any(|c| c == proxy_name),
		"the refused delete left the proxy on {NET_B}: {:?}",
		on_b.containers
	);
	assert!(
		first_200(port, HOST_B, Duration::from_secs(10))
			.await
			.is_some(),
		"the app on {NET_B} still answers after the refused delete"
	);

	let mut held = hold_open(port, HOST_B).await;
	let (status, body) = delete(format!("/v1/networks/{NET_A}")).await;
	assert_eq!(status, 204, "delete network: {body}");
	let released = answers(&mut held, HOST_B).await;
	assert!(podman.inspect_network(NET_A).await.unwrap().is_none());
	assert!(
		first_200(port, HOST_B, Duration::from_secs(10))
			.await
			.is_some(),
		"the app on {NET_B} answers within 10 s of {NET_A} being removed"
	);

	let mut held = hold_open(port, HOST_B).await;
	podman.disconnect_network(NET_B, proxy_name).await.unwrap();
	let control = answers(&mut held, HOST_B).await;
	podman
		.connect_network(NET_B, proxy_name, &[])
		.await
		.unwrap();

	NetworkRow {
		proxy,
		via: "agent",
		podman: podman.version().await.unwrap(),
		rootless: podman.rootless().await.unwrap(),
		last_app_delete: (cut_b, HELD),
		gone_app: (cut_a, HELD, gone_kind(&gone)),
		release: (cut_count(&released), HELD, gone_kind(&released)),
		control: (cut_count(&control), HELD, gone_kind(&control)),
		network_removed: true,
		join_to_200_ms: join_to_200.as_millis(),
	}
	.print();

	let (status, _) = delete(format!("/v1/services/{SERVICE_B}")).await;
	assert_eq!(status, 204);
	drop(agent);
	common::clean_proxy_networks(&podman, &[], &[NET_A, NET_B]).await;
}

#[tokio::test]
#[ignore = "requires a live podman.sock and binds local test ports"]
async fn through_the_agent_on_traefik() {
	let _guard = PROXY.lock().await;
	through_the_agent(Proxy::Traefik, PORT).await;
}

#[tokio::test]
#[ignore = "requires a live podman.sock, the podgate image and local test ports"]
async fn through_the_agent_on_podgate() {
	let _guard = PROXY.lock().await;
	through_the_agent(Proxy::Podgate, PORT + 2).await;
}
