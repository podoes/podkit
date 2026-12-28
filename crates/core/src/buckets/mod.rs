//! Storage buckets (`buckets`): one Garage container per bucket on its environment's network,
//! with its objects on a data volume. Applications and stacks of the environment read its
//! variables with `${{bucket.<name>.<FIELD>}}`.

use std::collections::HashMap;

use proto::bucket::{BucketKey, BucketSetup, S3_PORT, WEB_PORT};
use proto::{
	ContainerOptions, DeploySpec, FileMount, NetworkAttach, PathRoute, Routing, Source, Strategy,
	VolumeMount,
};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::error::{AppResult, ServerError};
use crate::ids::{BucketId, EnvironmentId, ProjectId, ServerId, VolumeId};
use crate::state::AppState;
use crate::{servers, volumes};

pub mod console;
pub mod routes;
pub mod run;
pub mod service;

#[cfg(test)]
mod tests;

pub use routes::router;

/// Garage 2.6.0 (AGPL-3.0, pulled and never redistributed), by the digest of its multi-arch
/// index.
pub const IMAGE: &str = "docker.io/dxflrs/garage@sha256:4b5a318fc9fe2fbec5d3af590eeafe05d83492e6411266fa0b9e215c20264013";
pub const REGION: &str = "garage";
/// What a bucket reserves of the team's quota, and the limit its container runs under.
pub const MEMORY_MB: i32 = 256;
/// See [`MEMORY_MB`].
pub const CPU: f32 = 0.5;

/// The variables a bucket provides, in the order they are shown.
pub const FIELDS: [&str; 6] = [
	"S3_ENDPOINT",
	"S3_BUCKET",
	"S3_REGION",
	"S3_ACCESS_KEY_ID",
	"S3_SECRET_ACCESS_KEY",
	"S3_FORCE_PATH_STYLE",
];

/// Whether what a field resolves to is a secret.
#[must_use]
pub fn is_secret(field: &str) -> bool {
	matches!(field, "S3_ACCESS_KEY_ID" | "S3_SECRET_ACCESS_KEY")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[sqlx(type_name = "varchar", rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
pub enum BucketStatus {
	Pending,
	Running,
	Stopped,
	Failed,
	Deleting,
}

impl BucketStatus {
	#[must_use]
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Pending => "pending",
			Self::Running => "running",
			Self::Stopped => "stopped",
			Self::Failed => "failed",
			Self::Deleting => "deleting",
		}
	}
}

/// What of the bucket the internet reaches.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, sqlx::Type, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[sqlx(type_name = "varchar", rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
pub enum Public {
	#[default]
	Off,
	/// The whole S3 API, signed with the keys.
	Api,
	/// Anonymous `GET` of the objects under a prefix.
	Read,
}

/// Row of `buckets`. The sealed columns never leave this module in the clear except into a
/// container or a reference.
#[derive(Debug, Clone, sqlx::FromRow, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Bucket {
	pub id: BucketId,
	pub environment_id: EnvironmentId,
	pub server_id: ServerId,
	pub volume_id: VolumeId,
	pub name: String,
	pub size_limit_mb: i32,
	#[serde(skip)]
	pub access_key_id: String,
	#[serde(skip)]
	pub secret_key: Vec<u8>,
	#[serde(skip)]
	pub rpc_secret: Vec<u8>,
	#[serde(skip)]
	pub web_alias: String,
	pub status: BucketStatus,
	pub status_message: Option<String>,
	pub container_id: Option<String>,
	/// As the engine last said; `None` until it has.
	pub used_bytes: Option<i64>,
	pub public: Public,
	pub domain: Option<String>,
	pub public_prefix: String,
	/// The internet may still reach the bucket here: a change to `public` or `domain` that no
	/// deploy has applied yet.
	pub former_domain: Option<String>,
	#[cfg_attr(feature = "openapi", schemars(with = "String"))]
	#[serde(serialize_with = "rfc3339")]
	pub keys_at: OffsetDateTime,
	#[cfg_attr(feature = "openapi", schemars(with = "String"))]
	#[serde(serialize_with = "rfc3339")]
	pub created_at: OffsetDateTime,
}

