//! What a signed-in caller may do with storage buckets: authorize, then scope, then validate,
//! then touch the database. Nothing here returns a key except [`reveal`].

use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use super::{Bucket, BucketStatus, Public, run};
use crate::audit::{self, Diff, Target};
use crate::auth::permission::{Action, Resource, authorize};
use crate::auth::tokens::require_reveal;
use crate::backups::{BackupTarget, s3};
use crate::db::is_unique_violation;
use crate::error::{AppResult, ServerError};
use crate::external_resources::Consumer;
use crate::ids::{
	BackupTargetId, BucketId, EnvironmentId, ProjectId, ServerId, TeamId, UserId, VolumeId,
	VolumeSourceId,
};
use crate::jobs::{self, JobKind, JobStatus};
use crate::projects::overview::ResourceKind;
use crate::quotas::QuotaKind;
use crate::quotas::service::Need;
use crate::shared_env::resolve::{self, RefScope};
use crate::state::AppState;
use crate::volumes::{self, VolumeKind};
use crate::{environments, scope, servers, validate};

const NAME_CONSTRAINT: &str = "buckets_environment_id_name_key";
const VOLUME_CONSTRAINT: &str = "buckets_volume_id_key";
const DOMAIN_CONSTRAINT: &str = "buckets_domain_key";
/// 100 TiB; the column is an `INTEGER` of MiB.
const MAX_LIMIT_MB: i32 = 100 * 1024 * 1024;

fn validation(message: impl Into<String>) -> ServerError {
	ServerError::Validation(message.into())
}

fn conflict(message: impl Into<String>) -> ServerError {
	ServerError::Conflict(message.into())
}

fn seal(s: &AppState, value: &str) -> AppResult<Vec<u8>> {
	s.secrets.encrypt(value).map_err(|e| {
		tracing::error!("failed to encrypt a bucket key: {e}");
		ServerError::Internal
	})
}

/// A new key pair in the engine's form: `GK` and 24 hex digits, and 64 hex digits.
fn new_key() -> (String, String) {
	(
		format!("GK{}", crypto::token::generate_token(12)),
		crypto::token::generate_token(32),
	)
}

/// What a new bucket is made from.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct NewBucket {
	/// The project's first when `None`.
	#[serde(default)]
	pub environment_id: Option<EnvironmentId>,
	/// Also the S3 bucket name.
	pub name: String,
	pub size_limit_mb: i32,
	/// Where a new data volume is made; a volume source and an existing volume have their own.
	#[serde(default)]
	pub server_id: Option<ServerId>,
	/// Keeps the data in an existing data volume nothing mounts.
	#[serde(default)]
	pub volume_id: Option<VolumeId>,
	/// Makes the new volume a folder of a volume source.
	#[serde(default)]
	pub source_id: Option<VolumeSourceId>,
	#[serde(default)]
	pub subpath: Option<String>,
}

/// A bucket with what refers to it.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "BucketsDetail"))]
pub struct Detail {
	#[serde(flatten)]
	pub bucket: Bucket,
	pub server: String,
	/// The data volume's name.
	pub volume: String,
	pub used_by: Vec<Consumer>,
	/// Applications whose running deployment has not got the current values.
	pub needs_redeploy: Vec<String>,
	pub backup_targets: Vec<TargetUse>,
}

/// A backup target that writes into the bucket.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct TargetUse {
	pub id: BackupTargetId,
	pub name: String,
	/// The databases and volumes that back up to it from the machine the bucket is on.
	pub on_same_server: Vec<String>,
}

/// A bucket of a team's project, else `NotFound`.
pub(crate) async fn scoped(
	db: &PgPool,
	team: TeamId,
	project: ProjectId,
	id: BucketId,
) -> AppResult<Bucket> {
	let found: bool = sqlx::query_scalar(
		"SELECT EXISTS (SELECT 1 FROM buckets b
			JOIN environments e ON e.id = b.environment_id
			JOIN projects p ON p.id = e.project_id
		WHERE b.id = $1 AND p.id = $2 AND p.team_id = $3)",
	)
	.bind(id)
	.bind(project)
	.bind(team)
	.fetch_one(db)
	.await?;
	match super::find(db, id).await? {
		Some(bucket) if found => Ok(bucket),
		_ => Err(ServerError::NotFound),
	}
}

