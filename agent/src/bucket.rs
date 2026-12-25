//! `PUT /v1/containers/{id}/bucket` sets up the Garage engine of a bucket container, and
//! `POST /v1/containers/{id}/bucket-request` carries one presigned S3 request to it.
//!
//! The engine image has no shell and no HTTP client, so it is set up with its own
//! `garage json-api`, and a request is made from a throwaway container on the bucket's network,
//! as a probe is.

use proto::names;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bollard::Docker;
use bollard::exec::{CreateExecOptions, StartExecResults};
use futures_util::StreamExt;
use proto::bucket::{
	BucketRequest, BucketResponse, BucketSetup, BucketState, MAX_OBJECT_BYTES, S3_PORT,
};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

use crate::backup::exit_code;
use crate::model_download::IMAGE;
use crate::podman::{ContainerSpec, Podman};

/// Longest a request takes, the image pull included.
const REQUEST_TIMEOUT: Duration = Duration::from_mins(5);
const MEMORY_BYTES: i64 = 256 << 20;
static COUNTER: AtomicU64 = AtomicU64::new(0);

/// Reads `/io/request.json` and `/io/body`, writes `/io/response` and prints the status. The
/// presigned URL is in a file, never in the container's arguments.
const SCRIPT: &str = r#"
import json, os, urllib.error, urllib.request
r = json.load(open("/io/request.json"))
body = open("/io/body", "rb").read() if os.path.exists("/io/body") else None
request = urllib.request.Request(r["url"], data=body, method=r["method"])
if body is not None:
    request.add_header("content-type", "application/octet-stream")
try:
    with urllib.request.urlopen(request, timeout=60) as response:
        status, data = response.status, response.read(r["max"] + 1)
except urllib.error.HTTPError as e:
    status, data = e.code, e.read(65536)
if len(data) > r["max"]:
    status, data = 413, b""
open("/io/response", "wb").write(data)
print(json.dumps({"status": status}))
"#;

/// Runs one admin call of the engine. The payload goes through stdin, so no key is ever in a
/// process's arguments.
async fn admin(
	docker: &Docker,
	container: &str,
	endpoint: &str,
	payload: &Value,
) -> Result<Value, String> {
	let created = docker
		.create_exec(
			container,
			CreateExecOptions::<String> {
				attach_stdin: Some(true),
				attach_stdout: Some(true),
				attach_stderr: Some(true),
				cmd: Some(
					["/garage", "json-api", endpoint, "-"]
						.map(str::to_owned)
						.to_vec(),
				),
				..Default::default()
			},
		)
		.await
		.map_err(|e| format!("create exec in {container}: {e}"))?;
	let StartExecResults::Attached {
		mut output,
		mut input,
	} = docker
		.start_exec(&created.id, None)
		.await
		.map_err(|e| format!("start exec in {container}: {e}"))?
	else {
		return Err("exec started detached".to_owned());
	};
	input
		.write_all(payload.to_string().as_bytes())
		.await
		.map_err(|e| format!("cannot write to garage: {e}"))?;
	input
		.shutdown()
		.await
		.map_err(|e| format!("cannot write to garage: {e}"))?;
	let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
	while let Some(item) = output.next().await {
		match item.map_err(|e| format!("exec stream: {e}"))? {
			bollard::container::LogOutput::StdErr { message } => stderr.extend_from_slice(&message),
			other => stdout.extend_from_slice(&other.into_bytes()),
		}
	}
	if exit_code(docker, &created.id).await? != 0 {
		let stderr = String::from_utf8_lossy(&stderr);
		let reason = stderr
			.lines()
			.find_map(|l| l.strip_prefix("Error: "))
			.unwrap_or("the engine gave no reason");
		return Err(format!("{endpoint}: {reason}"));
	}
	serde_json::from_slice(&stdout).map_err(|e| format!("{endpoint} answered no JSON: {e}"))
}

/// The key ids the engine holds.
fn key_ids(list: &Value) -> Vec<&str> {
	list.as_array()
		.into_iter()
		.flatten()
		.filter_map(|k| k["id"].as_str())
		.collect()
}

/// The engine's admin API.
trait Engine {
	fn call(
		&self,
		endpoint: &str,
		payload: Value,
	) -> impl Future<Output = Result<Value, String>> + Send;
}

