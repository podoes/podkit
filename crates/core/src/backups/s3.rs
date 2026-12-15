//! Presigned requests against a backup target. The control plane never
//! streams dump bytes: the agent uploads and downloads through these urls.

use std::time::Duration;

use time::OffsetDateTime;

use reqwest::StatusCode;
use rusty_s3::actions::{CompleteMultipartUploadResponse, CreateMultipartUpload, ListObjectsV2};
use rusty_s3::{Bucket, Credentials, S3Action, UrlStyle};
use url::Url;

use super::BackupTarget;
use crate::net::outbound::{Denied, Outbound};

/// The policy refused the endpoint. Said like a request that failed, so it is no way to learn
/// what is on the network.
#[allow(clippy::needless_pass_by_value)]
fn denied(d: Denied) -> S3Error {
	tracing::warn!(
		reason = d.reason(),
		"backup storage: the endpoint was refused"
	);
	S3Error::Request("storage cannot be reached".to_owned())
}

/// Long enough for a large dump to transfer on a slow link.
const SIGNATURE_TTL: Duration = Duration::from_hours(1);

/// The S3 operations a backup needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
	Put,
	Get,
	Delete,
}

/// Messages never contain a presigned url, since its query carries a
/// signature.
#[derive(Debug, thiserror::Error)]
pub enum S3Error {
	#[error("invalid backup target endpoint: {0}")]
	Endpoint(String),
	#[error("invalid backup target bucket: {0}")]
	Bucket(String),
	#[error("storage request failed: {0}")]
	Request(String),
	#[error("storage answered {0}")]
	Status(StatusCode),
}

/// Builds the bucket for an endpoint. Fails when the endpoint cannot address
/// the bucket, e.g. virtual-host style on an IP address.
///
/// # Errors
/// [`S3Error::Bucket`] with the reason.
pub fn bucket(
	endpoint: Url,
	path_style: bool,
	name: &str,
	region: &str,
) -> Result<Bucket, S3Error> {
	let style = if path_style {
		UrlStyle::Path
	} else {
		UrlStyle::VirtualHost
	};
	Bucket::new(endpoint, style, name.to_owned(), region.to_owned())
		.map_err(|e| S3Error::Bucket(e.to_string()))
}

/// A url that performs `method` on `key` for the next hour.
///
/// # Errors
/// [`S3Error`] when the stored endpoint or bucket cannot form a url.
pub fn presign(
	target: &BackupTarget,
	secret: &str,
	method: Method,
	key: &str,
) -> Result<Url, S3Error> {
	let endpoint = Url::parse(&target.endpoint).map_err(|e| S3Error::Endpoint(e.to_string()))?;
	let bucket = bucket(endpoint, target.path_style, &target.bucket, &target.region)?;
	let credentials = Credentials::new(target.access_key_id.clone(), secret.to_owned());
	Ok(match method {
		Method::Put => bucket
			.put_object(Some(&credentials), key)
			.sign(SIGNATURE_TTL),
		Method::Get => bucket
			.get_object(Some(&credentials), key)
			.sign(SIGNATURE_TTL),
		Method::Delete => bucket
			.delete_object(Some(&credentials), key)
			.sign(SIGNATURE_TTL),
	})
}

/// Deletes `key` from the target. An object that is already gone counts as
/// deleted.
///
/// # Errors
/// [`S3Error`] when the request cannot be sent or storage refuses it.
pub async fn delete(
	http: &Outbound,
	target: &BackupTarget,
	secret: &str,
	key: &str,
) -> Result<(), S3Error> {
	let url = presign(target, secret, Method::Delete, key)?;
	let response = http
		.request(reqwest::Method::DELETE, url.as_str())
		.await
		.map_err(denied)?
		.send()
		.await
		.map_err(|e| S3Error::Request(e.without_url().to_string()))?;
	match response.status() {
		StatusCode::OK | StatusCode::NO_CONTENT | StatusCode::NOT_FOUND => Ok(()),
		status => Err(S3Error::Status(status)),
	}
}