/// The buckets of a project, or of one environment; needs `read bucket`.
///
/// # Errors
/// `Forbidden`, or the project is not the team's.
pub async fn list_in_project(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	environment: Option<EnvironmentId>,
) -> AppResult<Vec<Bucket>> {
	authorize(&s.db, user, team, Action::Read, Resource::Bucket).await?;
	let project = scope::project(&s.db, team, project).await?;
	Ok(super::list(&s.db, project.id, environment).await?)
}

async fn target_uses(db: &PgPool, bucket: &Bucket) -> AppResult<Vec<TargetUse>> {
	let targets: Vec<(BackupTargetId, String)> = sqlx::query_as(
		"SELECT id, name::TEXT FROM backup_targets WHERE bucket_id = $1 ORDER BY name",
	)
	.bind(bucket.id)
	.fetch_all(db)
	.await?;
	if targets.is_empty() {
		return Ok(Vec::new());
	}
	let host: Vec<i64> = servers::host_ids(db, bucket.server_id)
		.await?
		.into_iter()
		.map(|s| s.0)
		.collect();
	let mut out = Vec::with_capacity(targets.len());
	for (id, name) in targets {
		let on_same_server = sqlx::query_scalar(
			"SELECT name::TEXT FROM databases
				WHERE backup_target_id = $1 AND server_id = ANY($2)
			UNION ALL
			SELECT v.label::TEXT FROM volume_backup_policies p JOIN volumes v ON v.id = p.volume_id
				WHERE p.target_id = $1 AND v.server_id = ANY($2)
			ORDER BY 1",
		)
		.bind(id)
		.bind(&host)
		.fetch_all(db)
		.await?;
		out.push(TargetUse {
			id,
			name,
			on_same_server,
		});
	}
	Ok(out)
}

/// The applications and stacks of the bucket's environment that refer to it.
async fn used_by(s: &AppState, bucket: &Bucket) -> AppResult<Vec<Consumer>> {
	let mut used_by =
		crate::external_resources::consumers(s, bucket.environment_id, RefScope::Bucket).await?;
	for consumer in &mut used_by {
		consumer.reads.retain(|r| r.resource == bucket.name);
	}
	used_by.retain(|c| !c.reads.is_empty());
	Ok(used_by)
}

async fn needs_redeploy(
	s: &AppState,
	project: ProjectId,
	bucket: &Bucket,
	used_by: &[Consumer],
) -> AppResult<Vec<String>> {
	let mut out = Vec::new();
	for consumer in used_by
		.iter()
		.filter(|c| c.kind == ResourceKind::Application)
	{
		let references: Vec<(String, String)> = consumer
			.reads
			.iter()
			.filter_map(|r| {
				Some((
					r.name.clone(),
					resolve::bucket_reference(&bucket.name, &r.key)?,
				))
			})
			.collect();
		if resolve::outdated(
			s,
			project,
			bucket.environment_id,
			crate::ids::ApplicationId(consumer.id),
			references,
		)
		.await?
		{
			out.push(consumer.name.clone());
		}
	}
	Ok(out)
}

/// Asks the engine again what it holds, when someone looks and the last answer is a minute old.
/// There is no timer: each question runs a command in the container.
pub(crate) async fn remeasure(s: &AppState, bucket: &Bucket) -> AppResult<()> {
	let due = sqlx::query(
		"UPDATE buckets SET used_at = NOW() WHERE id = $1 AND status = 'running'
			AND (used_at IS NULL OR used_at < NOW() - INTERVAL '1 minute')",
	)
	.bind(bucket.id)
	.execute(&s.db)
	.await?
	.rows_affected();
	if due > 0 {
		run::enqueue(s, JobKind::BucketConfigure, bucket).await?;
	}
	Ok(())
}