/// `garage json-api` in the engine's container.
struct Exec<'a> {
	docker: &'a Docker,
	container: &'a str,
}

impl Engine for Exec<'_> {
	async fn call(&self, endpoint: &str, payload: Value) -> Result<Value, String> {
		admin(self.docker, self.container, endpoint, &payload).await
	}
}

/// The bucket under the global alias of `by_name`, `None` when the engine says it has none.
/// Any other failure says nothing about that, so it must not lead to [`adopt`] or to a new,
/// empty bucket.
async fn find(engine: &(impl Engine + Sync), by_name: &Value) -> Result<Option<Value>, String> {
	let mut tries = 0;
	loop {
		match engine.call("GetBucketInfo", by_name.clone()).await {
			Ok(bucket) => return Ok(Some(bucket)),
			Err(e) if e.contains("NoSuchBucket") => return Ok(None),
			Err(e) if tries >= 30 => return Err(e),
			Err(_) => tries += 1,
		}
		tokio::time::sleep(Duration::from_secs(1)).await;
	}
}

/// A data volume a deleted or restored bucket left already holds a bucket under another name:
/// it is renamed, so its objects are the new bucket's.
async fn adopt(engine: &(impl Engine + Sync), alias: &str) -> Result<(), String> {
	let held = engine.call("ListBuckets", json!({})).await?;
	let Some([only]) = held.as_array().map(Vec::as_slice) else {
		return Ok(());
	};
	let (Some(id), old) = (only["id"].as_str(), only["globalAliases"].as_array()) else {
		return Ok(());
	};
	engine
		.call(
			"AddBucketAlias",
			json!({ "bucketId": id, "globalAlias": alias }),
		)
		.await?;
	for old in old.into_iter().flatten().filter(|old| *old != alias) {
		engine
			.call(
				"RemoveBucketAlias",
				json!({ "bucketId": id, "globalAlias": old }),
			)
			.await?;
	}
	Ok(())
}

/// Makes the engine match `setup`.
///
/// # Errors
/// A message safe to show the bucket's owner: it never holds a key.
pub async fn apply(
	docker: &Docker,
	container: &str,
	setup: &BucketSetup,
) -> Result<BucketState, String> {
	set_up(&Exec { docker, container }, setup).await
}

async fn set_up(engine: &(impl Engine + Sync), setup: &BucketSetup) -> Result<BucketState, String> {
	// A fresh engine takes a moment to lay out its single node.
	let mut tries = 0;
	let held = loop {
		match engine.call("ListKeys", json!({})).await {
			Ok(keys) => break keys,
			Err(e) if tries >= 60 => return Err(e),
			Err(_) => tries += 1,
		}
		tokio::time::sleep(Duration::from_secs(1)).await;
	};
	let by_name = json!({ "globalAlias": setup.web_alias });
	let mut bucket = find(engine, &by_name).await?;
	if bucket.is_none() {
		adopt(engine, &setup.web_alias).await?;
		bucket = find(engine, &by_name).await?;
	}
	let bucket = if let Some(bucket) = bucket {
		bucket
	} else {
		let mut tries = 0;
		loop {
			match engine.call("CreateBucket", by_name.clone()).await {
				Ok(made) => break made,
				Err(e) if tries >= 30 => return Err(e),
				Err(_) => tries += 1,
			}
			tokio::time::sleep(Duration::from_secs(1)).await;
		}
	};
	let id = bucket["id"]
		.as_str()
		.ok_or("the engine gave the bucket no id")?
		.to_owned();
	let held = key_ids(&held);
	for key in &setup.keys {
		if !held.contains(&key.access_key_id.as_str()) {
			engine
				.call(
					"ImportKey",
					json!({
						"accessKeyId": key.access_key_id,
						"secretAccessKey": key.secret_access_key,
						"name": "podkit",
					}),
				)
				.await?;
		}
		engine
			.call(
				"AllowBucketKey",
				json!({
					"bucketId": id,
					"accessKeyId": key.access_key_id,
					"permissions": { "read": true, "write": true, "owner": true },
				}),
			)
			.await?;
		engine
			.call(
				"AddBucketAlias",
				json!({ "bucketId": id, "accessKeyId": key.access_key_id, "localAlias": setup.name }),
			)
			.await?;
	}
	for old in held {
		if !setup.keys.iter().any(|k| k.access_key_id == old) {
			engine.call("DeleteKey", json!({ "id": old })).await?;
		}
	}
	let website = if setup.website {
		json!({ "enabled": true, "indexDocument": "index.html" })
	} else {
		json!({ "enabled": false })
	};
	let info = engine
		.call(
			"UpdateBucket",
			json!({
				"id": id,
				"body": {
					"websiteAccess": website,
					"quotas": { "maxSize": setup.quota_bytes, "maxObjects": null },
				},
			}),
		)
		.await?;
	Ok(BucketState {
		bytes: info["bytes"].as_u64().unwrap_or_default(),
		objects: info["objects"].as_u64().unwrap_or_default(),
	})
}

