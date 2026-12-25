//! Volumes of an environment (`volumes`) and the applications that mount them
//! (`volume_mounts`).
//!
//! Lock order: an application row first, then the volume rows in id order. A volume being
//! removed from its server is claimed (`deleting_since`) under its row lock, and nothing
//! mounts a claimed volume, so data is never deleted under a mounter.

use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool};
use time::OffsetDateTime;

use crate::applications::Application;
use crate::ids::{ApplicationId, EnvironmentId, ProjectId, ServerId, VolumeId, VolumeSourceId};
use crypto::age::SecretBox;

pub mod routes;
pub mod service;

#[cfg(test)]
mod tests;

pub use routes::{app_router, router};

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[sqlx(type_name = "varchar", rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
pub enum VolumeKind {
	/// A Podman volume on one server.
	Data,
	/// A sealed text, mounted read only, with no server.
	File,
	/// Size-capped memory that dies with the container, with no server.
	Tmpfs,
}

/// Row of `volumes`, without the sealed content.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Volume {
	pub id: VolumeId,
	pub environment_id: EnvironmentId,
	pub server_id: Option<ServerId>,
	/// Podman volume name, `podkit-vol-{id}`; unique across the install.
	#[serde(rename = "podman_name")]
	pub name: String,
	/// The name people use, unique in the environment.
	#[serde(rename = "name")]
	pub label: String,
	pub kind: VolumeKind,
	/// Made on its own, so it stays when its last mounter goes.
	pub standalone: bool,
	/// Bytes of a file volume's content.
	#[serde(rename = "size")]
	pub content_size: i32,
	/// The volume source of a data volume that is a folder of one, not a Podman volume.
	pub source_id: Option<VolumeSourceId>,
	/// That source's name.
	pub source: Option<String>,
	/// The folder inside the source.
	pub subpath: String,
	/// The cap of a tmpfs volume, in MiB.
	pub size_mb: Option<i32>,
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

/// A volume as one application mounts it.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct AppVolume {
	pub id: VolumeId,
	pub volume_id: VolumeId,
	pub application_id: ApplicationId,
	/// Podman volume name.
	pub name: String,
	pub mount_path: String,
	pub read_only: bool,
	pub label: String,
	pub kind: VolumeKind,
	pub standalone: bool,
	pub server_id: Option<ServerId>,
	pub source_id: Option<VolumeSourceId>,
}

/// One application that mounts a volume.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Mounter {
	#[serde(skip)]
	pub volume_id: VolumeId,
	pub application_id: ApplicationId,
	pub application: String,
	pub mount_path: String,
	pub read_only: bool,
}

/// Unique constraint on `volume_mounts (application_id, mount_path)`.
pub const MOUNT_PATH_CONSTRAINT: &str = "volume_mounts_application_id_mount_path_key";
/// One mount of a volume per application.
pub const MOUNTED_CONSTRAINT: &str = "volume_mounts_pkey";
/// Unique constraint on `volumes (environment_id, label)`.
pub const LABEL_CONSTRAINT: &str = "volumes_environment_id_label_key";
/// Largest content of a file volume, in bytes.
pub const MAX_CONTENT: usize = 256 * 1024;

/// A claim older than this is from a delete that died, and no longer holds.
const CLAIMED: &str = "v.deleting_since > NOW() - INTERVAL '10 minutes'";

const COLUMNS: &str = "v.id, v.environment_id, v.server_id, v.name::TEXT AS name, \
	v.label::TEXT AS label, v.kind, v.standalone, v.content_size, v.created_at, v.source_id, \
	(SELECT s.name::TEXT FROM volume_sources s WHERE s.id = v.source_id) AS source, \
	v.subpath::TEXT AS subpath, v.size_mb";

