//! Volume use cases shared by the JSON API and the web UI: authorize, then
//! scope, then validate, then touch the database or the agent.

use axum::http::Method;
use sqlx::{PgConnection, PgPool};

use super::{
	AppVolume, LABEL_CONSTRAINT, MAX_CONTENT, MOUNT_PATH_CONSTRAINT, MOUNTED_CONSTRAINT, Mounter,
	NewVolume, Volume, VolumeKind,
};
use crate::agents::FleetError;
use crate::audit::{self, Diff, Target};
use crate::auth::permission::{Action, Resource, authorize};
use crate::db::is_unique_violation;
use crate::error::{AppResult, ServerError};
use crate::ids::{
	ApplicationId, EnvironmentId, ProjectId, ServerId, TeamId, UserId, VolumeId, VolumeSourceId,
};
use crate::state::AppState;
use crate::{environments, scope, validate};

/// Largest tmpfs volume, in MiB.
const MAX_TMPFS_MB: i32 = 64 * 1024;
pub(crate) const BAD_PATH: &str = "mount_path must be an absolute path other than /";

fn validation(message: impl Into<String>) -> ServerError {
	ServerError::Validation(message.into())
}

fn conflict(message: impl Into<String>) -> ServerError {
	ServerError::Conflict(message.into())
}

fn path_taken(e: sqlx::Error) -> ServerError {
	if is_unique_violation(&e, MOUNT_PATH_CONSTRAINT) {
		conflict("a volume is already mounted at that path")
	} else if is_unique_violation(&e, MOUNTED_CONSTRAINT) {
		conflict("the application already mounts that volume")
	} else {
		e.into()
	}
}

/// What keeps an application with data volumes from getting another: its failover setting and
/// a canary rollout without shared volumes. The canvas asks it too, so a staged mount is
/// refused with the same words.
pub(crate) async fn data_allowed(db: &PgPool, app: ApplicationId) -> AppResult<()> {
	if crate::failover::is_auto(db, app).await? {
		return Err(validation(
			"This application is set to fail over to another server, which a volume prevents: its data stays on one server. Turn failover off first.",
		));
	}
	let scaled = crate::replicas::config(db, app)
		.await?
		.is_some_and(|c| c.is_scaled());
	crate::canary::check_volumes(db, app, super::data_mounts(db, app).await? + 1, scaled).await
}

/// Locks the application's row until the transaction ends, and refuses one that is being
/// deleted or moved: both would miss a mount made now. Returns where it is.
async fn lock_app(
	conn: &mut PgConnection,
	app: ApplicationId,
) -> AppResult<(ServerId, EnvironmentId)> {
	let (server, environment, deleting): (ServerId, EnvironmentId, bool) = sqlx::query_as(
		"SELECT server_id, environment_id,
			COALESCE(deleting_since > NOW() - INTERVAL '10 minutes', FALSE)
		FROM applications WHERE id = $1 FOR UPDATE",
	)
	.bind(app)
	.fetch_optional(&mut *conn)
	.await?
	.ok_or(ServerError::ApplicationNotFound)?;
	if deleting {
		return Err(conflict("This application is being deleted."));
	}
	if crate::moves::moving(&mut *conn, app).await? {
		return Err(conflict(
			"This application is being moved. Try again when the move is done.",
		));
	}
	Ok((server, environment))
}

/// Adds a path to an application: a data volume of its own and its mount, in one step; needs
/// `create volume`. It is only mounted from the next deploy on.
pub async fn create(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
	mount_path: &str,
) -> AppResult<AppVolume> {
	authorize(db, user, team, Action::Create, Resource::Volume).await?;
	let mut app = scope::application(db, team, project, app).await?;
	data_allowed(db, app.id).await?;
	if !validate::abs_path(mount_path) {
		return Err(validation(BAD_PATH));
	}
	let mut tx = db.begin().await?;
	// A move that ended since the first read has changed the server.
	(app.server_id, app.environment_id) = lock_app(&mut tx, app.id).await?;
	let volume = super::create_for_app(&mut tx, &app, mount_path)
		.await
		.map_err(path_taken)?;
	tx.commit().await?;
	audit::log(
		db,
		user,
		team,
		"volume.create",
		Target::new("volume", volume.id)
			.named(mount_path)
			.in_project(project),
		Diff::new()
			.set("application_id", app.id.0)
			.set("mount_path", mount_path),
	)
	.await;
	Ok(volume)
}

