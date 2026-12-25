//! A storage bucket against a real rootless Podman: the engine is deployed and set up, an object
//! goes in and comes back through the console's path, the limit and a rotated key hold, and
//! another network does not reach it. `PODKIT_LIVE_PODMAN_SOCKET` names the API socket.

use std::sync::Arc;
use std::time::Duration;

use agent::Ctx;
use agent::podman::Podman;
use agent::supervisor::Supervisor;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use proto::bucket::{BucketKey, BucketRequest, BucketSetup};
use proto::{DeploySpec, Event, Source, Strategy};
use rusty_s3::{Bucket, Credentials, S3Action, UrlStyle};
use tokio::sync::mpsc;

const IMAGE: &str = "docker.io/dxflrs/garage@sha256:4b5a318fc9fe2fbec5d3af590eeafe05d83492e6411266fa0b9e215c20264013";
const HELPER: &str = "docker.io/library/python:3.13-slim";

fn key(n: char) -> BucketKey {
	BucketKey {
		access_key_id: format!("GK{}", n.to_string().repeat(24)),
		secret_access_key: n.to_string().repeat(64),
	}
}

fn signed(host: &str, key: &BucketKey, method: &str, object: &str) -> BucketRequest {
	let bucket = Bucket::new(
		url::Url::parse(&format!("http://{host}:3900")).unwrap(),
		UrlStyle::Path,
		"media",
		"garage",
	)
	.unwrap();
	let credentials = Credentials::new(&key.access_key_id, &key.secret_access_key);
	let ttl = Duration::from_mins(10);
	let url = match method {
		"PUT" => bucket.put_object(Some(&credentials), object).sign(ttl),
		"DELETE" => bucket.delete_object(Some(&credentials), object).sign(ttl),
		_ => bucket.get_object(Some(&credentials), object).sign(ttl),
	};
	BucketRequest {
		method: method.to_owned(),
		url: url.to_string(),
		body: None,
	}
}