/// Refuses a request that goes anywhere but the S3 port of bucket `host`.
///
/// # Errors
/// A message naming what is wrong.
pub fn validate(host: &str, request: &BucketRequest) -> Result<(), String> {
	if !matches!(request.method.as_str(), "GET" | "PUT" | "DELETE") {
		return Err("unsupported method".to_owned());
	}
	if !request
		.url
		.starts_with(&format!("http://{host}:{S3_PORT}/"))
		|| request.url.chars().any(|c| c.is_control() || c == ' ')
	{
		return Err("the request does not go to this bucket".to_owned());
	}
	Ok(())
}

/// Makes `request` from a container on `network`. `dir` is a scratch folder of the agent.
///
/// # Errors
/// The helper container could not be run. An error status of the engine is not an error.
pub async fn request(
	podman: &Podman,
	dir: &Path,
	network: &str,
	request: &BucketRequest,
) -> Result<BucketResponse, String> {
	if podman
		.inspect_image(IMAGE)
		.await
		.map_err(|e| format!("image check failed: {e}"))?
		.is_none()
	{
		let mut pull = std::pin::pin!(podman.pull_image(IMAGE));
		while let Some(item) = pull.next().await {
			item.map_err(|e| format!("image pull failed: {e}"))?;
		}
	}
	let name = names::Helper::BucketIo {
		pid: std::process::id(),
		seq: COUNTER.fetch_add(1, Ordering::Relaxed),
	}
	.name();
	let io: PathBuf = dir.join("bucket-io").join(&name);
	let result = tokio::time::timeout(REQUEST_TIMEOUT, run(podman, &io, &name, network, request))
		.await
		.unwrap_or_else(|_| Err("the request did not finish".to_owned()));
	if let Err(e) = podman.remove(&name).await {
		tracing::warn!(container = %name, error = %e, "removing the bucket request container failed");
	}
	if let Err(e) = tokio::fs::remove_dir_all(&io).await {
		tracing::warn!(error = %e, "removing the bucket request folder failed");
	}
	result
}

async fn run(
	podman: &Podman,
	io: &Path,
	name: &str,
	network: &str,
	request: &BucketRequest,
) -> Result<BucketResponse, String> {
	let write = |e: std::io::Error| format!("cannot write the request: {e}");
	tokio::fs::create_dir_all(io).await.map_err(write)?;
	// The presigned URL and the object are only for this agent's user.
	tokio::fs::set_permissions(io, std::os::unix::fs::PermissionsExt::from_mode(0o700))
		.await
		.map_err(write)?;
	let spec = json!({ "method": request.method, "url": request.url, "max": MAX_OBJECT_BYTES });
	tokio::fs::write(io.join("request.json"), spec.to_string())
		.await
		.map_err(write)?;
	if let Some(body) = &request.body {
		let bytes = STANDARD
			.decode(body)
			.map_err(|_| "the body is not base64".to_owned())?;
		tokio::fs::write(io.join("body"), bytes)
			.await
			.map_err(write)?;
	}
	podman
		.create_container(ContainerSpec {
			name: name.to_owned(),
			image: IMAGE.to_owned(),
			command: Some(vec![
				"python3".to_owned(),
				"-c".to_owned(),
				SCRIPT.to_owned(),
			]),
			network: network.to_owned(),
			labels: vec![("podkit.probe".to_owned(), "bucket".to_owned())],
			binds: vec![format!("{}:/io:Z", io.display())],
			memory_bytes: Some(MEMORY_BYTES),
			cpu_cores: Some(0.5),
			..Default::default()
		})
		.await
		.map_err(|e| format!("request container create failed: {e}"))?;
	podman
		.start(name)
		.await
		.map_err(|e| format!("request container start failed: {e}"))?;
	let mut text = String::new();
	let mut logs = std::pin::pin!(podman.logs(name, None, true));
	while let Some(item) = logs.next().await {
		let chunk = item.map_err(|e| format!("reading the answer failed: {e}"))?;
		text.push_str(&String::from_utf8_lossy(chunk.as_ref()));
	}
	let status = text
		.lines()
		.rev()
		.find_map(|line| serde_json::from_str::<Value>(line).ok()?["status"].as_u64())
		.and_then(|s| u16::try_from(s).ok())
		.ok_or("the bucket could not be reached")?;
	let body = tokio::fs::read(io.join("response"))
		.await
		.map_err(|e| format!("cannot read the answer: {e}"))?;
	Ok(BucketResponse {
		status,
		body: STANDARD.encode(body),
	})
}