/// An application's volumes, ordered by mount path; needs `read volume`.
pub async fn list(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
) -> AppResult<Vec<AppVolume>> {
	authorize(db, user, team, Action::Read, Resource::Volume).await?;
	let app = scope::application(db, team, project, app).await?;
	Ok(super::mounts_of_app(db, app.id).await?)
}

/// A volume of a team's project, else `VolumeNotFound`.
pub(crate) async fn scoped(
	db: &PgPool,
	team: TeamId,
	project: ProjectId,
	id: VolumeId,
) -> AppResult<Volume> {
	let found: bool = sqlx::query_scalar(
		"SELECT EXISTS (SELECT 1 FROM volumes v
			JOIN environments e ON e.id = v.environment_id
			JOIN projects p ON p.id = e.project_id
		WHERE v.id = $1 AND p.id = $2 AND p.team_id = $3)",
	)
	.bind(id)
	.bind(project)
	.bind(team)
	.fetch_one(db)
	.await?;
	match super::find(db, id).await? {
		Some(volume) if found => Ok(volume),
		_ => Err(ServerError::VolumeNotFound),
	}
}

/// A volume with who mounts it.
#[derive(Debug, Clone, serde::Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "VolumesSummary"))]
pub struct Summary {
	#[serde(flatten)]
	pub volume: Volume,
	pub mounted_by: Vec<Mounter>,
}

/// The volumes of a project, or of one environment; needs `read volume`. Never any content.
pub async fn list_in_project(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	environment: Option<EnvironmentId>,
) -> AppResult<Vec<Summary>> {
	authorize(db, user, team, Action::Read, Resource::Volume).await?;
	let project = scope::project(db, team, project).await?;
	let volumes = super::list_for_environment(db, project.id, environment).await?;
	let ids: Vec<_> = volumes.iter().map(|v| v.id).collect();
	let mut mounts = super::mounts_of(db, &ids).await?;
	Ok(volumes
		.into_iter()
		.map(|volume| {
			let (mounted_by, rest) = std::mem::take(&mut mounts)
				.into_iter()
				.partition(|m| m.volume_id == volume.id);
			mounts = rest;
			Summary { volume, mounted_by }
		})
		.collect())
}

/// One volume in full.
#[derive(Debug, Clone, serde::Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "VolumesDetail"))]
pub struct Detail {
	#[serde(flatten)]
	pub summary: Summary,
	/// The name of a data volume's server.
	pub server: Option<String>,
	/// A file volume's content, only for who may update volumes, and for an API token only
	/// with `read:sensitive`: it may hold secrets.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub content: Option<String>,
}

async fn detail(s: &AppState, user: UserId, team: TeamId, volume: Volume) -> AppResult<Detail> {
	let mounted_by = super::mounts_of(&s.db, &[volume.id]).await?;
	let server = sqlx::query_scalar("SELECT name::TEXT FROM servers WHERE id = $1")
		.bind(volume.server_id)
		.fetch_optional(&s.db)
		.await?;
	let content = if volume.kind == VolumeKind::File
		&& crate::auth::tokens::require_reveal().is_ok()
		&& authorize(&s.db, user, team, Action::Update, Resource::Volume)
			.await
			.is_ok()
	{
		Some(super::content(&s.db, &s.secrets, volume.id).await?)
	} else {
		None
	};
	Ok(Detail {
		summary: Summary { volume, mounted_by },
		server,
		content,
	})
}

/// One volume; needs `read volume`, and `update volume` for a file's content.
pub async fn get(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: VolumeId,
) -> AppResult<Detail> {
	authorize(&s.db, user, team, Action::Read, Resource::Volume).await?;
	let volume = scoped(&s.db, team, project, id).await?;
	detail(s, user, team, volume).await
}

/// A standalone volume to make.
#[derive(Debug, Clone)]
pub struct NewStandalone {
	/// The project's first when `None`.
	pub environment_id: Option<EnvironmentId>,
	pub name: String,
	pub kind: VolumeKind,
	/// Where a data volume lives; a file volume has none.
	pub server_id: Option<ServerId>,
	/// A file volume's text.
	pub content: Option<String>,
	/// Makes a data volume a folder of this volume source, on the source's server.
	pub source_id: Option<VolumeSourceId>,
	/// The folder inside the source.
	pub subpath: Option<String>,
	/// The cap of a tmpfs volume, in MiB.
	pub size_mb: Option<i32>,
}

fn check_name(name: &str) -> AppResult<&str> {
	let name = name.trim();
	if name.is_empty()
		|| name.chars().count() > 60
		|| name.chars().any(|c| c.is_control() || c == '/')
	{
		return Err(validation("a volume name has 1 to 60 characters and no /"));
	}
	Ok(name)
}