/// One bucket with what refers to it; needs `read bucket`.
///
/// # Errors
/// `Forbidden`, `NotFound`.
pub async fn get(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: BucketId,
) -> AppResult<Detail> {
	authorize(&s.db, user, team, Action::Read, Resource::Bucket).await?;
	let bucket = scoped(&s.db, team, project, id).await?;
	remeasure(s, &bucket).await?;
	let server = sqlx::query_scalar("SELECT name::TEXT FROM servers WHERE id = $1")
		.bind(bucket.server_id)
		.fetch_one(&s.db)
		.await?;
	let volume = sqlx::query_scalar("SELECT label::TEXT FROM volumes WHERE id = $1")
		.bind(bucket.volume_id)
		.fetch_one(&s.db)
		.await?;
	let used_by = used_by(s, &bucket).await?;
	let needs_redeploy = needs_redeploy(s, project, &bucket, &used_by).await?;
	let backup_targets = target_uses(&s.db, &bucket).await?;
	Ok(Detail {
		bucket,
		server,
		volume,
		used_by,
		needs_redeploy,
		backup_targets,
	})
}

/// Every variable with its value; needs what a database's password needs.
///
/// # Errors
/// `Forbidden` without `read bucket` and `update bucket`, `MissingScope` for an API token
/// without `read:sensitive`.
pub async fn reveal(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: BucketId,
) -> AppResult<Vec<(&'static str, String)>> {
	for action in [Action::Read, Action::Update] {
		authorize(&s.db, user, team, action, Resource::Bucket).await?;
	}
	require_reveal()?;
	let bucket = scoped(&s.db, team, project, id).await?;
	let variables = super::variables(s, &bucket)?;
	audit::log(
		&s.db,
		user,
		team,
		"bucket.reveal",
		Target::new("bucket", bucket.id)
			.named(&bucket.name)
			.in_project(project),
		Diff::new(),
	)
	.await;
	Ok(variables)
}

fn needs(size_limit_mb: i32) -> [Need; 3] {
	let [cpu, memory] = crate::quotas::service::reserved_copies(
		Some(super::MEMORY_MB),
		Some(f64::from(super::CPU)),
		1,
	);
	[
		cpu,
		memory,
		Need::of(QuotaKind::DiskMb, i64::from(size_limit_mb)),
	]
}

/// An existing volume a bucket may keep its data on: a data volume of the environment that
/// nothing mounts and no bucket has. Locks its row.
async fn free_volume(
	conn: &mut sqlx::PgConnection,
	environment: EnvironmentId,
	id: VolumeId,
) -> AppResult<ServerId> {
	let (volume, claimed) = volumes::lock(conn, id)
		.await?
		.filter(|(v, _)| v.environment_id == environment)
		.ok_or(ServerError::VolumeNotFound)?;
	if volume.kind != VolumeKind::Data || claimed {
		return Err(validation("pick a data volume that is not being deleted"));
	}
	let mounted: bool = sqlx::query_scalar(
		"SELECT EXISTS (SELECT 1 FROM volume_mounts WHERE volume_id = $1)
			OR EXISTS (SELECT 1 FROM sandboxes
				WHERE NOT removed AND workspace->>'kind' = 'volume'
					AND workspace->>'volume_id' = $1::TEXT)",
	)
	.bind(id)
	.fetch_one(conn)
	.await?;
	if mounted {
		return Err(conflict(format!(
			"{} is mounted by an application or a sandbox: a bucket needs a volume of its own",
			volume.label
		)));
	}
	volume.server_id.ok_or(ServerError::VolumeNotFound)
}

