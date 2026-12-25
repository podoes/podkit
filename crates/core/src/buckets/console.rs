//! The object console: list, upload, download and delete small objects. Every request is
//! presigned here and made by the bucket's server, on the bucket's own network. Object data is
//! as secret as the keys that read it.

use std::time::Duration;

use axum::body::Bytes;
use axum::http::Method;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use proto::bucket::{BucketRequest, BucketResponse, MAX_OBJECT_BYTES};
use rusty_s3::actions::ListObjectsV2;
use rusty_s3::{Bucket as S3Bucket, Credentials, S3Action, UrlStyle};
use serde::Serialize;

use super::{Bucket, BucketStatus, REGION, run, service};
use crate::audit::{self, Diff, Target};
use crate::auth::permission::{Action, Resource, authorize};
use crate::auth::tokens::require_reveal;
use crate::error::{AppResult, ServerError};
use crate::ids::{BucketId, ProjectId, TeamId, UserId};
use crate::jobs::JobKind;
use crate::state::AppState;
use crate::throttle;

/// Enough for any request; the URL never leaves the control plane and the agent.
const SIGNATURE_TTL: Duration = Duration::from_mins(10);
/// The agent may have to pull its helper image first.
const REQUEST_TIMEOUT: Duration = Duration::from_mins(6);
const REQUESTS_PER_MINUTE: i64 = 60;
/// Objects one page shows.
const PAGE: &str = "100";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Object {
	pub key: String,
	pub size: u64,
	/// RFC 3339, as the engine says it.
	pub modified: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "BucketsConsolePage"))]
pub struct Page {
	pub objects: Vec<Object>,
	/// Asks for the next page.
	pub next: Option<String>,
}

struct Open {
	bucket: Bucket,
	s3: S3Bucket,
	credentials: Credentials,
}

/// The checks every console request passes, as the database data view does.
async fn open(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: BucketId,
	action: Action,
) -> AppResult<Open> {
	authorize(&s.db, user, team, action, Resource::Bucket).await?;
	require_reveal()?;
	let bucket = service::scoped(&s.db, team, project, id).await?;
	if bucket.status != BucketStatus::Running {
		return Err(ServerError::Conflict(
			"the bucket is not running".to_owned(),
		));
	}
	throttle::book(
		&s.db,
		&format!("o:{}", user.0),
		REQUESTS_PER_MINUTE,
		time::Duration::minutes(1),
	)
	.await?;
	let secret = s.secrets.decrypt(&bucket.secret_key).map_err(|e| {
		tracing::error!(bucket = bucket.id.0, "decrypt failed: {e}");
		ServerError::Internal
	})?;
	let endpoint = url::Url::parse(&bucket.endpoint()).map_err(|_| ServerError::Internal)?;
	let s3 = S3Bucket::new(endpoint, UrlStyle::Path, bucket.name.clone(), REGION)
		.map_err(|_| ServerError::Internal)?;
	let credentials = Credentials::new(bucket.access_key_id.clone(), secret);
	Ok(Open {
		bucket,
		s3,
		credentials,
	})
}

/// A key the console can address: a URL drops `.` and `..` segments, so it cannot carry them.
fn check_key(key: &str) -> AppResult<&str> {
	if key.is_empty()
		|| key.len() > 1024
		|| key.chars().any(char::is_control)
		|| key.split('/').any(|s| s == "." || s == "..")
	{
		return Err(ServerError::Validation(
			"a key has 1 to 1024 bytes and no . or .. between its slashes".to_owned(),
		));
	}
	Ok(key)
}

/// Sends one request to the bucket through its server, and returns the answer's body.
async fn send(
	s: &AppState,
	open: &Open,
	method: &str,
	url: &url::Url,
	body: Option<&[u8]>,
) -> AppResult<Vec<u8>> {
	let container = open
		.bucket
		.container_id
		.as_deref()
		.ok_or_else(|| ServerError::Conflict("the bucket is not running".to_owned()))?;
	let answer: BucketResponse = run::client(s, &open.bucket)
		.await?
		.json_within(
			REQUEST_TIMEOUT,
			Method::POST,
			&format!("/v1/containers/{container}/bucket-request"),
			Some(&BucketRequest {
				method: method.to_owned(),
				url: url.to_string(),
				body: body.map(|b| STANDARD.encode(b)),
			}),
		)
		.await?;
	match answer.status {
		200..=299 => STANDARD
			.decode(answer.body)
			.map_err(|_| ServerError::Internal),
		404 => Err(ServerError::NotFound),
		413 => Err(too_large()),
		403 => Err(ServerError::Conflict(
			"the bucket refused the request: it may be full".to_owned(),
		)),
		status => Err(ServerError::Conflict(format!(
			"the bucket answered {status}"
		))),
	}
}