const APP_COLUMNS: &str = "v.id, v.id AS volume_id, m.application_id, v.name::TEXT AS name, \
	m.mount_path::TEXT AS mount_path, (m.read_only OR COALESCE( \
		(SELECT s.read_only FROM volume_sources s WHERE s.id = v.source_id), FALSE)) AS read_only, \
	v.label::TEXT AS label, v.kind, v.standalone, v.server_id, v.source_id";

fn sql(text: String) -> sqlx::AssertSqlSafe<String> {
	sqlx::AssertSqlSafe(text)
}

/// One volume by its id, unscoped: for jobs and code that already holds the id of a resource
/// of the team.
pub async fn find(
	db: impl sqlx::PgExecutor<'_>,
	id: VolumeId,
) -> Result<Option<Volume>, sqlx::Error> {
	sqlx::query_as::<_, Volume>(sql(format!(
		"SELECT {COLUMNS} FROM volumes v WHERE v.id = $1"
	)))
	.bind(id)
	.fetch_optional(db)
	.await
}

/// The volumes of a project, or of one of its environments, by name.
pub async fn list_for_environment(
	db: impl sqlx::PgExecutor<'_>,
	project: ProjectId,
	environment: Option<EnvironmentId>,
) -> Result<Vec<Volume>, sqlx::Error> {
	sqlx::query_as::<_, Volume>(sql(format!(
		"SELECT {COLUMNS} FROM volumes v JOIN environments e ON e.id = v.environment_id
		WHERE e.project_id = $1 AND ($2::BIGINT IS NULL OR v.environment_id = $2)
		ORDER BY v.label, v.id"
	)))
	.bind(project)
	.bind(environment)
	.fetch_all(db)
	.await
}

/// Every mount of an application, ordered by mount path.
pub async fn mounts_of_app(
	db: impl sqlx::PgExecutor<'_>,
	app: ApplicationId,
) -> Result<Vec<AppVolume>, sqlx::Error> {
	sqlx::query_as::<_, AppVolume>(sql(format!(
		"SELECT {APP_COLUMNS} FROM volume_mounts m JOIN volumes v ON v.id = m.volume_id
		WHERE m.application_id = $1 ORDER BY m.mount_path"
	)))
	.bind(app)
	.fetch_all(db)
	.await
}

/// The mounts of the data volumes of an application, sourced folders included: what keeps it on its server and its
/// containers from running side by side.
pub async fn data_mounts(
	db: impl sqlx::PgExecutor<'_>,
	app: ApplicationId,
) -> Result<usize, sqlx::Error> {
	Ok(mounts_of_app(db, app)
		.await?
		.iter()
		.filter(|m| m.kind == VolumeKind::Data)
		.count())
}

/// Who mounts any of `volumes`, by application name.
pub async fn mounts_of(
	db: impl sqlx::PgExecutor<'_>,
	volumes: &[VolumeId],
) -> Result<Vec<Mounter>, sqlx::Error> {
	let ids: Vec<i64> = volumes.iter().map(|v| v.0).collect();
	sqlx::query_as::<_, Mounter>(
		"SELECT m.volume_id, m.application_id, a.name::TEXT AS application,
			m.mount_path::TEXT AS mount_path, m.read_only
		FROM volume_mounts m JOIN applications a ON a.id = m.application_id
		WHERE m.volume_id = ANY($1) ORDER BY a.name, a.id",
	)
	.bind(ids)
	.fetch_all(db)
	.await
}