/// Makes a bucket and queues its deployment; needs `create bucket`, and `create volume` for a
/// new data volume.
///
/// # Errors
/// `Forbidden`, a refused field, a full quota, an agent too old for buckets, or the name is
/// taken.
pub async fn create(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	new: NewBucket,
) -> AppResult<Bucket> {
	let db = &s.db;
	authorize(db, user, team, Action::Create, Resource::Bucket).await?;
	// Its objects become readable with the new bucket's keys.
	if new.volume_id.is_some() {
		authorize(db, user, team, Action::Read, Resource::Volume).await?;
	}
	let project = scope::project(db, team, project).await?.id;
	let environment = environments::service::resolve(db, team, project, new.environment_id).await?;
	let name = new.name.trim().to_owned();
	if !super::valid_name(&name) {
		return Err(validation(
			"a bucket name is 3 to 63 lowercase letters, digits and hyphens, and does not start or end with a hyphen",
		));
	}
	if !(1..=MAX_LIMIT_MB).contains(&new.size_limit_mb) {
		return Err(validation("the size limit is at least 1 MB"));
	}
	if new.volume_id.is_some() && (new.source_id.is_some() || new.subpath.is_some()) {
		return Err(validation("an existing volume has its source already"));
	}
	let needs = needs(new.size_limit_mb);
	crate::quotas::service::check_create(s, team, "bucket", &needs).await?;
	let taken: bool = sqlx::query_scalar(
		"SELECT EXISTS (SELECT 1 FROM buckets WHERE environment_id = $1 AND name = $2)",
	)
	.bind(environment)
	.bind(&name)
	.fetch_one(db)
	.await?;
	if taken {
		return Err(conflict(
			"a storage bucket with that name already exists in this environment",
		));
	}
	crate::policies::check_mount(db, team, None, new.source_id, new.volume_id).await?;
	let server = data_server(s, team, project, &new).await?;
	let made = match new.volume_id {
		Some(_) => None,
		None => {
			Some(make_volume(s, user, team, project, environment, &name, server.id, &new).await?)
		}
	};
	let Some(volume) = made.or(new.volume_id) else {
		return Err(ServerError::Internal);
	};
	let row = insert(
		s,
		team,
		environment,
		&name,
		new.size_limit_mb,
		server.id,
		volume,
	)
	.await;
	let id = match row {
		Ok(id) => id,
		Err(e) => {
			if let Some(volume) = made {
				sqlx::query("DELETE FROM volumes WHERE id = $1")
					.bind(volume)
					.execute(db)
					.await?;
			}
			return Err(e);
		}
	};
	let bucket = super::find(db, id).await?.ok_or(ServerError::NotFound)?;
	queue(s, JobKind::BucketDeploy, &bucket).await?;
	audit::log(
		db,
		user,
		team,
		"bucket.create",
		Target::new("bucket", id)
			.named(&bucket.name)
			.in_project(project),
		Diff::new()
			.set("name", bucket.name.clone())
			.set("size_limit_mb", bucket.size_limit_mb)
			.set("server_id", server.id.0)
			.secret("secret_access_key"),
	)
	.await;
	Ok(bucket)
}

/// The server the bucket's data is, or will be, on, once its agent can run buckets. Asked before
/// anything is made, so that an old agent is said first.
async fn data_server(
	s: &AppState,
	team: TeamId,
	project: ProjectId,
	new: &NewBucket,
) -> AppResult<servers::Server> {
	let db = &s.db;
	let server = match (new.volume_id, new.source_id) {
		(Some(volume), _) => volumes::service::scoped(db, team, project, volume)
			.await?
			.server_id
			.ok_or_else(|| validation("a bucket keeps its data on a data volume"))?,
		(None, Some(source)) => {
			sqlx::query_scalar("SELECT server_id FROM volume_sources WHERE id = $1")
				.bind(source)
				.fetch_optional(db)
				.await?
				.ok_or(ServerError::NotFound)?
		}
		(None, None) => new
			.server_id
			.ok_or_else(|| validation("choose the server the bucket runs on"))?,
	};
	let server = scope::placeable_server(db, team, server).await?;
	run::check_agent(&s.agents.client(s, &server).await?, &server).await?;
	Ok(server)
}

/// The new data volume of bucket `name`.
#[allow(clippy::too_many_arguments, reason = "what `create` already resolved")]
async fn make_volume(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	environment: EnvironmentId,
	name: &str,
	server: ServerId,
	new: &NewBucket,
) -> AppResult<VolumeId> {
	// A volume name has 60 characters, and a deleted bucket leaves its volume under its own.
	let mut label = format!("{}-data", &name[..name.len().min(55)]);
	let held: bool = sqlx::query_scalar(
		"SELECT EXISTS (SELECT 1 FROM volumes WHERE environment_id = $1 AND label = $2)",
	)
	.bind(environment)
	.bind(&label)
	.fetch_one(&s.db)
	.await?;
	if held {
		label = format!(
			"{}-data-{}",
			&name[..name.len().min(46)],
			crypto::token::generate_token(4)
		);
	}
	let volume = volumes::service::create_volume(
		s,
		user,
		team,
		project,
		volumes::service::NewStandalone {
			environment_id: Some(environment),
			name: label,
			kind: VolumeKind::Data,
			server_id: Some(server),
			content: None,
			source_id: new.source_id,
			subpath: new.subpath.clone(),
			size_mb: None,
		},
	)
	.await?;
	Ok(volume.id)
}