#[tokio::test]
#[ignore = "needs PODKIT_LIVE_PODMAN_SOCKET; pulls the Garage and Python images"]
#[allow(
	clippy::too_many_lines,
	reason = "one story against one engine, in order"
)]
async fn a_bucket_is_set_up_used_limited_rotated_and_private() {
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
	let mut had = Vec::new();
	for image in [IMAGE, HELPER] {
		had.push((image, podman.inspect_image(image).await.unwrap().is_some()));
	}

	// Numbers no environment or bucket of a real install has.
	let id = 990_000_000_000 + u64::from(std::process::id());
	let service = format!("bucket-{id}");
	let host = format!("podkit-bucket-{id}");
	let network = format!("podkit-env-{id}");
	let other = format!("podkit-env-{}", id + 1);
	let volume = format!("podkit-vol-{id}");
	podman.create_network(&other, false).await.unwrap();

	let config = "metadata_dir = \"/data/meta\"\ndata_dir = \"/data/data\"\ndb_engine = \"sqlite\"\n\
		replication_factor = 1\nrpc_bind_addr = \"127.0.0.1:3901\"\nrpc_public_addr = \"127.0.0.1:3901\"\n\
		rpc_secret = \"1111111111111111111111111111111111111111111111111111111111111111\"\n\
		[s3_api]\ns3_region = \"garage\"\napi_bind_addr = \"[::]:3900\"\n\
		[s3_web]\nbind_addr = \"[::]:3902\"\nroot_domain = \".web.invalid\"\n";
	let spec: DeploySpec = serde_json::from_value(serde_json::json!({
		"service": service,
		"instance_id": 1,
		"source": Source::Image { reference: IMAGE.to_owned(), pull: true, auth: None },
		"env": [],
		"command": ["/garage", "server", "--single-node"],
		"container_port": null,
		"routing": null,
		"network_aliases": [host],
		"volumes": [{ "name": volume, "path": "/data" }],
		"published_ports": [],
		"memory_bytes": 268_435_456,
		"cpu_cores": 0.5,
		"strategy": Strategy::Recreate,
		"ingress": { "http_port": 18080, "https_port": 18443, "acme_email": null },
		"options": { "files": [{ "path": "/etc/garage.toml", "content": config }] },
		"attach": [{ "name": network, "aliases": [host], "internal": false }],
	}))
	.unwrap();
	let (tx, mut rx) = mpsc::channel(64);
	let run = tokio::spawn(agent::deploy::run(ctx.clone(), spec, tx));
	let mut last = None;
	while let Some(event) = rx.recv().await {
		last = Some(event);
	}
	run.await.unwrap();

	// Collected, then asserted after the clean-up.
	let outcome = async {
		let Some(Event::Deployed { container_id, .. }) = last else {
			return Err(format!("not deployed: {last:?}"));
		};
		let mut setup = BucketSetup {
			name: "media".to_owned(),
			web_alias: "web-test".to_owned(),
			keys: vec![key('a')],
			quota_bytes: 1_048_576,
			website: false,
		};
		agent::bucket::apply(podman.docker(), &container_id, &setup).await?;
		let mut put = signed(&host, &key('a'), "PUT", "public/hello.txt");
		put.body = Some(STANDARD.encode("hello"));
		let request = |r: BucketRequest, on: String| {
			let podman = podman.clone();
			let dir = data.path().to_path_buf();
			async move { agent::bucket::request(&podman, &dir, &on, &r).await }
		};
		let stored = request(put, network.clone()).await?;
		let read = request(
			signed(&host, &key('a'), "GET", "public/hello.txt"),
			network.clone(),
		)
		.await?;
		let mut big = signed(&host, &key('a'), "PUT", "big");
		big.body = Some(STANDARD.encode(vec![0_u8; 2 << 20]));
		let over = request(big, network.clone()).await?;
		// By name the other network finds nothing, and by address nothing answers.
		let by_name = request(
			signed(&host, &key('a'), "GET", "public/hello.txt"),
			other.clone(),
		)
		.await;
		let address = podman
			.inspect(&container_id)
			.await
			.map_err(|e| e.to_string())?
			.and_then(|i| i.network_settings)
			.and_then(|n| n.networks)
			.and_then(|n| n.get(&network).and_then(|e| e.ip_address.clone()))
			.ok_or("no address")?;
		let by_address = request(
			signed(&address, &key('a'), "GET", "public/hello.txt"),
			other.clone(),
		)
		.await;

		setup.keys = vec![key('b')];
		let state = agent::bucket::apply(podman.docker(), &container_id, &setup).await?;
		let old = request(
			signed(&host, &key('a'), "GET", "public/hello.txt"),
			network.clone(),
		)
		.await?;
		let new = request(
			signed(&host, &key('b'), "GET", "public/hello.txt"),
			network.clone(),
		)
		.await?;
		// The volume of a deleted bucket, taken by a new one with another name for anonymous
		// reads: its objects are still there.
		setup.web_alias = "web-next".to_owned();
		setup.website = true;
		let adopted = agent::bucket::apply(podman.docker(), &container_id, &setup).await?;
		Ok::<_, String>((
			stored, read, over, by_name, by_address, state, old, new, adopted,
		))
	}
	.await;

	let _ = podman.remove(&format!("podkit-{service}-1")).await;
	let _ = podman
		.docker()
		.remove_volume(
			&volume,
			None::<bollard::query_parameters::RemoveVolumeOptions>,
		)
		.await;
	for net in [&network, &other] {
		let _ = podman.remove_network(net).await;
	}
	for (image, was_there) in had {
		if !was_there {
			let _ = podman
				.docker()
				.remove_image(
					image,
					None::<bollard::query_parameters::RemoveImageOptions>,
					None,
				)
				.await;
		}
	}

	let (stored, read, over, by_name, by_address, state, old, new, adopted) = outcome.unwrap();
	assert_eq!(stored.status, 200);
	assert_eq!((read.status, read.body), (200, STANDARD.encode("hello")));
	assert_eq!(over.status, 403, "over the limit");
	assert!(by_name.is_err(), "{by_name:?}");
	assert!(by_address.is_err(), "{by_address:?}");
	assert_eq!((state.objects, state.bytes), (1, 5));
	assert_eq!(old.status, 403, "the old key");
	assert_eq!(new.status, 200);
	assert_eq!(adopted.objects, 1);
}