/// The values of a new row.
pub struct NewVolume<'a> {
	pub environment: EnvironmentId,
	/// `None` for a file or tmpfs volume.
	pub server: Option<ServerId>,
	pub label: &'a str,
	/// The sealed content of a file volume and its length.
	pub content: Option<(&'a [u8], usize)>,
	/// The volume source and the folder inside it, for a data volume that is one.
	pub source: Option<(VolumeSourceId, &'a str)>,
	/// The cap of a tmpfs volume, which makes it one.
	pub size_mb: Option<i32>,
	pub standalone: bool,
}

/// Inserts a volume whose Podman name is derived from its freshly generated id. A label that
/// is taken is a violation of [`LABEL_CONSTRAINT`].
pub async fn insert(
	db: impl sqlx::PgExecutor<'_>,
	new: NewVolume<'_>,
) -> Result<Volume, sqlx::Error> {
	let id = VolumeId::generate();
	let (kind, content, size) = match new.content {
		Some((sealed, size)) => (VolumeKind::File, sealed, size),
		None if new.size_mb.is_some() => (VolumeKind::Tmpfs, &[][..], 0),
		None => (VolumeKind::Data, &[][..], 0),
	};
	sqlx::query_as::<_, Volume>(sql(format!(
		"INSERT INTO volumes AS v
			(id, environment_id, server_id, name, label, kind, content, content_size, standalone,
				source_id, subpath, size_mb)
		VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12) RETURNING {COLUMNS}"
	)))
	.bind(id)
	.bind(new.environment)
	.bind(new.server)
	.bind(format!("podkit-vol-{id}"))
	.bind(new.label)
	.bind(kind)
	.bind(content)
	.bind(i32::try_from(size).unwrap_or(i32::MAX))
	.bind(new.standalone)
	.bind(new.source.map(|(id, _)| id))
	.bind(new.source.map_or("", |(_, subpath)| subpath))
	.bind(new.size_mb)
	.fetch_one(db)
	.await
}

/// Mounts `volume` into an application. The caller has checked that it may.
pub async fn insert_mount(
	db: impl sqlx::PgExecutor<'_>,
	volume: VolumeId,
	app: ApplicationId,
	mount_path: &str,
	read_only: bool,
) -> Result<(), sqlx::Error> {
	sqlx::query(
		"INSERT INTO volume_mounts (volume_id, application_id, mount_path, read_only)
		VALUES ($1, $2, $3, $4)",
	)
	.bind(volume)
	.bind(app)
	.bind(mount_path)
	.bind(read_only)
	.execute(db)
	.await?;
	Ok(())
}

/// A data volume of the application's own (not standalone) with its mount, named after the
/// application and the last part of the path. Run it in a transaction.
pub async fn create_for_app(
	conn: &mut PgConnection,
	app: &Application,
	mount_path: &str,
) -> Result<AppVolume, sqlx::Error> {
	let last = mount_path
		.rsplit('/')
		.find(|part| !part.is_empty())
		.unwrap_or_default();
	let mut label = format!("{}-{}", app.slug, &last[..last.len().min(150)]);
	let taken: bool = sqlx::query_scalar(
		"SELECT EXISTS (SELECT 1 FROM volumes WHERE environment_id = $1 AND label = $2)",
	)
	.bind(app.environment_id)
	.bind(&label)
	.fetch_one(&mut *conn)
	.await?;
	if taken {
		label = format!("{label}-{}", VolumeId::generate());
	}
	let volume = insert(
		&mut *conn,
		NewVolume {
			environment: app.environment_id,
			server: Some(app.server_id),
			label: &label,
			content: None,
			source: None,
			size_mb: None,
			standalone: false,
		},
	)
	.await?;
	insert_mount(&mut *conn, volume.id, app.id, mount_path, false).await?;
	Ok(AppVolume {
		id: volume.id,
		volume_id: volume.id,
		application_id: app.id,
		name: volume.name,
		mount_path: mount_path.to_owned(),
		read_only: false,
		label: volume.label,
		kind: VolumeKind::Data,
		standalone: false,
		server_id: volume.server_id,
		source_id: None,
	})
}

/// A data volume of the application's own at `mount_path`, for tests of what mounts do.
#[cfg(any(test, feature = "testing"))]
pub async fn seed(
	db: &PgPool,
	app: ApplicationId,
	mount_path: &str,
) -> Result<AppVolume, sqlx::Error> {
	let app = crate::applications::find_by_id(db, app)
		.await?
		.ok_or(sqlx::Error::RowNotFound)?;
	let mut conn = db.acquire().await?;
	create_for_app(&mut conn, &app, mount_path).await
}