async fn insert(
	s: &AppState,
	team: TeamId,
	environment: EnvironmentId,
	name: &str,
	size_limit_mb: i32,
	server: ServerId,
	volume: VolumeId,
) -> AppResult<BucketId> {
	let mut tx = s.db.begin().await?;
	crate::teams::hold(&mut tx, team).await?;
	crate::quotas::service::lock_and_check(s, &mut tx, team, &needs(size_limit_mb)).await?;
	free_volume(&mut tx, environment, volume).await?;
	// Whatever takes the volume from now on is refused, and the volume stays when the bucket goes.
	sqlx::query("UPDATE volumes SET standalone = TRUE WHERE id = $1")
		.bind(volume)
		.execute(&mut *tx)
		.await?;
	let id = BucketId::generate();
	let (access, secret) = new_key();
	sqlx::query(
		"INSERT INTO buckets (id, environment_id, server_id, volume_id, name, size_limit_mb,
			access_key_id, secret_key, rpc_secret, web_alias)
		VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
	)
	.bind(id)
	.bind(environment)
	.bind(server)
	.bind(volume)
	.bind(name)
	.bind(size_limit_mb)
	.bind(access)
	.bind(seal(s, &secret)?)
	.bind(seal(s, &crypto::token::generate_token(32))?)
	.bind(format!("web-{}", crypto::token::generate_token(16)))
	.execute(&mut *tx)
	.await
	.map_err(|e| {
		if is_unique_violation(&e, NAME_CONSTRAINT) {
			conflict("a storage bucket with that name already exists in this environment")
		} else if is_unique_violation(&e, VOLUME_CONSTRAINT) {
			conflict("another storage bucket already uses that volume")
		} else {
			e.into()
		}
	})?;
	tx.commit().await?;
	Ok(id)
}

/// Queues a job, or says on the row that it could not be.
async fn queue(s: &AppState, kind: JobKind, bucket: &Bucket) -> AppResult<()> {
	if let Err(e) = run::enqueue(s, kind, bucket).await {
		sqlx::query(
			"UPDATE buckets SET status = 'failed', status_message = 'failed to queue the job'
			WHERE id = $1",
		)
		.bind(bucket.id)
		.execute(&s.db)
		.await?;
		return Err(e);
	}
	Ok(())
}

/// What `power` does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Power {
	/// Deploys the engine again and sets it up: also how a failed bucket is retried.
	Restart,
	Stop,
}

/// Restarts or stops the bucket; needs `update bucket`.
///
/// # Errors
/// `Forbidden`, `NotFound`, or the bucket is being deleted.
pub async fn power(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: BucketId,
	power: Power,
) -> AppResult<()> {
	authorize(&s.db, user, team, Action::Update, Resource::Bucket).await?;
	let bucket = scoped(&s.db, team, project, id).await?;
	if bucket.status == BucketStatus::Deleting {
		return Err(conflict("the storage bucket is being deleted"));
	}
	let (kind, action) = match power {
		Power::Restart => (JobKind::BucketDeploy, "bucket.restart"),
		Power::Stop => (JobKind::BucketStop, "bucket.stop"),
	};
	queue(s, kind, &bucket).await?;
	audit::log(
		&s.db,
		user,
		team,
		action,
		Target::new("bucket", id)
			.named(&bucket.name)
			.in_project(project),
		Diff::new(),
	)
	.await;
	Ok(())
}

/// Makes a new key pair; needs `update bucket`. The old pair stops working as soon as the
/// engine is told, which is at once for an engine that runs; a failure to tell it is shown on
/// the bucket. Applications that refer to the keys get the new ones at their next deploy.
///
/// # Errors
/// `Forbidden`, `NotFound`, or the database fails.
pub async fn rotate(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: BucketId,
) -> AppResult<()> {
	authorize(&s.db, user, team, Action::Update, Resource::Bucket).await?;
	let bucket = scoped(&s.db, team, project, id).await?;
	let (access, secret) = new_key();
	sqlx::query(
		"UPDATE buckets SET access_key_id = $2, secret_key = $3, keys_at = NOW() WHERE id = $1",
	)
	.bind(id)
	.bind(access)
	.bind(seal(s, &secret)?)
	.execute(&s.db)
	.await?;
	queue(s, JobKind::BucketConfigure, &bucket).await?;
	audit::log(
		&s.db,
		user,
		team,
		"bucket.rotate",
		Target::new("bucket", id)
			.named(&bucket.name)
			.in_project(project),
		Diff::new().secret("secret_access_key"),
	)
	.await;
	Ok(())
}