/// The sealed form of a file volume's content.
///
/// # Errors
/// Over the size cap, or encryption fails.
pub(crate) fn seal(s: &AppState, content: &str) -> AppResult<Vec<u8>> {
	if content.len() > MAX_CONTENT {
		return Err(ServerError::PayloadTooLarge(
			"a file volume holds at most 256 KiB".to_owned(),
		));
	}
	s.secrets.encrypt(content).map_err(|e| {
		tracing::error!("failed to encrypt a file volume: {e}");
		ServerError::Internal
	})
}

fn name_taken(e: sqlx::Error) -> ServerError {
	if is_unique_violation(&e, LABEL_CONSTRAINT) {
		conflict("a volume with that name already exists in this environment")
	} else {
		e.into()
	}
}

/// The granted source and the subpath a new volume of `team` is a folder of.
async fn folder(
	db: &PgPool,
	tx: &mut PgConnection,
	team: TeamId,
	new: &NewStandalone,
) -> AppResult<(crate::volume_sources::Source, String)> {
	let id = new.source_id.ok_or(ServerError::NotFound)?;
	let found = crate::volume_sources::granted(tx, id, team).await?;
	if new.server_id.is_some_and(|s| s != found.server_id) {
		return Err(validation(format!("{} is on {}", found.name, found.server)));
	}
	let subpath = crate::volume_sources::check_subpath(new.subpath.as_deref().unwrap_or_default())?;
	if subpath.is_empty() && !found.read_only {
		return Err(validation(
			"a writable source needs a subpath: a folder of the volume's own",
		));
	}
	// A grant of the source does not lend the server.
	scope::placeable_server(db, team, found.server_id).await?;
	Ok((found, subpath))
}

/// Makes a standalone volume; needs `create volume`. A data volume appears on its server with
/// the first container that mounts it, and so does a missing folder of a volume source, which
/// the team must be granted.
pub async fn create_volume(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	new: NewStandalone,
) -> AppResult<Volume> {
	let db = &s.db;
	authorize(db, user, team, Action::Create, Resource::Volume).await?;
	let project = scope::project(db, team, project).await?;
	let environment =
		environments::service::resolve(db, team, project.id, new.environment_id).await?;
	let name = check_name(&new.name)?;
	if new.kind != VolumeKind::Data && (new.source_id.is_some() || new.subpath.is_some()) {
		return Err(validation("only a data volume comes from a volume source"));
	}
	if new.kind != VolumeKind::Tmpfs && new.size_mb.is_some() {
		return Err(validation("only a tmpfs volume has a size"));
	}
	if new.kind != VolumeKind::File && new.content.is_some() {
		return Err(validation("only a file volume has content"));
	}
	let mut tx = db.begin().await?;
	let mut source = None;
	let (server, sealed) = match new.kind {
		VolumeKind::Data if new.source_id.is_some() => {
			let found = folder(db, &mut tx, team, &new).await?;
			let server = found.0.server_id;
			source = Some(found);
			(Some(server), None)
		}
		VolumeKind::Data => {
			if new.subpath.is_some() {
				return Err(validation("a subpath needs a volume source"));
			}
			let server = new
				.server_id
				.ok_or_else(|| validation("a data volume needs a server"))?;
			(
				Some(scope::placeable_server(db, team, server).await?.id),
				None,
			)
		}
		VolumeKind::File => {
			if new.server_id.is_some() {
				return Err(validation("a file volume has no server"));
			}
			let content = new.content.unwrap_or_default();
			(None, Some((seal(s, &content)?, content.len())))
		}
		VolumeKind::Tmpfs => {
			if new.server_id.is_some() {
				return Err(validation("a tmpfs volume has no server"));
			}
			if !new
				.size_mb
				.is_some_and(|mb| (1..=MAX_TMPFS_MB).contains(&mb))
			{
				return Err(validation("a tmpfs volume needs a size of 1 to 65536 MB"));
			}
			(None, None)
		}
	};
	let volume = super::insert(
		&mut *tx,
		NewVolume {
			environment,
			server,
			label: name,
			content: sealed.as_ref().map(|(c, n)| (c.as_slice(), *n)),
			source: source.as_ref().map(|(s, p)| (s.id, p.as_str())),
			size_mb: new.size_mb,
			standalone: true,
		},
	)
	.await
	.map_err(name_taken)?;
	tx.commit().await?;
	let mut diff = Diff::new().set("name", volume.label.clone()).set(
		"kind",
		match volume.kind {
			VolumeKind::Data => "data",
			VolumeKind::File => "file",
			VolumeKind::Tmpfs => "tmpfs",
		},
	);
	if let Some((from, subpath)) = source {
		diff = diff.set("source", from.name).set("subpath", subpath);
	}
	audit::log(
		db,
		user,
		team,
		"volume.create",
		Target::new("volume", volume.id)
			.named(&volume.label)
			.in_project(project.id),
		diff,
	)
	.await;
	Ok(volume)
}