/// The volume, its row locked until the transaction ends, and whether a delete holds it.
pub async fn lock(
	conn: &mut PgConnection,
	id: VolumeId,
) -> Result<Option<(Volume, bool)>, sqlx::Error> {
	#[derive(sqlx::FromRow)]
	struct Locked {
		#[sqlx(flatten)]
		volume: Volume,
		claimed: bool,
	}
	Ok(sqlx::query_as::<_, Locked>(sql(format!(
		"SELECT {COLUMNS}, COALESCE({CLAIMED}, FALSE) AS claimed
		FROM volumes v WHERE v.id = $1 FOR UPDATE"
	)))
	.bind(id)
	.fetch_optional(conn)
	.await?
	.map(|l| (l.volume, l.claimed)))
}

/// Takes the volumes for removal: nothing mounts them from now on.
pub async fn claim(db: impl sqlx::PgExecutor<'_>, ids: &[VolumeId]) -> Result<(), sqlx::Error> {
	let ids: Vec<i64> = ids.iter().map(|v| v.0).collect();
	sqlx::query("UPDATE volumes SET deleting_since = NOW() WHERE id = ANY($1)")
		.bind(ids)
		.execute(db)
		.await?;
	Ok(())
}

/// Lifts [`claim`] after a removal that failed.
pub async fn release(db: impl sqlx::PgExecutor<'_>, ids: &[VolumeId]) -> Result<(), sqlx::Error> {
	let ids: Vec<i64> = ids.iter().map(|v| v.0).collect();
	sqlx::query("UPDATE volumes SET deleting_since = NULL WHERE id = ANY($1)")
		.bind(ids)
		.execute(db)
		.await?;
	Ok(())
}

/// The volumes that go with the application: not standalone, mounted by it alone. Their rows
/// are locked in the caller's transaction, so no one else mounts them before it claims them.
async fn lock_owned(
	conn: &mut PgConnection,
	app: ApplicationId,
) -> Result<Vec<Volume>, sqlx::Error> {
	let ids: Vec<VolumeId> = sqlx::query_scalar(
		"SELECT v.id FROM volumes v JOIN volume_mounts m ON m.volume_id = v.id
		WHERE m.application_id = $1 AND NOT v.standalone ORDER BY v.id FOR UPDATE OF v",
	)
	.bind(app)
	.fetch_all(&mut *conn)
	.await?;
	// Asked again under the locks: an attach that held one has committed by now.
	sqlx::query_as::<_, Volume>(sql(format!(
		"SELECT {COLUMNS} FROM volumes v WHERE v.id = ANY($1) AND NOT EXISTS (
			SELECT 1 FROM volume_mounts m WHERE m.volume_id = v.id AND m.application_id <> $2)
		ORDER BY v.id"
	)))
	.bind(ids.iter().map(|v| v.0).collect::<Vec<_>>())
	.bind(app)
	.fetch_all(conn)
	.await
}

/// Claims the volumes that are removed from the server with the application.
pub async fn claim_owned(db: &PgPool, app: ApplicationId) -> Result<Vec<Volume>, sqlx::Error> {
	let mut tx = db.begin().await?;
	let owned = lock_owned(&mut tx, app).await?;
	claim(&mut *tx, &owned.iter().map(|v| v.id).collect::<Vec<_>>()).await?;
	tx.commit().await?;
	Ok(owned)
}

/// Lifts the claims of an application delete that was refused.
pub async fn release_owned(db: &PgPool, app: ApplicationId) -> Result<(), sqlx::Error> {
	sqlx::query(
		"UPDATE volumes SET deleting_since = NULL
		WHERE id IN (SELECT volume_id FROM volume_mounts WHERE application_id = $1)",
	)
	.bind(app)
	.execute(db)
	.await?;
	Ok(())
}