fn too_large() -> ServerError {
	ServerError::PayloadTooLarge(format!(
		"the console moves objects of up to {} MB: use an S3 client",
		MAX_OBJECT_BYTES >> 20
	))
}

/// One page of the objects whose key starts with `prefix`; needs `read bucket`.
///
/// # Errors
/// `Forbidden`, `NotFound`, the bucket does not run, or its server cannot reach it.
pub async fn list(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: BucketId,
	prefix: &str,
	after: Option<&str>,
) -> AppResult<Page> {
	let open = open(s, user, team, project, id, Action::Read).await?;
	let mut action = open.s3.list_objects_v2(Some(&open.credentials));
	action.with_prefix(prefix.to_owned());
	action.query_mut().insert("max-keys", PAGE);
	if let Some(after) = after {
		action.with_continuation_token(after.to_owned());
	}
	let body = send(s, &open, "GET", &action.sign(SIGNATURE_TTL), None).await?;
	let page = ListObjectsV2::parse_response(&String::from_utf8_lossy(&body))
		.map_err(|_| ServerError::Conflict("the bucket gave no listing".to_owned()))?;
	Ok(Page {
		objects: page
			.contents
			.into_iter()
			.map(|o| Object {
				key: crate::backups::s3::decode_key(&o.key),
				size: o.size.unwrap_or_default(),
				modified: o.last_modified.unwrap_or_default(),
			})
			.collect(),
		next: page.next_continuation_token,
	})
}

/// The bytes of a small object; needs `read bucket`.
///
/// # Errors
/// As [`list`], or the object is too large for the console.
pub async fn download(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: BucketId,
	key: &str,
) -> AppResult<Bytes> {
	let open = open(s, user, team, project, id, Action::Read).await?;
	let url = open
		.s3
		.get_object(Some(&open.credentials), check_key(key)?)
		.sign(SIGNATURE_TTL);
	let body = send(s, &open, "GET", &url, None).await?;
	audit_object(
		s,
		user,
		team,
		project,
		&open.bucket,
		"bucket.object.download",
		key,
	)
	.await;
	Ok(body.into())
}

/// Stores a small object; needs `update bucket`. The bucket's size limit refuses it when full.
///
/// # Errors
/// As [`list`], or the object is too large for the console.
pub async fn upload(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: BucketId,
	key: &str,
	content: &[u8],
) -> AppResult<()> {
	if content.len() > MAX_OBJECT_BYTES {
		return Err(too_large());
	}
	let open = open(s, user, team, project, id, Action::Update).await?;
	let url = open
		.s3
		.put_object(Some(&open.credentials), check_key(key)?)
		.sign(SIGNATURE_TTL);
	send(s, &open, "PUT", &url, Some(content)).await?;
	audit_object(
		s,
		user,
		team,
		project,
		&open.bucket,
		"bucket.object.upload",
		key,
	)
	.await;
	run::enqueue(s, JobKind::BucketConfigure, &open.bucket).await
}

/// Deletes one object; needs `update bucket`.
///
/// # Errors
/// As [`list`].
pub async fn delete(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: BucketId,
	key: &str,
) -> AppResult<()> {
	let open = open(s, user, team, project, id, Action::Update).await?;
	let url = open
		.s3
		.delete_object(Some(&open.credentials), check_key(key)?)
		.sign(SIGNATURE_TTL);
	send(s, &open, "DELETE", &url, None).await?;
	audit_object(
		s,
		user,
		team,
		project,
		&open.bucket,
		"bucket.object.delete",
		key,
	)
	.await;
	run::enqueue(s, JobKind::BucketConfigure, &open.bucket).await
}

async fn audit_object(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	bucket: &Bucket,
	action: &'static str,
	key: &str,
) {
	audit::log(
		&s.db,
		user,
		team,
		action,
		Target::new("bucket", bucket.id)
			.named(&bucket.name)
			.in_project(project),
		Diff::new().set("key", key.to_owned()),
	)
	.await;
}