/// What a `PATCH` changes; `None` leaves it.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "VolumesChange"))]
pub struct Change {
	#[serde(default)]
	pub name: Option<String>,
	#[serde(default)]
	pub content: Option<String>,
}

/// Renames a volume or replaces a file's content; needs `update volume`. Nothing is
/// redeployed: the answer lists the mounters, whose next deploy writes the new content.
pub async fn update(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: VolumeId,
	change: Change,
) -> AppResult<Detail> {
	let db = &s.db;
	authorize(db, user, team, Action::Update, Resource::Volume).await?;
	let volume = scoped(db, team, project, id).await?;
	let name = change.name.as_deref().map(check_name).transpose()?;
	let sealed = match &change.content {
		Some(_) if volume.kind != VolumeKind::File => {
			return Err(validation("a data volume has no content"));
		}
		Some(content) => Some((seal(s, content)?, content)),
		None => None,
	};
	let mut diff = Diff::new();
	if let Some(name) = name {
		diff = diff.changed("name", volume.label.clone(), name.to_owned());
	}
	if let Some((_, content)) = &sealed
		&& super::content(db, &s.secrets, volume.id).await? != **content
	{
		diff = diff.secret("content");
	}
	sqlx::query(
		"UPDATE volumes SET label = COALESCE($2, label), content = COALESCE($3, content),
			content_size = COALESCE($4, content_size) WHERE id = $1",
	)
	.bind(volume.id)
	.bind(name)
	.bind(sealed.as_ref().map(|(c, _)| c.as_slice()))
	.bind(
		sealed
			.as_ref()
			.and_then(|(_, c)| i32::try_from(c.len()).ok()),
	)
	.execute(db)
	.await
	.map_err(name_taken)?;
	audit::log(
		db,
		user,
		team,
		"volume.update",
		Target::new("volume", volume.id)
			.named(name.unwrap_or(&volume.label))
			.in_project(project),
		diff,
	)
	.await;
	let volume = scoped(db, team, project, id).await?;
	detail(s, user, team, volume).await
}

/// Mounts an existing volume into an application; needs `update application` and
/// `read volume`. Nothing is redeployed.
#[allow(
	clippy::too_many_arguments,
	reason = "who asks, then what is mounted where"
)]
pub async fn attach(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
	id: VolumeId,
	mount_path: &str,
	read_only: bool,
) -> AppResult<AppVolume> {
	authorize(db, user, team, Action::Update, Resource::Application).await?;
	authorize(db, user, team, Action::Read, Resource::Volume).await?;
	let app = scope::application(db, team, project, app).await?;
	let volume = scoped(db, team, project, id).await?;
	if !validate::abs_path(mount_path) {
		return Err(validation(BAD_PATH));
	}
	if volume.kind == VolumeKind::Data {
		data_allowed(db, app.id).await?;
	}
	let resource = crate::policies::Resource::new(crate::policies::Kind::Application, app.id.0);
	crate::policies::check_mount(db, team, Some(resource), volume.source_id, None).await?;

	let mut tx = db.begin().await?;
	let (server, environment) = lock_app(&mut tx, app.id).await?;
	let (volume, claimed) = super::lock(&mut tx, volume.id)
		.await?
		.ok_or(ServerError::VolumeNotFound)?;
	if claimed {
		return Err(conflict("This volume is being deleted."));
	}
	crate::buckets::refuse_volume(&mut *tx, volume.id).await?;
	if volume.environment_id != environment {
		return Err(validation(format!(
			"{} is in another environment than {}.",
			volume.label, app.name
		)));
	}
	if let Some(on) = volume.server_id.filter(|on| *on != server) {
		let names: Vec<String> = sqlx::query_scalar(
			"SELECT name::TEXT FROM servers WHERE id IN ($1, $2) ORDER BY id = $2",
		)
		.bind(on)
		.bind(server)
		.fetch_all(&mut *tx)
		.await?;
		return Err(validation(format!(
			"{} lives on {} and {} runs on {}. Use a file volume, or move the application.",
			volume.label,
			names.first().map_or("another server", String::as_str),
			app.name,
			names.last().map_or("another", String::as_str),
		)));
	}
	let moving: bool = sqlx::query_scalar(
		"SELECT EXISTS (SELECT 1 FROM volume_mounts m
			JOIN application_moves v ON v.application_id = m.application_id
		WHERE m.volume_id = $1 AND v.status IN ('queued', 'running'))",
	)
	.bind(volume.id)
	.fetch_one(&mut *tx)
	.await?;
	if moving && volume.kind == VolumeKind::Data {
		return Err(conflict(
			"An application that mounts this volume is being moved. Try again when the move is done.",
		));
	}
	super::insert_mount(&mut *tx, volume.id, app.id, mount_path, read_only)
		.await
		.map_err(path_taken)?;
	tx.commit().await?;
	audit::log(
		db,
		user,
		team,
		"volume.attach",
		Target::new("volume", volume.id)
			.named(&volume.label)
			.in_project(project),
		Diff::new()
			.set("application_id", app.id.0)
			.set("mount_path", mount_path)
			.set("read_only", read_only),
	)
	.await;
	super::mounts_of_app(db, app.id)
		.await?
		.into_iter()
		.find(|m| m.id == volume.id)
		.ok_or(ServerError::VolumeNotFound)
}