/// Removes the application's mounts before its row goes, with the volumes it owned alone:
/// the ones [`claim_owned`] took (their data is gone from the server), or all of them when the
/// server is left behind. A volume of the application's that stays becomes standalone; their
/// names are returned. Run it in the transaction that deletes the application, after its row
/// is locked.
pub async fn drop_with_application(
	conn: &mut PgConnection,
	app: ApplicationId,
	left_behind: bool,
) -> Result<Vec<String>, sqlx::Error> {
	let mounted: Vec<i64> = sqlx::query_scalar(
		"SELECT v.id FROM volumes v JOIN volume_mounts m ON m.volume_id = v.id
		WHERE m.application_id = $1 AND NOT v.standalone ORDER BY v.id FOR UPDATE OF v",
	)
	.bind(app)
	.fetch_all(&mut *conn)
	.await?;
	sqlx::query("DELETE FROM volume_mounts WHERE application_id = $1")
		.bind(app)
		.execute(&mut *conn)
		.await?;
	sqlx::query(
		"DELETE FROM volumes v WHERE v.id = ANY($1) AND ($2 OR v.deleting_since IS NOT NULL)
			AND NOT EXISTS (SELECT 1 FROM volume_mounts m WHERE m.volume_id = v.id)",
	)
	.bind(&mounted)
	.bind(left_behind)
	.execute(&mut *conn)
	.await?;
	sqlx::query_scalar(
		"UPDATE volumes SET standalone = TRUE, deleting_since = NULL WHERE id = ANY($1)
		RETURNING label::TEXT",
	)
	.bind(&mounted)
	.fetch_all(conn)
	.await
}

/// A copy of `source` in another environment, on the same server and with the same name and
/// content: what an environment clone makes. A folder of a writable volume source gets a
/// neighbour of its own, so the copy starts empty; a read-only one is the same library.
/// Returns its id.
pub async fn copy(
	db: impl sqlx::PgExecutor<'_>,
	source: VolumeId,
	environment: EnvironmentId,
	standalone: bool,
) -> Result<VolumeId, sqlx::Error> {
	let id = VolumeId::generate();
	sqlx::query(
		"INSERT INTO volumes
			(id, environment_id, server_id, name, label, kind, content, content_size, standalone,
				source_id, subpath, size_mb)
		SELECT $1, $2, v.server_id, $3, v.label, v.kind, v.content, v.content_size, $4,
			v.source_id,
			CASE WHEN s.read_only IS FALSE THEN left(v.subpath, 200) || '-' || $1::TEXT
				ELSE v.subpath END,
			v.size_mb
		FROM volumes v LEFT JOIN volume_sources s ON s.id = v.source_id WHERE v.id = $5",
	)
	.bind(id)
	.bind(environment)
	.bind(format!("podkit-vol-{id}"))
	.bind(standalone)
	.bind(source)
	.execute(db)
	.await?;
	Ok(id)
}

/// Deletes the row; its mounts and backup settings go with it.
pub async fn delete(db: impl sqlx::PgExecutor<'_>, id: VolumeId) -> Result<(), sqlx::Error> {
	sqlx::query("DELETE FROM volumes WHERE id = $1")
		.bind(id)
		.execute(db)
		.await?;
	Ok(())
}

/// Moves the data volumes that only `app` mounts along with it from `from` to `to`.
pub async fn follow(
	conn: &mut PgConnection,
	app: ApplicationId,
	from: ServerId,
	to: ServerId,
) -> Result<(), sqlx::Error> {
	sqlx::query(
		"UPDATE volumes v SET server_id = $3 WHERE v.server_id = $2
			AND EXISTS (SELECT 1 FROM volume_mounts m
				WHERE m.volume_id = v.id AND m.application_id = $1)
			AND NOT EXISTS (SELECT 1 FROM volume_mounts m
				WHERE m.volume_id = v.id AND m.application_id <> $1)",
	)
	.bind(app)
	.bind(from)
	.bind(to)
	.execute(conn)
	.await?;
	Ok(())
}