/// What of a bucket the internet reaches.
#[derive(Debug, Clone, Default, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Exposure {
	#[serde(default)]
	pub public: Public,
	/// Needed unless `public` is `off`.
	#[serde(default)]
	pub domain: String,
	/// Needed for `read`: what anonymous clients may read, such as `public/`.
	#[serde(default)]
	pub prefix: String,
}

/// The stored form of the public prefix: segments and a trailing slash.
fn check_prefix(prefix: &str) -> AppResult<String> {
	let prefix = crate::domains::normalize_prefix(prefix).map_err(|e| validation(e.to_string()))?;
	if prefix.is_empty() {
		return Err(validation(
			"anonymous read needs a prefix, such as public/: the whole bucket is never readable without keys",
		));
	}
	Ok(format!("{}/", &prefix[1..]))
}

/// What a public domain must be before it is claimed.
async fn check_domain(s: &AppState, bucket: &Bucket, domain: &str) -> AppResult<()> {
	if !validate::hostname(domain) {
		return Err(validation("invalid hostname"));
	}
	let own = s
		.config
		.public_url
		.as_deref()
		.and_then(|u| url::Url::parse(u).ok())
		.and_then(|u| u.host_str().map(str::to_owned));
	if own.is_some_and(|own| own.eq_ignore_ascii_case(domain)) {
		return Err(validation(
			"that is the dashboard's own address: uploaded files must not share its origin",
		));
	}
	let ingress = servers::ingress_of(s, bucket.server_id).await?;
	if ingress.acme_email.is_none() {
		return Err(validation(
			"public access is served over HTTPS only: set an ACME email on the server first",
		));
	}
	Ok(())
}

/// Sets what the internet reaches, and redeploys so the proxy follows; needs `update bucket`,
/// and `create domain` to publish.
///
/// # Errors
/// `Forbidden`, `NotFound`, a refused hostname or prefix, or a backup target needs the API
/// that would be closed.
pub async fn expose(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: BucketId,
	exposure: Exposure,
) -> AppResult<()> {
	authorize(&s.db, user, team, Action::Update, Resource::Bucket).await?;
	let bucket = scoped(&s.db, team, project, id).await?;
	let domain = exposure.domain.trim().to_ascii_lowercase();
	let (domain, prefix) = match exposure.public {
		Public::Off => (None, String::new()),
		public => {
			authorize(&s.db, user, team, Action::Create, Resource::Domain).await?;
			let prefix = match public {
				Public::Read => check_prefix(&exposure.prefix)?,
				_ => String::new(),
			};
			let resource = crate::policies::Resource::new(crate::policies::Kind::Bucket, id.0);
			// Opening it, opening more of it (reading becomes the whole API), or publishing
			// it under another name.
			let kept = bucket.public != Public::Off
				&& (public == bucket.public || public == Public::Read)
				&& bucket.domain.as_deref() == Some(domain.as_str());
			let _cleared = crate::policies::check_change(
				&s.db,
				team,
				resource,
				kept.then_some(crate::policies::Fact::PublicBucket)
					.as_slice(),
				&[crate::policies::Fact::PublicBucket],
			)
			.await?;
			check_domain(s, &bucket, &domain).await?;
			(Some(domain), prefix)
		}
	};
	let targets = target_uses(&s.db, &bucket).await?;
	if !targets.is_empty() && (exposure.public != Public::Api || domain != bucket.domain) {
		let names: Vec<String> = targets.into_iter().map(|t| t.name).collect();
		return Err(conflict(format!(
			"the backup target {} reaches this bucket at its domain: delete the target first",
			names.join(", ")
		)));
	}
	let mut tx = s.db.begin().await?;
	if let Some(domain) = &domain {
		crate::domains::claim_host(
			&s.db,
			&mut tx,
			team,
			bucket.server_id,
			domain,
			crate::domains::Claimant::Bucket(id),
		)
		.await?;
	}
	// The engine keeps its routes until the deploy below has replaced it.
	sqlx::query(
		"UPDATE buckets SET public = $2, domain = $3, public_prefix = $4,
			former_domain = CASE
				WHEN status <> 'stopped' AND public <> 'off'
					AND (public, domain, public_prefix) IS DISTINCT FROM ($2, $3, $4)
				THEN COALESCE(former_domain, domain)
				ELSE former_domain END
		WHERE id = $1",
	)
	.bind(id)
	.bind(exposure.public)
	.bind(&domain)
	.bind(&prefix)
	.execute(&mut *tx)
	.await
	.map_err(|e| {
		if is_unique_violation(&e, DOMAIN_CONSTRAINT) {
			ServerError::DomainTaken
		} else {
			e.into()
		}
	})?;
	tx.commit().await?;
	if bucket.status != BucketStatus::Stopped {
		queue(s, JobKind::BucketDeploy, &bucket).await?;
	}
	audit::log(
		&s.db,
		user,
		team,
		"bucket.expose",
		Target::new("bucket", id)
			.named(&bucket.name)
			.in_project(project),
		Diff::new()
			.set("public", format!("{:?}", exposure.public).to_lowercase())
			.set("domain", domain.unwrap_or_default())
			.set("prefix", prefix),
	)
	.await;
	Ok(())
}