/// Checks that the bucket answers and accepts the keys: a signed read of an object that
/// is not there. "Not found" means the keys and the bucket work; a refusal says which
/// part is wrong.
///
/// # Errors
/// [`S3Error`] when the request cannot be sent or storage refuses it.
pub async fn probe(http: &Outbound, target: &BackupTarget, secret: &str) -> Result<(), S3Error> {
	let url = presign(target, secret, Method::Get, ".podkit-connection-test")?;
	let response = http
		.request(reqwest::Method::GET, url.as_str())
		.await
		.map_err(denied)?
		.timeout(Duration::from_secs(10))
		.send()
		.await
		.map_err(|e| S3Error::Request(e.without_url().to_string()))?;
	match response.status() {
		StatusCode::OK => Ok(()),
		// A missing object is the expected answer; a missing bucket is the real failure.
		StatusCode::NOT_FOUND => {
			// A bucket error is a few hundred bytes; storage that sends more is not asked for it.
			let body = crate::net::outbound::read_capped(response, 64 * 1024)
				.await
				.unwrap_or_default();
			if String::from_utf8_lossy(&body).contains("NoSuchBucket") {
				Err(S3Error::Bucket("the bucket does not exist".to_owned()))
			} else {
				Ok(())
			}
		}
		status => Err(S3Error::Status(status)),
	}
}

/// What a multipart upload sends the object store; see
/// <https://docs.aws.amazon.com/AmazonS3/latest/API/API_CreateMultipartUpload.html>,
/// `UploadPart`, `CompleteMultipartUpload` and `AbortMultipartUpload` on the same
/// site. Garage implements them: <https://garagehq.deuxfleurs.fr/documentation/reference-manual/s3-compatibility/>.
/// The control plane makes the three small requests itself and hands the agent one
/// presigned `UploadPart` url per part, since an upload id is part of every part's
/// signature.
const MULTIPART_TIMEOUT: Duration = Duration::from_mins(15);

fn actions(target: &BackupTarget, secret: &str) -> Result<(Bucket, Credentials), S3Error> {
	let endpoint = Url::parse(&target.endpoint).map_err(|e| S3Error::Endpoint(e.to_string()))?;
	Ok((
		bucket(endpoint, target.path_style, &target.bucket, &target.region)?,
		Credentials::new(target.access_key_id.clone(), secret.to_owned()),
	))
}

async fn body_text(response: reqwest::Response) -> Result<String, S3Error> {
	let status = response.status();
	// An answer to a multipart request is a small XML document.
	let body = crate::net::outbound::read_capped(response, 1 << 20)
		.await
		.map_err(|_| S3Error::Request("storage answer could not be read".to_owned()))?;
	if status.is_success() {
		Ok(String::from_utf8_lossy(&body).into_owned())
	} else {
		Err(S3Error::Status(status))
	}
}

/// Starts a multipart upload of `key` and returns its upload id.
///
/// # Errors
/// [`S3Error`] when the request cannot be sent, storage refuses it or answers
/// something that is not an upload id.
pub async fn create_multipart(
	http: &Outbound,
	target: &BackupTarget,
	secret: &str,
	key: &str,
) -> Result<String, S3Error> {
	let (bucket, credentials) = actions(target, secret)?;
	let url = bucket
		.create_multipart_upload(Some(&credentials), key)
		.sign(SIGNATURE_TTL);
	let response = http
		.request(reqwest::Method::POST, url.as_str())
		.await
		.map_err(denied)?
		.timeout(MULTIPART_TIMEOUT)
		.send()
		.await
		.map_err(|e| S3Error::Request(e.without_url().to_string()))?;
	let body = body_text(response).await?;
	CreateMultipartUpload::parse_response(&body)
		.map(|r| r.upload_id().to_owned())
		.map_err(|_| S3Error::Request("storage did not answer with an upload id".to_owned()))
}

/// Presigned `UploadPart` urls for parts `1..=count`, in order.
///
/// # Errors
/// [`S3Error`] when the stored endpoint or bucket cannot form a url.
pub fn part_urls(
	target: &BackupTarget,
	secret: &str,
	key: &str,
	upload_id: &str,
	count: u16,
) -> Result<Vec<Url>, S3Error> {
	let (bucket, credentials) = actions(target, secret)?;
	Ok((1..=count)
		.map(|n| {
			bucket
				.upload_part(Some(&credentials), key, n, upload_id)
				.sign(SIGNATURE_TTL)
		})
		.collect())
}