/// Waits for every attach of a volume of `app` that is in flight, so a read after it sees them.
pub async fn settle(db: &PgPool, app: ApplicationId) -> Result<(), sqlx::Error> {
	sqlx::query(
		"SELECT v.id FROM volumes v JOIN volume_mounts m ON m.volume_id = v.id
		WHERE m.application_id = $1 ORDER BY v.id FOR UPDATE OF v",
	)
	.bind(app)
	.execute(db)
	.await?;
	Ok(())
}

/// The data volumes `app` shares with other applications, as `name (also mounted by a, b)`.
pub async fn shared_data(
	db: impl sqlx::PgExecutor<'_>,
	app: ApplicationId,
) -> Result<Vec<String>, sqlx::Error> {
	sqlx::query_scalar(
		"SELECT v.label || ' (also mounted by ' || string_agg(a.name, ', ' ORDER BY a.name) || ')'
		FROM volume_mounts own
		JOIN volumes v ON v.id = own.volume_id AND v.kind = 'data'
		JOIN volume_mounts other ON other.volume_id = v.id AND other.application_id <> $1
		JOIN applications a ON a.id = other.application_id
		WHERE own.application_id = $1 GROUP BY v.id, v.label ORDER BY v.label",
	)
	.bind(app)
	.fetch_all(db)
	.await
}

/// The content of a file volume, opened.
///
/// # Errors
/// The database fails, or the stored value cannot be opened.
pub async fn content(
	db: impl sqlx::PgExecutor<'_>,
	secrets: &SecretBox,
	id: VolumeId,
) -> Result<String, sqlx::Error> {
	let sealed: Vec<u8> = sqlx::query_scalar("SELECT content FROM volumes WHERE id = $1")
		.bind(id)
		.fetch_one(db)
		.await?;
	if sealed.is_empty() {
		return Ok(String::new());
	}
	secrets
		.decrypt(&sealed)
		.map_err(|e| sqlx::Error::Decode(format!("file volume {id}: {e}").into()))
}

async fn tmpfs(db: &PgPool, id: VolumeId) -> Result<proto::VolumeSource, sqlx::Error> {
	let size: i32 = sqlx::query_scalar("SELECT size_mb FROM volumes WHERE id = $1")
		.bind(id)
		.fetch_one(db)
		.await?;
	Ok(proto::VolumeSource::Tmpfs {
		size_mb: size.unsigned_abs(),
	})
}

/// What a container of the application mounts: its data volumes, sourced folders and tmpfs, and
/// its file volumes as the agent writes them.
///
/// # Errors
/// The database fails, or a file's content cannot be opened.
pub async fn spec(
	db: &PgPool,
	secrets: &SecretBox,
	app: ApplicationId,
) -> Result<(Vec<proto::VolumeMount>, Vec<proto::FileMount>), sqlx::Error> {
	let mut volumes = Vec::new();
	let mut files = Vec::new();
	for m in mounts_of_app(db, app).await? {
		match m.kind {
			VolumeKind::Data | VolumeKind::Tmpfs => {
				// A name no Podman volume can have: an agent that ignores the source refuses it.
				let (name, source) = match m.source_id {
					Some(_) => (
						format!("source:{}", m.id),
						crate::volume_sources::mount(db, m.id).await?,
					),
					None if m.kind == VolumeKind::Tmpfs => {
						(format!("tmpfs:{}", m.id), tmpfs(db, m.id).await?)
					}
					None => (m.name, proto::VolumeSource::Named),
				};
				volumes.push(proto::VolumeMount {
					name,
					path: m.mount_path,
					read_only: m.read_only,
					source,
				});
			}
			VolumeKind::File => files.push(proto::FileMount {
				content: content(db, secrets, m.id).await?,
				path: m.mount_path,
			}),
		}
	}
	Ok((volumes, files))
}