/// Registers the bucket as a backup target of the team, with a key of its own; needs
/// `create backup` and `update bucket`. It is reached at its public domain like any other
/// storage, so the rule for addresses podkit may connect to is the same as for any target.
///
/// # Errors
/// `Forbidden`, `NotFound`, the bucket does not serve its whole API on a domain or does not
/// run, the name is taken, or podkit cannot use it at that address.
pub async fn backup_target(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: BucketId,
	name: &str,
) -> AppResult<BackupTarget> {
	authorize(&s.db, user, team, Action::Create, Resource::Backup).await?;
	authorize(&s.db, user, team, Action::Update, Resource::Bucket).await?;
	require_reveal()?;
	let bucket = scoped(&s.db, team, project, id).await?;
	let name = name.trim();
	validate::text("name", name, 60)?;
	let (Public::Api, Some(domain)) = (bucket.public, &bucket.domain) else {
		return Err(conflict(
			"backups reach the bucket at a domain: turn on public access to the whole S3 API first",
		));
	};
	if bucket.status != BucketStatus::Running {
		return Err(conflict("the bucket is not running"));
	}
	let port = servers::ingress_of(s, bucket.server_id).await?.https_port;
	let endpoint = match port {
		443 => format!("https://{domain}"),
		port => format!("https://{domain}:{port}"),
	};
	let (access, secret) = new_key();
	let target = BackupTarget {
		id: BackupTargetId::generate(),
		team_id: team,
		name: name.to_owned(),
		endpoint,
		region: super::REGION.to_owned(),
		bucket: bucket.name.clone(),
		path_style: true,
		prefix: String::new(),
		access_key_id: access,
		secret_access_key: seal(s, &secret)?,
		created_at: time::OffsetDateTime::now_utc(),
	};
	sqlx::query(
		"INSERT INTO backup_targets (id, team_id, name, endpoint, region, bucket, path_style,
			prefix, access_key_id, secret_access_key, bucket_id)
		VALUES ($1, $2, $3, $4, $5, $6, TRUE, '', $7, $8, $9)",
	)
	.bind(target.id)
	.bind(team)
	.bind(&target.name)
	.bind(&target.endpoint)
	.bind(&target.region)
	.bind(&target.bucket)
	.bind(&target.access_key_id)
	.bind(&target.secret_access_key)
	.bind(bucket.id)
	.execute(&s.db)
	.await
	.map_err(|e| {
		if is_unique_violation(&e, "backup_targets_team_id_name_key") {
			conflict("a backup target with that name already exists")
		} else {
			e.into()
		}
	})?;
	let usable = async {
		configured_by_job(s, &bucket).await?;
		s3::probe(&s.outbound, &target, &secret).await.map_err(|e| {
			tracing::warn!(bucket = bucket.id.0, "backup target test failed: {e}");
			conflict(format!(
				"podkit could not use the bucket at {}. Check that the domain resolves to the \
				server, has its certificate, and is an address podkit may reach (private \
				networks need the setting in Settings → Registration).",
				target.endpoint
			))
		})
	}
	.await;
	if let Err(e) = usable {
		sqlx::query("DELETE FROM backup_targets WHERE id = $1")
			.bind(target.id)
			.execute(&s.db)
			.await?;
		queue(s, JobKind::BucketConfigure, &bucket).await?;
		return Err(e);
	}
	audit::log(
		&s.db,
		user,
		team,
		"backup_target.create",
		Target::new("backup_target", target.id).named(&target.name),
		Diff::new()
			.set("name", target.name.clone())
			.set("endpoint", target.endpoint.clone())
			.set("bucket", target.bucket.clone())
			.set("access_key_id", target.access_key_id.clone())
			.secret("secret_access_key"),
	)
	.await;
	Ok(target)
}