/// Completes the upload from the parts' `ETag`s, given in part order.
///
/// # Errors
/// [`S3Error`] when the request cannot be sent or storage refuses it. S3 may
/// answer 200 and report the failure in the body, which counts as a refusal.
pub async fn complete_multipart(
	http: &Outbound,
	target: &BackupTarget,
	secret: &str,
	key: &str,
	upload_id: &str,
	etags: &[String],
) -> Result<(), S3Error> {
	let (bucket, credentials) = actions(target, secret)?;
	let action = bucket.complete_multipart_upload(
		Some(&credentials),
		key,
		upload_id,
		etags.iter().map(String::as_str),
	);
	let url = action.clone().sign(SIGNATURE_TTL);
	let response = http
		.request(reqwest::Method::POST, url.as_str())
		.await
		.map_err(denied)?
		.timeout(MULTIPART_TIMEOUT)
		.body(action.body())
		.send()
		.await
		.map_err(|e| S3Error::Request(e.without_url().to_string()))?;
	let body = body_text(response).await?;
	CompleteMultipartUploadResponse::parse(&body)
		.map(drop)
		.map_err(|_| S3Error::Request("storage did not complete the upload".to_owned()))
}

/// Throws away the parts of an upload that will not be completed, so they stop
/// costing storage. An upload that is already gone counts as aborted.
///
/// # Errors
/// [`S3Error`] when the request cannot be sent or storage refuses it.
pub async fn abort_multipart(
	http: &Outbound,
	target: &BackupTarget,
	secret: &str,
	key: &str,
	upload_id: &str,
) -> Result<(), S3Error> {
	let (bucket, credentials) = actions(target, secret)?;
	let url = bucket
		.abort_multipart_upload(Some(&credentials), key, upload_id)
		.sign(SIGNATURE_TTL);
	let response = http
		.request(reqwest::Method::DELETE, url.as_str())
		.await
		.map_err(denied)?
		.timeout(Duration::from_secs(30))
		.send()
		.await
		.map_err(|e| S3Error::Request(e.without_url().to_string()))?;
	match response.status() {
		StatusCode::OK | StatusCode::NO_CONTENT | StatusCode::NOT_FOUND => Ok(()),
		status => Err(S3Error::Status(status)),
	}
}

/// An object found by [`list`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
	pub key: String,
	/// When the target stored it.
	pub last_modified: OffsetDateTime,
}

/// A listing stops here: a million objects is a prefix that is not what it should be.
const MAX_LIST_PAGES: usize = 1000;

/// S3 answers keys URL-encoded (`+` is a space) because the request asks it to.
fn decode_key(key: &str) -> String {
	url::form_urlencoded::parse(format!("k={key}").as_bytes())
		.next()
		.map(|(_, v)| v.into_owned())
		.unwrap_or_default()
}