#[cfg(test)]
mod tests {
	use std::sync::Mutex;

	use super::*;

	/// Holds one bucket under `alias`; the first `GetBucketInfo` fails with `hiccup`.
	struct Fake {
		alias: &'static str,
		hiccup: Mutex<Option<&'static str>>,
		asked: Mutex<Vec<String>>,
	}

	impl Engine for Fake {
		#[allow(clippy::unused_async_trait_impl, reason = "the double answers at once")]
		async fn call(&self, endpoint: &str, payload: Value) -> Result<Value, String> {
			self.asked.lock().unwrap().push(endpoint.to_owned());
			match endpoint {
				"ListKeys" => Ok(json!([])),
				"ListBuckets" => Ok(json!([{ "id": "b1", "globalAliases": [self.alias] }])),
				"GetBucketInfo" => {
					if let Some(e) = self.hiccup.lock().unwrap().take() {
						return Err(e.to_owned());
					}
					let added = self
						.asked
						.lock()
						.unwrap()
						.iter()
						.any(|a| a == "AddBucketAlias");
					if payload["globalAlias"] == self.alias || added {
						Ok(json!({ "id": "b1" }))
					} else {
						Err("GetBucketInfo: NoSuchBucket (404): Bucket not found".to_owned())
					}
				}
				_ => Ok(json!({ "id": "b1" })),
			}
		}
	}

	async fn asked(alias: &'static str, hiccup: Option<&'static str>) -> Vec<String> {
		let engine = Fake {
			alias,
			hiccup: Mutex::new(hiccup),
			asked: Mutex::default(),
		};
		let setup = BucketSetup {
			name: "media".to_owned(),
			web_alias: "web-now".to_owned(),
			keys: Vec::new(),
			quota_bytes: 1,
			website: false,
		};
		set_up(&engine, &setup).await.unwrap();
		engine.asked.into_inner().unwrap()
	}

	#[tokio::test]
	async fn a_failed_lookup_does_not_move_aliases_or_create_a_bucket() {
		let asked = asked("web-now", Some("GetBucketInfo: the engine gave no reason")).await;
		assert!(
			!asked.iter().any(|a| matches!(
				a.as_str(),
				"ListBuckets" | "RemoveBucketAlias" | "CreateBucket"
			)),
			"{asked:?}"
		);
	}

	#[tokio::test]
	async fn a_volume_that_holds_another_bucket_is_adopted() {
		let asked = asked("web-old", None).await;
		assert!(asked.iter().any(|a| a == "RemoveBucketAlias"), "{asked:?}");
		assert!(!asked.iter().any(|a| a == "CreateBucket"), "{asked:?}");
	}

	#[test]
	fn requests_go_to_the_bucket_and_nowhere_else() {
		let request = |method: &str, url: &str| BucketRequest {
			method: method.to_owned(),
			url: url.to_owned(),
			body: None,
		};
		let ok = |m, u| validate("podkit-bucket-7", &request(m, u)).is_ok();
		assert!(ok("GET", "http://podkit-bucket-7:3900/media?x=1"));
		assert!(!ok("GET", "http://podkit-bucket-8:3900/media"));
		assert!(!ok("GET", "http://podkit-bucket-7:3901/media"));
		assert!(!ok("GET", "http://podkit-bucket-7:3900@10.0.0.1/media"));
		assert!(!ok("GET", "http://169.254.169.254/"));
		assert!(!ok("POST", "http://podkit-bucket-7:3900/media"));
	}
}

#[cfg(test)]
mod exec_tests;
