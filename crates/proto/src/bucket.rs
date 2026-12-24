//! A storage bucket: one Garage container per bucket, set up and reached through the agent.

use serde::{Deserialize, Serialize};

/// The agent configures a bucket's engine and carries the console's requests to it.
pub const FEATURE_BUCKETS: &str = "buckets";

/// Where the engine serves the S3 API inside its container.
pub const S3_PORT: u16 = 3900;
/// Where it serves anonymous reads, by the bucket's unguessable global name only.
pub const WEB_PORT: u16 = 3902;

/// The container name a bucket answers to on its environment's network.
#[must_use]
pub fn host(bucket: i64) -> String {
	format!("podkit-bucket-{bucket}")
}

/// The most bytes one console request carries in either direction.
pub const MAX_OBJECT_BYTES: usize = 25 * 1024 * 1024;

/// A key pair that may read and write the bucket.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BucketKey {
	/// `GK` and 24 hex digits.
	pub access_key_id: String,
	/// 64 hex digits.
	pub secret_access_key: String,
}

impl std::fmt::Debug for BucketKey {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("BucketKey")
			.field("access_key_id", &self.access_key_id)
			.finish_non_exhaustive()
	}
}

/// `PUT /v1/containers/{id}/bucket`: what the engine must look like. Idempotent; every key that
/// is not listed stops working.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BucketSetup {
	/// The name the listed keys know the bucket by.
	pub name: String,
	/// The only name anonymous reads resolve: random, so only the proxy knows it.
	pub web_alias: String,
	/// Every key that may use the bucket.
	pub keys: Vec<BucketKey>,
	/// The most the stored objects may add up to; the engine enforces it.
	pub quota_bytes: u64,
	/// Anonymous reads on [`WEB_PORT`].
	pub website: bool,
}

/// What the engine holds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BucketState {
	/// The stored objects, added up.
	pub bytes: u64,
	/// How many there are.
	pub objects: u64,
}

/// `POST /v1/containers/{id}/bucket-request`: one presigned S3 request to the bucket.
#[derive(Clone, Serialize, Deserialize)]
pub struct BucketRequest {
	/// `GET`, `PUT` or `DELETE`.
	pub method: String,
	/// A presigned `http://podkit-bucket-{id}:3900/...` URL.
	pub url: String,
	/// Base64, for a `PUT`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub body: Option<String>,
}

/// The engine's answer to a [`BucketRequest`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BucketResponse {
	/// The HTTP status.
	pub status: u16,
	/// Base64.
	pub body: String,
}