/// Every object under `prefix`, in the order the target lists them (by key).
///
/// # Errors
/// [`S3Error`] when a request cannot be sent, storage refuses it or answers something that
/// is not a listing.
pub async fn list(
	http: &Outbound,
	target: &BackupTarget,
	secret: &str,
	prefix: &str,
) -> Result<Vec<Listed>, S3Error> {
	let (bucket, credentials) = actions(target, secret)?;
	let mut found = Vec::new();
	let mut token: Option<String> = None;
	for _ in 0..MAX_LIST_PAGES {
		let mut action = bucket.list_objects_v2(Some(&credentials));
		action.with_prefix(prefix);
		if let Some(token) = &token {
			action.with_continuation_token(token.as_str());
		}
		let url = action.sign(SIGNATURE_TTL);
		let response = http
			.request(reqwest::Method::GET, url.as_str())
			.await
			.map_err(denied)?
			.timeout(Duration::from_secs(60))
			.send()
			.await
			.map_err(|e| S3Error::Request(e.without_url().to_string()))?;
		let body = body_text(response).await?;
		let page = ListObjectsV2::parse_response(&body)
			.map_err(|_| S3Error::Request("storage did not answer with a listing".to_owned()))?;
		for object in page.contents {
			let modified = object
				.last_modified
				.as_deref()
				.and_then(|t| {
					OffsetDateTime::parse(t, &time::format_description::well_known::Rfc3339).ok()
				})
				.ok_or_else(|| {
					S3Error::Request("storage listed an object without a time".to_owned())
				})?;
			found.push(Listed {
				key: decode_key(&object.key),
				last_modified: modified,
			});
		}
		match page.next_continuation_token {
			Some(next) => token = Some(next),
			None => return Ok(found),
		}
	}
	Err(S3Error::Request(
		"storage listed too many objects".to_owned(),
	))
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::ids::{BackupTargetId, TeamId};

	fn target(endpoint: &str, path_style: bool) -> BackupTarget {
		BackupTarget {
			id: BackupTargetId(1),
			team_id: TeamId(1),
			name: "local".to_owned(),
			endpoint: endpoint.to_owned(),
			region: "us-east-1".to_owned(),
			bucket: "podkit".to_owned(),
			path_style,
			prefix: String::new(),
			access_key_id: "AKIDEXAMPLE".to_owned(),
			secret_access_key: Vec::new(),
			created_at: OffsetDateTime::UNIX_EPOCH,
		}
	}

	async fn storage_answering(status: u16, body: String) -> String {
		let router = axum::Router::new().fallback(move || {
			let body = body.clone();
			async move { (axum::http::StatusCode::from_u16(status).unwrap(), body) }
		});
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let url = format!("http://{}", listener.local_addr().unwrap());
		tokio::spawn(async move {
			axum::serve(listener, router).await.unwrap();
		});
		url
	}

	#[tokio::test]
	async fn the_probe_reads_a_small_error_body_and_not_an_endless_one() {
		#[allow(deprecated)]
		let _ = rustls::crypto::ring::default_provider().install_default();
		let http = Outbound::new(false, Vec::new()).unwrap();
		http.loopback_ok(true);
		let small = storage_answering(404, "<Error><Code>NoSuchBucket</Code></Error>".into()).await;
		let err = probe(&http, &target(&small, true), "secret")
			.await
			.unwrap_err();
		assert!(matches!(err, S3Error::Bucket(_)), "{err:?}");
		let long = format!("{}<Code>NoSuchBucket</Code>", " ".repeat(128 * 1024));
		let endless = storage_answering(404, long).await;
		probe(&http, &target(&endless, true), "secret")
			.await
			.expect("a body past the cap is not searched");
	}

	#[test]
	fn presigned_put_addresses_the_bucket_by_path_and_is_signed() {
		let url = presign(
			&target("http://127.0.0.1:9000", true),
			"secret",
			Method::Put,
			"team/databases/1/2.sql.gz",
		)
		.unwrap();
		assert_eq!(url.host_str(), Some("127.0.0.1"));
		assert_eq!(url.port(), Some(9000));
		assert_eq!(url.path(), "/podkit/team/databases/1/2.sql.gz");
		assert!(url.query_pairs().any(|(k, _)| k == "X-Amz-Signature"));
	}

	#[test]
	fn virtual_host_style_moves_the_bucket_into_the_host() {
		let url = presign(
			&target("https://s3.example.com", false),
			"secret",
			Method::Get,
			"a.sql.gz",
		)
		.unwrap();
		assert_eq!(url.host_str(), Some("podkit.s3.example.com"));
		assert_eq!(url.path(), "/a.sql.gz");
	}

	#[test]
	fn listed_keys_are_url_decoded() {
		assert_eq!(decode_key("a%20b/c+d.gz"), "a b/c d.gz");
		assert_eq!(decode_key("pitr/db-1/wal/0000.gz"), "pitr/db-1/wal/0000.gz");
	}

	#[test]
	fn virtual_host_style_cannot_address_an_ip_endpoint() {
		let err = presign(
			&target("http://127.0.0.1:9000", false),
			"secret",
			Method::Get,
			"a.sql.gz",
		)
		.unwrap_err();
		assert!(matches!(err, S3Error::Bucket(_)));
	}
}