fn rfc3339<S: serde::Serializer>(t: &OffsetDateTime, s: S) -> Result<S::Ok, S::Error> {
	s.serialize_str(
		&t.format(&time::format_description::well_known::Rfc3339)
			.map_err(serde::ser::Error::custom)?,
	)
}

impl Bucket {
	/// Where the applications of its environment reach it.
	#[must_use]
	pub fn endpoint(&self) -> String {
		format!("http://{}:{S3_PORT}", proto::bucket::host(self.id.0))
	}

	/// `1.2 of 10 GB`, or only the limit while the use is not known.
	#[must_use]
	pub fn space(&self) -> String {
		let limit = f64::from(self.size_limit_mb) / 1024.0;
		match self.used_bytes {
			#[allow(clippy::cast_precision_loss, reason = "shown with one decimal")]
			Some(used) => format!("{} of {} GB", gb(used as f64 / 1_073_741_824.0), gb(limit)),
			None => format!("{} GB", gb(limit)),
		}
	}
}

/// One decimal, without a trailing `.0`.
fn gb(value: f64) -> String {
	let text = format!("{value:.1}");
	text.strip_suffix(".0").unwrap_or(&text).to_owned()
}

/// Whether `name` is a valid S3 bucket name podkit takes: 3 to 63 lowercase letters, digits and
/// hyphens, not starting or ending with a hyphen. No dots, so a reference is unambiguous.
#[must_use]
pub fn valid_name(name: &str) -> bool {
	(3..=63).contains(&name.len())
		&& name
			.bytes()
			.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
		&& !name.starts_with('-')
		&& !name.ends_with('-')
}

const COLUMNS: &str = "id, environment_id, server_id, volume_id, name::TEXT AS name, \
	size_limit_mb, access_key_id::TEXT AS access_key_id, secret_key, rpc_secret, \
	web_alias::TEXT AS web_alias, status, status_message, container_id::TEXT AS container_id, \
	used_bytes, public, domain::TEXT AS domain, public_prefix::TEXT AS public_prefix, \
	former_domain::TEXT AS former_domain, keys_at, created_at";

fn sql(text: String) -> sqlx::AssertSqlSafe<String> {
	sqlx::AssertSqlSafe(text)
}

/// # Errors
/// The database fails.
pub async fn find(
	db: impl sqlx::PgExecutor<'_>,
	id: BucketId,
) -> Result<Option<Bucket>, sqlx::Error> {
	sqlx::query_as(sql(format!("SELECT {COLUMNS} FROM buckets WHERE id = $1")))
		.bind(id)
		.fetch_optional(db)
		.await
}

/// The buckets of a project, or of one environment of it, by name.
///
/// # Errors
/// The database fails.
pub async fn list(
	db: impl sqlx::PgExecutor<'_>,
	project: ProjectId,
	environment: Option<EnvironmentId>,
) -> Result<Vec<Bucket>, sqlx::Error> {
	sqlx::query_as(sql(format!(
		"SELECT {COLUMNS} FROM buckets WHERE environment_id IN
			(SELECT id FROM environments WHERE project_id = $1)
			AND ($2::bigint IS NULL OR environment_id = $2)
		ORDER BY name, id"
	)))
	.bind(project)
	.bind(environment)
	.fetch_all(db)
	.await
}

/// The bucket whose data `volume` holds.
///
/// # Errors
/// The database fails.
pub async fn of_volume(
	db: impl sqlx::PgExecutor<'_>,
	volume: VolumeId,
) -> Result<Option<Bucket>, sqlx::Error> {
	sqlx::query_as(sql(format!(
		"SELECT {COLUMNS} FROM buckets WHERE volume_id = $1"
	)))
	.bind(volume)
	.fetch_optional(db)
	.await
}

/// Refuses something that would take a volume away from the bucket that keeps its data on it.
///
/// # Errors
/// `Conflict` naming the bucket, or the database fails.
pub async fn refuse_volume(db: impl sqlx::PgExecutor<'_>, volume: VolumeId) -> AppResult<()> {
	match of_volume(db, volume).await? {
		None => Ok(()),
		Some(bucket) => Err(ServerError::Conflict(format!(
			"this volume holds the data of the storage bucket {}",
			bucket.name
		))),
	}
}

