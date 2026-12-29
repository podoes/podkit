//! A database's first start against a real rootless Podman: once its deploy is reported, a client
//! can use the database. The images run a setup server first, which lets a client in before the
//! database exists (#603).

use std::sync::Arc;

use agent::Ctx;
use agent::podman::Podman;
use agent::supervisor::Supervisor;
use proto::{DeploySpec, Engine, Event, Source, Strategy};
use tokio::sync::mpsc;

/// Deploys `image` with a first start that stays in its setup server for 15 seconds, then in
/// `setup`, and runs `client` once.
async fn first_client(
	engine: Engine,
	image: &str,
	env: serde_json::Value,
	setup: &str,
	server: &str,
	client: &str,
) {
	outbound::install_ring_provider();
	let socket = std::env::var("PODKIT_LIVE_PODMAN_SOCKET").expect("PODKIT_LIVE_PODMAN_SOCKET");
	let data = tempfile::tempdir().unwrap();
	let podman = Podman::connect(&socket).expect("connect to podman.sock");
	let ctx = Arc::new(Ctx {
		docker: podman.docker().clone(),
		data_dir: data.path().to_path_buf(),
		podman_socket: socket,
		supervisor: Supervisor::start(podman.clone(), data.path()).await,
		http: reqwest::Client::new(),
	});
	let service = format!("ready-{engine:?}-{}", std::process::id()).to_lowercase();
	let command = format!(
		"printf '%s\\n' 'sleep 15' \"$1\" > /docker-entrypoint-initdb.d/slow.sh; exec docker-entrypoint.sh {server}"
	);
	let mut spec: DeploySpec = serde_json::from_value(serde_json::json!({
		"service": service,
		"instance_id": 1,
		"source": Source::Image { reference: image.to_owned(), pull: true, auth: None },
		"env": env,
		"command": ["sh", "-c", command, "sh", setup],
		"container_port": null,
		"routing": null,
		"network_aliases": [],
		"volumes": [],
		"published_ports": [],
		"memory_bytes": null,
		"cpu_cores": null,
		"strategy": Strategy::Recreate,
		"ingress": { "http_port": 18080, "https_port": 18443, "acme_email": null },
	}))
	.unwrap();
	spec.ready = engine.ready_cmd().map(str::to_owned);
	spec.shm_bytes = Some(256 << 20);

	let (tx, mut rx) = mpsc::channel(64);
	let run = tokio::spawn(agent::deploy::run(ctx, spec, tx));
	let mut events = Vec::new();
	while let Some(event) = rx.recv().await {
		events.push(event);
	}
	run.await.unwrap();
	let name = format!("podkit-{service}-1");
	let answer = podman.exec_output(&name, &["sh", "-c", client]).await;
	let shm = podman.exec_output(&name, &["df", "-k", "/dev/shm"]).await;
	let _ = podman.remove(&name).await;

	assert!(
		matches!(events.last(), Some(Event::Deployed { .. })),
		"{events:?}"
	);
	assert!(
		!events
			.iter()
			.any(|e| matches!(e, Event::Log { line, .. } if line.contains("readiness check"))),
		"{events:?}"
	);
	let (code, out) = answer.unwrap();
	assert_eq!((code, out.trim()), (0, "1"));
	let (_, shm) = shm.unwrap();
	assert!(shm.split_whitespace().any(|w| w == "262144"), "{shm}");
}

#[tokio::test]
#[ignore = "needs PODKIT_LIVE_PODMAN_SOCKET and the postgres image"]
async fn a_new_postgres_has_its_database() {
	first_client(
		Engine::Postgres,
		"docker.io/library/postgres:18-alpine",
		serde_json::json!([
			["POSTGRES_USER", "app"],
			["POSTGRES_PASSWORD", "x"],
			["POSTGRES_DB", "shop"]
		]),
		"psql -U app -d shop -c 'CREATE TABLE seeded AS SELECT 1 AS one'",
		"postgres",
		"psql -U app -d shop -Atc 'SELECT one FROM seeded'",
	)
	.await;
}

#[tokio::test]
#[ignore = "needs PODKIT_LIVE_PODMAN_SOCKET and the mysql image"]
async fn a_new_mysql_has_its_database() {
	first_client(
		Engine::Mysql,
		"docker.io/library/mysql:9.7",
		serde_json::json!([
			["MYSQL_ROOT_PASSWORD", "x"],
			["MYSQL_USER", "app"],
			["MYSQL_PASSWORD", "x"],
			["MYSQL_DATABASE", "shop"]
		]),
		"",
		"mysqld --socket=/var/run/mysqld/mysqld.sock",
		"MYSQL_PWD=x mysql -h 127.0.0.1 -u app -Ne 'SELECT 1' shop",
	)
	.await;
}

#[tokio::test]
#[ignore = "needs PODKIT_LIVE_PODMAN_SOCKET and the mongo image"]
async fn a_new_mongodb_has_its_user() {
	first_client(
		Engine::Mongodb,
		"docker.io/library/mongo:9.0",
		serde_json::json!([["MONGO_INITDB_ROOT_USERNAME", "app"], ["MONGO_INITDB_ROOT_PASSWORD", "x"], ["MONGO_INITDB_DATABASE", "shop"]]),
		"",
		"mongod",
		r#"mongosh "mongodb://app:x@$(hostname)/shop?authSource=admin" --quiet --eval 'db.runCommand({ ping: 1 }).ok'"#,
	)
	.await;
}