async fn detached(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
	volume: &Volume,
) {
	audit::log(
		db,
		user,
		team,
		"volume.detach",
		Target::new("volume", volume.id)
			.named(&volume.label)
			.in_project(project),
		Diff::new().set("application_id", app.0),
	)
	.await;
}

/// Removes a mount and keeps the volume and its data, which becomes standalone when nothing
/// else mounts it; needs `update application` and `read volume`.
pub async fn unlink(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
	id: VolumeId,
) -> AppResult<()> {
	authorize(db, user, team, Action::Update, Resource::Application).await?;
	authorize(db, user, team, Action::Read, Resource::Volume).await?;
	let app = scope::application(db, team, project, app).await?;
	let volume = scoped(db, team, project, id).await?;
	let mut tx = db.begin().await?;
	lock_app(&mut tx, app.id).await?;
	super::lock(&mut tx, volume.id).await?;
	let gone =
		sqlx::query("DELETE FROM volume_mounts WHERE volume_id = $1 AND application_id = $2")
			.bind(volume.id)
			.bind(app.id)
			.execute(&mut *tx)
			.await?
			.rows_affected();
	if gone == 0 {
		return Err(ServerError::VolumeNotFound);
	}
	sqlx::query(
		"UPDATE volumes SET standalone = TRUE WHERE id = $1
			AND NOT EXISTS (SELECT 1 FROM volume_mounts WHERE volume_id = $1)",
	)
	.bind(volume.id)
	.execute(&mut *tx)
	.await?;
	tx.commit().await?;
	detached(db, user, team, project, app.id, &volume).await;
	Ok(())
}

/// Removes a volume from the application's Volumes tab. A volume made there that nothing else
/// mounts is deleted with its data (needs `delete volume`); any other stays and only the mount
/// goes. Returns whether the volume was deleted.
pub async fn detach(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
	id: VolumeId,
) -> AppResult<bool> {
	let db = &s.db;
	let app = scope::application(db, team, project, app).await?;
	let mine = super::mounts_of_app(db, app.id)
		.await?
		.into_iter()
		.find(|m| m.id == id);
	let Some(mine) = mine else {
		// The permission first, so who may not detach learns nothing about the volume.
		authorize(db, user, team, Action::Update, Resource::Application).await?;
		return Err(ServerError::VolumeNotFound);
	};
	let others = super::mounts_of(db, &[id])
		.await?
		.iter()
		.any(|m| m.application_id != app.id);
	if mine.standalone || others {
		unlink(db, user, team, project, app.id, id).await?;
		return Ok(false);
	}
	authorize(db, user, team, Action::Delete, Resource::Volume).await?;
	destroy(s, team, id, Some(app.id)).await?;
	audit::log(
		db,
		user,
		team,
		"volume.delete",
		Target::new("volume", id).in_project(project),
		Diff::new().set("application_id", app.id.0),
	)
	.await;
	Ok(true)
}

