//! The lease fences an application on its own (#248): a lease that lapses stops the listed
//! service's containers and keeps the supervisor from restarting them, a renewal brings them
//! back or lets go of them, an agent restart cannot revive them, and nothing else is touched.
//!
//! Run explicitly: `cargo test -p agent --test lease -- --ignored --test-threads=1`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use agent::podman::{ContainerSpec, Podman, local_socket_path};
use agent::supervisor::Supervisor;
use agent::{Ctx, routes};
use futures_util::TryStreamExt;

const IMAGE: &str = "docker.io/library/busybox:1.36";
const APP: &str = "podkit-app-9248-1";
const DATABASE: &str = "podkit-lease-test-db-9248";

fn connect() -> Podman {
	outbound::install_ring_provider();
	Podman::connect(&local_socket_path()).expect("connect to podman.sock")
}

async fn create(podman: &Podman, name: &str) {
	podman.remove(name).await.expect("clean slate");
	podman
		.create_container(ContainerSpec {
			name: name.to_string(),
			image: IMAGE.to_string(),
			command: Some(vec!["sleep".to_string(), "3600".to_string()]),
			stop_timeout_s: Some(1),
			..Default::default()
		})
		.await
		.expect("create container");
	podman.start(name).await.expect("start container");
}

async fn running(podman: &Podman, name: &str) -> bool {
	podman
		.inspect(name)
		.await
		.expect("inspect")
		.and_then(|i| i.state)
		.and_then(|s| s.running)
		.unwrap_or(false)
}

async fn wait_for(podman: &Podman, name: &str, want: bool, within: Duration) -> bool {
	let end = Instant::now() + within;
	while Instant::now() < end {
		if running(podman, name).await == want {
			return true;
		}
		tokio::time::sleep(Duration::from_millis(250)).await;
	}
	false
}

async fn put_lease(client: &reqwest::Client, addr: std::net::SocketAddr, body: &str) -> u16 {
	client
		.put(format!("http://{addr}/v1/lease"))
		.header("content-type", "application/json")
		.body(body.to_string())
		.send()
		.await
		.expect("put /v1/lease")
		.status()
		.as_u16()
}

async fn serve(
	podman: &Podman,
	data: &std::path::Path,
	supervisor: &Supervisor,
) -> std::net::SocketAddr {
	let ctx = Arc::new(Ctx {
		docker: podman.docker().clone(),
		data_dir: data.to_path_buf(),
		podman_socket: local_socket_path(),
		supervisor: supervisor.clone(),
		http: reqwest::Client::new(),
	});
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let addr = listener.local_addr().unwrap();
	tokio::spawn(async move { axum::serve(listener, routes::router(ctx)).await });
	addr
}

async fn rejects_bad_leases(client: &reqwest::Client, addr: std::net::SocketAddr) {
	assert_eq!(
		put_lease(client, addr, r#"{"ttl_s":5,"services":["app-9248"]}"#).await,
		400,
		"a ttl below the minimum"
	);
	assert_eq!(
		put_lease(client, addr, r#"{"ttl_s":30,"services":["db-1"]}"#).await,
		400,
		"a service that is not an application"
	);
	assert_eq!(
		put_lease(
			client,
			addr,
			r#"{"ttl_s":30,"services":[],"resident":["db-1"]}"#
		)
		.await,
		400,
		"a resident service that is not an application"
	);
}

#[tokio::test]
#[ignore = "requires a live podman.sock and takes about a minute"]
async fn lapsed_lease_fences_the_listed_service_only() {
	let podman = connect();
	let data = tempfile::tempdir().unwrap();
	podman
		.pull_image(IMAGE)
		.try_for_each(|_| async { Ok(()) })
		.await
		.expect("pull the image");
	create(&podman, APP).await;
	create(&podman, DATABASE).await;

	let supervisor = Supervisor::start(podman.clone(), data.path()).await;
	supervisor.add(APP).await;
	supervisor.add(DATABASE).await;
	let addr = serve(&podman, data.path(), &supervisor).await;
	let client = reqwest::Client::new();

	rejects_bad_leases(&client, addr).await;
	assert!(
		running(&podman, APP).await,
		"nothing is fenced before a lease was accepted"
	);

	let lease = r#"{"ttl_s":10,"services":["app-9248"]}"#;
	assert_eq!(put_lease(&client, addr, lease).await, 204);
	assert!(
		wait_for(&podman, APP, false, Duration::from_secs(15)).await,
		"the app stopped by itself when the lease lapsed"
	);
	assert!(supervisor.is_held(APP).await);
	assert!(
		running(&podman, DATABASE).await,
		"a service that is not listed keeps running"
	);

	tokio::time::sleep(Duration::from_secs(10)).await;
	assert!(
		!running(&podman, APP).await,
		"the supervisor did not restart the fenced app"
	);
	assert_eq!(supervisor.recent_failures(APP).await, 0);
	assert!(running(&podman, DATABASE).await);

	assert_eq!(put_lease(&client, addr, lease).await, 204);
	assert!(
		wait_for(&podman, APP, true, Duration::from_secs(5)).await,
		"the renewal started the app again"
	);
	assert!(!supervisor.is_held(APP).await);
	assert!(data.path().join("lease.json").exists());

	assert!(
		wait_for(&podman, APP, false, Duration::from_secs(15)).await,
		"the second lapse stopped it again"
	);
	assert_eq!(
		put_lease(&client, addr, r#"{"ttl_s":10,"services":[],"resident":[]}"#).await,
		204
	);
	tokio::time::sleep(Duration::from_secs(3)).await;
	assert!(
		!running(&podman, APP).await,
		"a renewal without the service leaves the container stopped"
	);
	assert!(!supervisor.is_held(APP).await);
	let desired = std::fs::read_to_string(data.path().join("desired.json")).unwrap();
	assert!(
		!desired.contains(APP),
		"dropped from the supervisor's desired set: {desired}"
	);
	assert!(running(&podman, DATABASE).await);

	podman.start(APP).await.expect("start app by hand");
	supervisor.add(APP).await;
	assert_eq!(put_lease(&client, addr, lease).await, 204);
	assert!(wait_for(&podman, APP, false, Duration::from_secs(15)).await);

	// Failover was turned off during the outage: resident but no longer fenced.
	assert_eq!(
		put_lease(
			&client,
			addr,
			r#"{"ttl_s":10,"services":[],"resident":["app-9248"]}"#
		)
		.await,
		204
	);
	assert!(
		wait_for(&podman, APP, true, Duration::from_secs(5)).await,
		"a resident service is started again although it is not fenced"
	);
	assert!(!supervisor.is_held(APP).await);
	tokio::time::sleep(Duration::from_secs(12)).await;
	assert!(
		running(&podman, APP).await,
		"an unfenced app is not stopped by the next deadline"
	);
	assert_eq!(put_lease(&client, addr, lease).await, 204);
	assert!(wait_for(&podman, APP, false, Duration::from_secs(15)).await);
	let restarted = Supervisor::start(podman.clone(), data.path()).await;
	tokio::time::sleep(Duration::from_secs(4)).await;
	assert!(restarted.is_held(APP).await, "the restart loaded the hold");
	assert!(
		!running(&podman, APP).await,
		"an agent restart did not revive the fenced app"
	);
	assert!(running(&podman, DATABASE).await);

	podman.remove(APP).await.expect("remove app");
	podman.remove(DATABASE).await.expect("remove database");
}