/// The value of one field.
fn value(bucket: &Bucket, secret: &str, field: &str) -> Option<String> {
	Some(match field {
		"S3_ENDPOINT" => bucket.endpoint(),
		"S3_BUCKET" => bucket.name.clone(),
		"S3_REGION" => REGION.to_owned(),
		"S3_ACCESS_KEY_ID" => bucket.access_key_id.clone(),
		"S3_SECRET_ACCESS_KEY" => secret.to_owned(),
		"S3_FORCE_PATH_STYLE" => "true".to_owned(),
		_ => return None,
	})
}

/// Each variable of `bucket` with its value.
///
/// # Errors
/// The secret key cannot be opened.
pub fn variables(s: &AppState, bucket: &Bucket) -> AppResult<Vec<(&'static str, String)>> {
	let secret = s.secrets.decrypt(&bucket.secret_key).map_err(|e| {
		tracing::error!(bucket = bucket.id.0, "decrypt failed: {e}");
		ServerError::Internal
	})?;
	Ok(FIELDS
		.iter()
		.filter_map(|&f| Some((f, value(bucket, &secret, f)?)))
		.collect())
}

/// The variables of the buckets of `environment` named `names`, by bucket name.
pub(crate) async fn referenced(
	s: &AppState,
	environment: EnvironmentId,
	names: Vec<&str>,
) -> Result<HashMap<String, Vec<(&'static str, String)>>, crate::shared_env::resolve::ResolveError>
{
	if names.is_empty() {
		return Ok(HashMap::new());
	}
	let found: Vec<Bucket> = sqlx::query_as(sql(format!(
		"SELECT {COLUMNS} FROM buckets
		WHERE environment_id = $1 AND name = ANY($2) AND status <> 'deleting'"
	)))
	.bind(environment)
	.bind(names)
	.fetch_all(&s.db)
	.await?;
	found
		.into_iter()
		.map(|bucket| {
			let vars = variables(s, &bucket).map_err(|_| {
				crate::shared_env::resolve::ResolveError::Decrypt(format!(
					"the key of storage bucket {}",
					bucket.name
				))
			})?;
			Ok((bucket.name, vars))
		})
		.collect()
}

/// The keys the engine must accept: the bucket's own, and one per backup target pointing at it.
async fn keys(s: &AppState, bucket: &Bucket) -> AppResult<Vec<BucketKey>> {
	let open = |sealed: &[u8]| {
		s.secrets.decrypt(sealed).map_err(|e| {
			tracing::error!(bucket = bucket.id.0, "decrypt failed: {e}");
			ServerError::Internal
		})
	};
	let mut keys = vec![BucketKey {
		access_key_id: bucket.access_key_id.clone(),
		secret_access_key: open(&bucket.secret_key)?,
	}];
	let targets: Vec<(String, Vec<u8>)> = sqlx::query_as(
		"SELECT access_key_id::TEXT, secret_access_key FROM backup_targets
		WHERE bucket_id = $1 ORDER BY id",
	)
	.bind(bucket.id)
	.fetch_all(&s.db)
	.await?;
	for (access_key_id, secret) in targets {
		keys.push(BucketKey {
			access_key_id,
			secret_access_key: open(&secret)?,
		});
	}
	Ok(keys)
}

/// What the engine must look like for this row.
pub(crate) async fn setup(s: &AppState, bucket: &Bucket) -> AppResult<BucketSetup> {
	Ok(BucketSetup {
		name: bucket.name.clone(),
		web_alias: bucket.web_alias.clone(),
		keys: keys(s, bucket).await?,
		quota_bytes: u64::from(bucket.size_limit_mb.unsigned_abs()) * 1024 * 1024,
		website: bucket.public == Public::Read,
	})
}

/// The engine's configuration. The RPC port is loopback only and there is no admin API, so
/// nothing on a network can administer the engine.
fn config(rpc_secret: &str) -> String {
	format!(
		"metadata_dir = \"/data/meta\"
data_dir = \"/data/data\"
db_engine = \"sqlite\"
replication_factor = 1
rpc_bind_addr = \"127.0.0.1:3901\"
rpc_public_addr = \"127.0.0.1:3901\"
rpc_secret = \"{rpc_secret}\"

[s3_api]
s3_region = \"{REGION}\"
api_bind_addr = \"[::]:{S3_PORT}\"

[s3_web]
bind_addr = \"[::]:{WEB_PORT}\"
root_domain = \".web.invalid\"
"
	)
}

pub(crate) fn service_name(id: BucketId) -> String {
	format!("bucket-{id}")
}

/// The proxy route of a public bucket, and the port it goes to.
fn route(bucket: &Bucket) -> Option<(Routing, u16)> {
	let host = bucket.domain.clone()?;
	let mut routing = Routing {
		http_hosts: Vec::new(),
		https_hosts: Vec::new(),
		dns_hosts: Vec::new(),
		paths: Vec::new(),
		www: Vec::new(),
		https_port: None,
		access: Some(proto::AccessRules {
			// Whatever was uploaded, a browser must not run it or guess another type for it.
			response_headers: [
				("Content-Security-Policy", "sandbox; default-src 'none'"),
				("X-Content-Type-Options", "nosniff"),
			]
			.map(|(k, v)| (k.to_owned(), v.to_owned()))
			.into(),
			..proto::AccessRules::default()
		}),
		edge_hosts: Vec::new(),
		tunnel_hosts: Vec::new(),
		request_log: false,
	};
	match bucket.public {
		Public::Off => None,
		Public::Api => {
			routing.https_hosts = vec![host];
			Some((routing, S3_PORT))
		}
		Public::Read => {
			routing.paths = vec![PathRoute {
				host,
				prefix: format!("/{}", bucket.public_prefix.trim_end_matches('/')),
				strip: false,
				provider: None,
				upstream_host: Some(bucket.web_alias.clone()),
			}];
			Some((routing, WEB_PORT))
		}
	}
}

/// The agent's deploy request for the bucket's engine.
pub(crate) async fn spec(s: &AppState, instance_id: i64, bucket: &Bucket) -> AppResult<DeploySpec> {
	let network =
		crate::networks::ensure_environment(&s.db, bucket.environment_id, bucket.server_id).await?;
	let volume = volumes::find(&s.db, bucket.volume_id)
		.await?
		.ok_or(ServerError::VolumeNotFound)?;
	// A name no Podman volume can have: an agent that ignores the source refuses it.
	let (volume_name, source) = match volume.source_id {
		None => (volume.name, proto::VolumeSource::default()),
		Some(_) => (
			format!("source:{}", volume.id),
			crate::volume_sources::mount(&s.db, volume.id).await?,
		),
	};
	let ingress = servers::ingress_of(s, bucket.server_id).await?;
	let rpc_secret = s.secrets.decrypt(&bucket.rpc_secret).map_err(|e| {
		tracing::error!(bucket = bucket.id.0, "decrypt failed: {e}");
		ServerError::Internal
	})?;
	let (routing, port) = match route(bucket) {
		Some((routing, port)) => (Some(routing), Some(port)),
		None => (None, None),
	};
	let host = proto::bucket::host(bucket.id.0);
	Ok(DeploySpec {
		service: service_name(bucket.id),
		instance_id,
		source: Source::Image {
			reference: IMAGE.to_owned(),
			pull: true,
			auth: None,
		},
		env: Vec::new(),
		command: Some(
			["/garage", "server", "--single-node"]
				.map(str::to_owned)
				.to_vec(),
		),
		container_port: port,
		routing,
		network_aliases: vec![host.clone()],
		volumes: vec![VolumeMount {
			name: volume_name,
			path: "/data".to_owned(),
			read_only: false,
			source,
		}],
		published_ports: Vec::new(),
		memory_bytes: Some(i64::from(MEMORY_MB) * 1024 * 1024),
		cpu_cores: Some(f64::from(CPU)),
		strategy: Strategy::Recreate,
		ingress,
		gpus: None,
		entrypoint: None,
		shm_bytes: None,
		stop_timeout_s: None,
		networks: Vec::new(),
		options: ContainerOptions {
			files: vec![FileMount {
				path: "/etc/garage.toml".to_owned(),
				content: config(&rpc_secret),
			}],
			..ContainerOptions::default()
		},
		attach: vec![NetworkAttach {
			name: network.podman_name,
			aliases: vec![host],
			internal: network.internal,
		}],
		health: None,
		replicas: None,
		auto_update: false,
		sleep: None,
		canary: None,
		egress: None,
		predeploy: None,
		ready: None,
	})
}