/// Removes a volume's data from its server and then its row. Refused while an application
/// other than `owner` mounts it, or any application when there is no owner.
async fn destroy(
	s: &AppState,
	team: TeamId,
	id: VolumeId,
	owner: Option<ApplicationId>,
) -> AppResult<()> {
	let mut tx = s.db.begin().await?;
	let (volume, claimed) = super::lock(&mut tx, id)
		.await?
		.ok_or(ServerError::VolumeNotFound)?;
	if claimed {
		return Err(conflict("This volume is already being deleted."));
	}
	let mounters: Vec<String> = super::mounts_of(&mut *tx, &[id])
		.await?
		.into_iter()
		.filter(|m| Some(m.application_id) != owner)
		.map(|m| m.application)
		.collect();
	if !mounters.is_empty() {
		return Err(conflict(format!(
			"{} is mounted by {}. Detach it first.",
			volume.label,
			mounters.join(", ")
		)));
	}
	// A file volume's content is copied into a sandbox; a data volume is mounted.
	if volume.kind == VolumeKind::Data {
		let sandboxes: Vec<String> = sqlx::query_scalar(
			"SELECT name FROM sandboxes WHERE NOT removed AND workspace->>'kind' = 'volume'
				AND workspace->>'volume_id' = $1::TEXT ORDER BY name",
		)
		.bind(id)
		.fetch_all(&mut *tx)
		.await?;
		if !sandboxes.is_empty() {
			return Err(conflict(format!(
				"{} is mounted by the sandboxes {}. Stop them first.",
				volume.label,
				sandboxes.join(", ")
			)));
		}
	}
	crate::buckets::refuse_volume(&mut *tx, id).await?;
	super::claim(&mut *tx, &[id]).await?;
	tx.commit().await?;

	if let Err(e) = remove_data(s, team, &volume).await {
		super::release(&s.db, &[id]).await?;
		return Err(e);
	}
	super::delete(&s.db, id).await?;
	Ok(())
}

async fn remove_data(s: &AppState, team: TeamId, volume: &Volume) -> AppResult<()> {
	// The folder behind a volume source is the administrator's and is never removed.
	let Some(server) = volume.server_id.filter(|_| volume.source_id.is_none()) else {
		return Ok(());
	};
	let server = scope::resource_server(&s.db, team, server).await?;
	s.agents
		.client(s, &server)
		.await?
		.send(Method::DELETE, &format!("/v1/volumes/{}", volume.name))
		.await
		.map_err(|e| match e {
			FleetError::Conflict(_) => conflict("volume is in use; stop the application first"),
			e => e.into(),
		})
}

/// Deletes a volume and its data; needs `delete volume`. Refused while any application mounts
/// it, and when its server does not answer.
pub async fn remove(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: VolumeId,
) -> AppResult<VolumeId> {
	authorize(&s.db, user, team, Action::Delete, Resource::Volume).await?;
	let volume = scoped(&s.db, team, project, id).await?;
	destroy(s, team, volume.id, None).await?;
	audit::log(
		&s.db,
		user,
		team,
		"volume.delete",
		Target::new("volume", volume.id)
			.named(&volume.label)
			.in_project(project),
		Diff::new().set("name", volume.label.clone()),
	)
	.await;
	Ok(volume.id)
}

/// A volume on one server, with one of what mounts it; a volume nothing mounts has one row
/// without an application.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct ServerVolume {
	pub id: i64,
	pub name: String,
	pub label: String,
	pub mount_path: Option<String>,
	pub application_id: Option<i64>,
	pub application_name: Option<String>,
	pub project_id: i64,
	pub project_name: String,
}

/// The team's volumes on `server`; needs `read volume`. A server lent to other teams also holds
/// their volumes, which this never lists.
pub async fn on_server(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	server: ServerId,
) -> AppResult<Vec<ServerVolume>> {
	authorize(db, user, team, Action::Read, Resource::Volume).await?;
	Ok(sqlx::query_as(
		"SELECT v.id, v.name, v.label, m.mount_path, a.id AS application_id, \
			 a.name AS application_name, p.id AS project_id, p.name AS project_name \
		 FROM volumes v \
		 JOIN environments e ON e.id = v.environment_id \
		 JOIN projects p ON p.id = e.project_id \
		 LEFT JOIN volume_mounts m ON m.volume_id = v.id \
		 LEFT JOIN applications a ON a.id = m.application_id \
		 WHERE p.team_id = $1 AND v.server_id = $2 \
		 ORDER BY p.name, a.name, m.mount_path, v.label",
	)
	.bind(team.0)
	.bind(server.0)
	.fetch_all(db)
	.await?)
}
