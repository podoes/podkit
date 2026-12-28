//! A restore drill of each engine against a real rootless Podman: a database with two tables is
//! dumped, and the drill restores that dump into its own copy and counts the tables.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::routing::get;
use proto::{DrillRequest, DumpRequest, Engine, Event};
use tokio::sync::mpsc;

use crate::Ctx;
use crate::podman::Podman;
use crate::supervisor::Supervisor;

async fn events<F: Future<Output = ()> + Send + 'static>(
	run: impl FnOnce(mpsc::Sender<Event>) -> F,
) -> Vec<Event> {
	let (tx, mut rx) = mpsc::channel(64);
	let run = tokio::spawn(run(tx));
	let mut events = Vec::new();
	while let Some(event) = rx.recv().await {
		events.push(event);
	}
	run.await.unwrap();
	events
}

/// Runs `seed`, which makes two tables, in a new database, then dumps and drills it.
async fn dump_and_drill(
	engine: Engine,
	image: &str,
	env: &[(&str, &str)],
	command: Option<&[&str]>,
	seed: &str,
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
	let id = i64::from(std::process::id()) * 10 + engine as i64;
	// The limits of a database that has none of its own (`podkit_core::backups::drills`).
	let mut request = DrillRequest {
		drill_id: id,
		engine,
		image: image.to_owned(),
		env: env
			.iter()
			.map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
			.collect(),
		command: command.map(|c| c.iter().map(|part| (*part).to_owned()).collect()),
		memory_bytes: 1024 << 20,
		cpu_cores: 1.0,
		ready_timeout_s: 300,
		url: String::new(),
		pitr: None,
	};
	let (tx, _logs) = mpsc::channel(4096);
	crate::model_download::ensure_image(&podman, image, &tx)
		.await
		.unwrap();

	let source = format!("drill-source-{id}");
	podman
		.create_container(crate::drill::container_spec(&request, &source))
		.await
		.unwrap();
	podman.start(&source).await.unwrap();
	let ready = engine.ready_cmd().unwrap();
	let up = async {
		while !matches!(
			podman.exec_output(&source, &["sh", "-c", ready]).await,
			Ok((0, _))
		) {
			tokio::time::sleep(Duration::from_secs(1)).await;
		}
	};
	let up = tokio::time::timeout(Duration::from_mins(3), up).await;
	let seeded = podman.exec_output(&source, &["sh", "-c", seed]).await;
	let dump = DumpRequest {
		bundle: false,
		backup_id: id,
		container: source.clone(),
		engine,
		access: None,
		age_recipient: None,
	};
	let dumped = events(|tx| crate::backup::dump(ctx.clone(), dump, tx)).await;
	let _ = podman.remove(&source).await;
	assert!(up.is_ok(), "{engine:?} did not start");
	assert_eq!(seeded.unwrap().0, 0);
	let Some(Event::DumpWritten { path, .. }) = dumped.last() else {
		panic!("{dumped:?}")
	};

	let bytes = std::fs::read(path).unwrap();
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	request.url = format!("http://{}/dump", listener.local_addr().unwrap());
	let bucket = Router::new().route("/dump", get(move || std::future::ready(bytes.clone())));
	tokio::spawn(async move { axum::serve(listener, bucket).await.unwrap() });
	let drilled = events(|tx| crate::drill::drill(ctx.clone(), request, tx)).await;

	assert!(
		matches!(drilled.last(), Some(Event::TablesCounted { tables: 2 })),
		"{drilled:?}"
	);
}

#[tokio::test]
#[ignore = "needs PODKIT_LIVE_PODMAN_SOCKET and the postgres image"]
async fn a_postgres_backup_passes_its_drill() {
	dump_and_drill(
		Engine::Postgres,
		"docker.io/library/postgres:18-alpine",
		&[("POSTGRES_USER", "app"), ("POSTGRES_PASSWORD", "x"), ("POSTGRES_DB", "shop")],
		None,
		"psql -v ON_ERROR_STOP=1 -U app -d shop -c 'CREATE TABLE a AS SELECT 1 AS id' -c 'CREATE TABLE b AS SELECT 2 AS id'",
	)
	.await;
}

#[tokio::test]
#[ignore = "needs PODKIT_LIVE_PODMAN_SOCKET and the mysql image"]
async fn a_mysql_backup_passes_its_drill() {
	dump_and_drill(
		Engine::Mysql,
		"docker.io/library/mysql:9.7",
		&[
			("MYSQL_ROOT_PASSWORD", "x"),
			("MYSQL_USER", "app"),
			("MYSQL_PASSWORD", "x"),
			("MYSQL_DATABASE", "shop"),
		],
		Some(&["mysqld", "--socket=/var/run/mysqld/mysqld.sock"]),
		"MYSQL_PWD=x mysql -h 127.0.0.1 -u app shop -e 'CREATE TABLE a AS SELECT 1 AS id; CREATE TABLE b AS SELECT 2 AS id'",
	)
	.await;
}

#[tokio::test]
#[ignore = "needs PODKIT_LIVE_PODMAN_SOCKET and the mongo image"]
async fn a_mongodb_backup_passes_its_drill() {
	dump_and_drill(
		Engine::Mongodb,
		"docker.io/library/mongo:9.0",
		&[
			("MONGO_INITDB_ROOT_USERNAME", "app"),
			("MONGO_INITDB_ROOT_PASSWORD", "x"),
			("MONGO_INITDB_DATABASE", "shop"),
		],
		None,
		r#"mongosh "mongodb://app:x@127.0.0.1/shop?authSource=admin" --quiet --eval 'db.a.insertOne({ n: 1 }); db.b.insertOne({ n: 2 })'"#,
	)
	.await;
}