/// Has the engine set up from the row by a job, which alone holds the volume's lock, and waits
/// for it.
async fn configured_by_job(s: &AppState, bucket: &Bucket) -> AppResult<()> {
	const POLL: std::time::Duration = std::time::Duration::from_millis(200);
	run::enqueue(s, JobKind::BucketConfigure, bucket).await?;
	// Ours, or one queued since: it reads the same rows.
	let job = jobs::latest_for(&s.db, JobKind::BucketConfigure, bucket.id.0)
		.await?
		.ok_or(ServerError::Internal)?
		.id;
	// Three minutes: a backup of the data may hold the lock.
	for _ in 0..900 {
		let (status, error): (JobStatus, Option<String>) =
			sqlx::query_as("SELECT status, error FROM jobs WHERE id = $1")
				.bind(job)
				.fetch_one(&s.db)
				.await?;
		match status {
			JobStatus::Succeeded => return Ok(()),
			JobStatus::Failed | JobStatus::Cancelled => {
				return Err(conflict(
					error.unwrap_or_else(|| "the bucket could not be set up".to_owned()),
				));
			}
			JobStatus::Queued | JobStatus::Running => tokio::time::sleep(POLL).await,
		}
	}
	Err(conflict(
		"the bucket is busy, for example with a backup of its data: try again later",
	))
}

/// What deleting a bucket takes with it.
#[derive(Debug, Clone, Default, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Removal {
	/// The bucket's name, typed, to delete the data volume too; without it the volume stays.
	#[serde(default)]
	pub delete_data: Option<String>,
}

/// Queues the removal of a bucket nothing refers to; needs `delete bucket`, and
/// `delete volume` to delete the data.
///
/// # Errors
/// `Forbidden`, `NotFound`, or `Conflict` naming what refers to it.
pub async fn remove(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: BucketId,
	removal: Removal,
) -> AppResult<()> {
	authorize(&s.db, user, team, Action::Delete, Resource::Bucket).await?;
	let bucket = scoped(&s.db, team, project, id).await?;
	let readers: Vec<String> = used_by(s, &bucket)
		.await?
		.into_iter()
		.map(|c| c.name)
		.chain(
			target_uses(&s.db, &bucket)
				.await?
				.into_iter()
				.map(|t| format!("the backup target {}", t.name)),
		)
		.collect();
	if !readers.is_empty() {
		return Err(conflict(format!(
			"{} is still referred to by {}. Unwire or delete those first.",
			bucket.name,
			readers.join(", ")
		)));
	}
	let kind = match &removal.delete_data {
		None => JobKind::BucketRemove,
		Some(typed) => {
			authorize(&s.db, user, team, Action::Delete, Resource::Volume).await?;
			if *typed != bucket.name {
				return Err(validation(format!(
					"type {} to delete its data",
					bucket.name
				)));
			}
			let volume = volumes::find(&s.db, bucket.volume_id)
				.await?
				.ok_or(ServerError::VolumeNotFound)?;
			if volume.source_id.is_some() {
				return Err(conflict(
					"the data is a folder of a volume source, which podkit does not delete: \
					remove the bucket, then the folder on the server",
				));
			}
			JobKind::BucketPurge
		}
	};
	sqlx::query("UPDATE buckets SET status = 'deleting' WHERE id = $1")
		.bind(id)
		.execute(&s.db)
		.await?;
	queue(s, kind, &bucket).await?;
	audit::log(
		&s.db,
		user,
		team,
		"bucket.delete",
		Target::new("bucket", id)
			.named(&bucket.name)
			.in_project(project),
		Diff::new()
			.set("name", bucket.name.clone())
			.set("data_deleted", kind == JobKind::BucketPurge),
	)
	.await;
	Ok(())
}
