//! How a member arranged the sidebar of a team: favourites, folders and recent resources.
//!
//! Everything is per person and per team. Each write checks that the resource or project it
//! names belongs to the team and that the caller may read it, so another team's id answers
//! like a missing one. Reads return ids only: the caller joins them to what the shell already
//! lists (`projects::nav`), which is filtered by permission, so a stored id the role can no
//! longer read is simply not shown.

use sqlx::{PgConnection, PgPool};

use crate::auth::permission::{Action, Permissions, Resource};
use crate::error::{AppResult, ServerError};
use crate::ids::{ProjectId, TeamId, UserId};
use crate::projects::overview::ResourceKind;
use crate::validate;

mod live;
#[cfg(test)]
mod tests;

pub use live::{LiveDeploy, Wrong, live_deploy, wrong_count};

/// The grid holds this many.
pub const MAX_FAVOURITES: i64 = 12;
/// A project's folders, at most.
const MAX_FOLDERS: i64 = 30;
const MAX_NAME_LEN: usize = 40;
/// Fewer resources than this are listed loose: folders would be more to read than they save.
const DEFAULT_FOLDERS_FROM: usize = 4;

/// Ids of the folders nobody has stored yet (see [`default_folders`]).
pub const DEFAULT_APPS: i64 = -1;
pub const DEFAULT_DATA: i64 = -2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ResourceRef {
	pub kind: ResourceKind,
	pub id: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folder {
	pub id: i64,
	pub project: ProjectId,
	pub name: String,
	pub open: bool,
	pub members: Vec<ResourceRef>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Prefs {
	/// In order, per project.
	pub folders: Vec<Folder>,
	/// Projects whose folders are stored, even when that is none.
	pub arranged: Vec<ProjectId>,
	/// In the grid's order.
	pub favourites: Vec<ResourceRef>,
	/// Newest first.
	pub recents: Vec<ResourceRef>,
}

/// The folders of a project nobody has arranged: its apps and its data, once there is enough
/// of both to be worth grouping. Models stay loose. Nothing is stored until a change.
#[must_use]
pub fn default_folders(project: ProjectId, resources: &[ResourceRef]) -> Vec<Folder> {
	let (mut apps, mut data) = (Vec::new(), Vec::new());
	for r in resources {
		match r.kind {
			ResourceKind::Application | ResourceKind::Stack => apps.push(*r),
			ResourceKind::Database
			| ResourceKind::Volume
			| ResourceKind::External
			| ResourceKind::Bucket => data.push(*r),
			ResourceKind::Model | ResourceKind::Domain => {}
		}
	}
	if resources.len() < DEFAULT_FOLDERS_FROM || apps.is_empty() || data.is_empty() {
		return Vec::new();
	}
	[(DEFAULT_APPS, "Apps", apps), (DEFAULT_DATA, "Data", data)]
		.into_iter()
		.map(|(id, name, members)| Folder {
			id,
			project,
			name: name.to_owned(),
			open: true,
			members,
		})
		.collect()
}

#[derive(sqlx::FromRow)]
struct PrefRow {
	part: i32,
	id: i64,
	project: i64,
	name: String,
	open: bool,
	application_id: Option<i64>,
	database_id: Option<i64>,
	model_id: Option<i64>,
	stack_id: Option<i64>,
	volume_id: Option<i64>,
	external_id: Option<i64>,
	bucket_id: Option<i64>,
}

impl PrefRow {
	fn resource(&self) -> Option<ResourceRef> {
		[
			(ResourceKind::Application, self.application_id),
			(ResourceKind::Database, self.database_id),
			(ResourceKind::Model, self.model_id),
			(ResourceKind::Stack, self.stack_id),
			(ResourceKind::Volume, self.volume_id),
			(ResourceKind::External, self.external_id),
			(ResourceKind::Bucket, self.bucket_id),
		]
		.into_iter()
		.find_map(|(kind, id)| Some(ResourceRef { kind, id: id? }))
	}
}

/// Everything the sidebar needs, in one query.
///
/// # Errors
/// The database rejects the read.
pub async fn load(db: &PgPool, user: UserId, team: TeamId) -> Result<Prefs, sqlx::Error> {
	let rows = sqlx::query_as::<_, PrefRow>(
		"SELECT part, id, project, name, open, application_id, database_id, model_id, stack_id,
			volume_id, external_id, bucket_id
		FROM (
			SELECT 1 AS part, position::BIGINT AS sort, id, project_id AS project, name::TEXT, open,
				NULL::BIGINT AS application_id, NULL::BIGINT AS database_id,
				NULL::BIGINT AS model_id, NULL::BIGINT AS stack_id, NULL::BIGINT AS volume_id, NULL::BIGINT AS external_id, NULL::BIGINT AS bucket_id
			FROM sidebar_folders WHERE user_id = $1 AND team_id = $2
			UNION ALL
			SELECT 2, 0, 0, project_id, '', TRUE, NULL, NULL, NULL, NULL, NULL, NULL, NULL
			FROM sidebar_spaces WHERE user_id = $1 AND team_id = $2
			UNION ALL
			SELECT 3, id, folder_id, 0, '', TRUE, application_id, database_id, model_id, stack_id,
				volume_id, external_id, bucket_id
			FROM sidebar_resources WHERE user_id = $1 AND team_id = $2 AND folder_id IS NOT NULL
			UNION ALL
			SELECT 4, favourite_position::BIGINT, 0, 0, '', TRUE, application_id, database_id, model_id, stack_id,
				volume_id, external_id, bucket_id
			FROM sidebar_resources WHERE user_id = $1 AND team_id = $2 AND favourite_position IS NOT NULL
			UNION ALL
			(SELECT 5, -(EXTRACT(EPOCH FROM opened_at) * 1000000)::BIGINT, 0, 0, '', TRUE,
				application_id, database_id, model_id, stack_id, volume_id, external_id, bucket_id
			FROM sidebar_resources WHERE user_id = $1 AND team_id = $2 AND opened_at IS NOT NULL
			ORDER BY opened_at DESC LIMIT 20)
		) rows
		ORDER BY part, sort, id",
	)
	.bind(user)
	.bind(team)
	.fetch_all(db)
	.await?;

	let mut prefs = Prefs::default();
	for row in &rows {
		match row.part {
			1 => prefs.folders.push(Folder {
				id: row.id,
				project: ProjectId(row.project),
				name: row.name.clone(),
				open: row.open,
				members: Vec::new(),
			}),
			2 => prefs.arranged.push(ProjectId(row.project)),
			3 => {
				if let (Some(folder), Some(r)) = (
					prefs.folders.iter_mut().find(|f| f.id == row.id),
					row.resource(),
				) {
					folder.members.push(r);
				}
			}
			4 => prefs.favourites.extend(row.resource()),
			_ => prefs.recents.extend(row.resource()),
		}
	}
	Ok(prefs)
}

const fn column(kind: ResourceKind) -> &'static str {
	match kind {
		ResourceKind::Application => "application_id",
		ResourceKind::Database => "database_id",
		ResourceKind::Model => "model_id",
		ResourceKind::Stack => "stack_id",
		ResourceKind::Volume => "volume_id",
		ResourceKind::External => "external_id",
		ResourceKind::Bucket => "bucket_id",
		ResourceKind::Domain => panic!("domains are not sidebar resources"),
	}
}

const fn table(kind: ResourceKind) -> &'static str {
	match kind {
		ResourceKind::Application => "applications",
		ResourceKind::Database => "databases",
		ResourceKind::Model => "models",
		ResourceKind::Stack => "stacks",
		ResourceKind::Volume => "volumes",
		ResourceKind::External => "external_resources",
		ResourceKind::Bucket => "buckets",
		ResourceKind::Domain => "custom_domains",
	}
}

const fn permission(kind: ResourceKind) -> Resource {
	match kind {
		ResourceKind::Application => Resource::Application,
		ResourceKind::Database => Resource::Database,
		ResourceKind::Model => Resource::Model,
		ResourceKind::Stack => Resource::Stack,
		ResourceKind::Volume => Resource::Volume,
		ResourceKind::External => Resource::ExternalResource,
		ResourceKind::Bucket => Resource::Bucket,
		ResourceKind::Domain => Resource::Domain,
	}
}

/// The project of a row `x` of [`table`]: a volume or external resource belongs to its environment, the others to
/// their project.
const fn project_column(kind: ResourceKind) -> &'static str {
	match kind {
		ResourceKind::Volume | ResourceKind::External | ResourceKind::Bucket => {
			"(SELECT e.project_id FROM environments e WHERE e.id = x.environment_id)"
		}
		_ => "x.project_id",
	}
}

/// The project of a resource of `team` that the caller may read.
async fn project_of(
	db: &PgPool,
	perms: &Permissions,
	team: TeamId,
	r: ResourceRef,
) -> AppResult<ProjectId> {
	if !perms.can(Action::Read, permission(r.kind)) {
		return Err(ServerError::NotFound);
	}
	let sql = format!(
		"SELECT p.id FROM {} x JOIN projects p ON p.id = {} \
		 WHERE x.id = $1 AND p.team_id = $2",
		table(r.kind),
		project_column(r.kind)
	);
	sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql))
		.bind(r.id)
		.bind(team)
		.fetch_optional(db)
		.await?
		.map(ProjectId)
		.ok_or(ServerError::NotFound)
}

/// The statement that sets one fact about a person's row for a resource, making the row if
/// there is none. `$4` is the value of `set`.
fn upsert(kind: ResourceKind, set: &str, value: &str) -> sqlx::AssertSqlSafe<String> {
	sqlx::AssertSqlSafe(format!(
		"INSERT INTO sidebar_resources (team_id, user_id, {column}, {set}) VALUES ($1, $2, $3, {value}) \
		 ON CONFLICT (user_id, (COALESCE(application_id, 0)), (COALESCE(database_id, 0)), \
		 (COALESCE(model_id, 0)), (COALESCE(stack_id, 0)), (COALESCE(volume_id, 0)), (COALESCE(external_id, 0)), (COALESCE(bucket_id, 0))) DO UPDATE SET {set} = EXCLUDED.{set}",
		column = column(kind),
	))
}

/// Notes that the person opened a resource, for "Recent". Cheap enough for every page load:
/// one statement that writes nothing when it was noted within the last minute, and nothing
/// for a resource that is not the team's or that the role may not read.
///
/// # Errors
/// The database rejects the write; a page ignores it.
pub async fn record_open(
	db: &PgPool,
	perms: &Permissions,
	user: UserId,
	team: TeamId,
	r: ResourceRef,
) -> Result<(), sqlx::Error> {
	if !perms.can(Action::Read, permission(r.kind)) {
		return Ok(());
	}
	let column = column(r.kind);
	let sql = format!(
		"INSERT INTO sidebar_resources (team_id, user_id, {column}, opened_at) \
		 SELECT $1, $2, x.id, NOW() FROM {table} x JOIN projects p ON p.id = {project} \
		 WHERE x.id = $3 AND p.team_id = $1 \
		 ON CONFLICT (user_id, (COALESCE(application_id, 0)), (COALESCE(database_id, 0)), \
		 (COALESCE(model_id, 0)), (COALESCE(stack_id, 0)), (COALESCE(volume_id, 0)), (COALESCE(external_id, 0)), (COALESCE(bucket_id, 0))) DO UPDATE SET opened_at = NOW() \
		 WHERE sidebar_resources.opened_at IS NULL \
		 OR sidebar_resources.opened_at < NOW() - INTERVAL '1 minute'",
		table = table(r.kind),
		project = project_column(r.kind),
	);
	sqlx::query(sqlx::AssertSqlSafe(sql))
		.bind(team)
		.bind(user)
		.bind(r.id)
		.execute(db)
		.await?;
	Ok(())
}

/// Forgets what the person opened.
///
/// # Errors
/// The database rejects the write.
pub async fn clear_recents(db: &PgPool, user: UserId, team: TeamId) -> AppResult<()> {
	sqlx::query(
		"UPDATE sidebar_resources SET opened_at = NULL WHERE user_id = $1 AND team_id = $2",
	)
	.bind(user)
	.bind(team)
	.execute(db)
	.await?;
	Ok(())
}

/// Adds a resource at the end of the grid, or takes it off.
///
/// # Errors
/// The resource is not the team's, or the grid is full.
pub async fn set_favourite(
	db: &PgPool,
	perms: &Permissions,
	user: UserId,
	team: TeamId,
	r: ResourceRef,
	on: bool,
) -> AppResult<()> {
	project_of(db, perms, team, r).await?;
	if !on {
		let sql = format!(
			"UPDATE sidebar_resources SET favourite_position = NULL \
			 WHERE user_id = $1 AND team_id = $2 AND {} = $3",
			column(r.kind)
		);
		sqlx::query(sqlx::AssertSqlSafe(sql))
			.bind(user)
			.bind(team)
			.bind(r.id)
			.execute(db)
			.await?;
		return Ok(());
	}
	let (count, next): (i64, i32) = sqlx::query_as(
		"SELECT COUNT(*), COALESCE(MAX(favourite_position), 0) + 1 FROM sidebar_resources \
		 WHERE user_id = $1 AND team_id = $2 AND favourite_position IS NOT NULL",
	)
	.bind(user)
	.bind(team)
	.fetch_one(db)
	.await?;
	if count >= MAX_FAVOURITES {
		return Err(ServerError::Validation(format!(
			"Favourites are full ({MAX_FAVOURITES}). Remove one first."
		)));
	}
	// Already a favourite keeps its place.
	let sql = format!(
		"{} WHERE sidebar_resources.favourite_position IS NULL",
		upsert(r.kind, "favourite_position", "$4").0
	);
	sqlx::query(sqlx::AssertSqlSafe(sql))
		.bind(team)
		.bind(user)
		.bind(r.id)
		.bind(next)
		.execute(db)
		.await?;
	Ok(())
}

/// Every resource of the project the role may read, whatever its environment.
async fn resources_of(
	tx: &mut PgConnection,
	perms: &Permissions,
	project: ProjectId,
) -> Result<Vec<ResourceRef>, sqlx::Error> {
	let mut out = Vec::new();
	for kind in [
		ResourceKind::Application,
		ResourceKind::Stack,
		ResourceKind::Database,
		ResourceKind::Model,
		ResourceKind::Volume,
		ResourceKind::External,
		ResourceKind::Bucket,
	] {
		if !perms.can(Action::Read, permission(kind)) {
			continue;
		}
		let name = if kind == ResourceKind::Volume {
			"label"
		} else {
			"name"
		};
		let sql = format!(
			"SELECT x.id FROM {} x WHERE {} = $1 ORDER BY x.{name}, x.id",
			table(kind),
			project_column(kind)
		);
		let ids: Vec<i64> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
			.bind(project)
			.fetch_all(&mut *tx)
			.await?;
		out.extend(ids.into_iter().map(|id| ResourceRef { kind, id }));
	}
	Ok(out)
}

/// Stores the default folders before the first change to a project's arrangement, and returns
/// the ids they got (`Apps`, `Data`).
async fn arrange(
	tx: &mut PgConnection,
	perms: &Permissions,
	user: UserId,
	team: TeamId,
	project: ProjectId,
) -> AppResult<[Option<i64>; 2]> {
	let first = sqlx::query(
		"INSERT INTO sidebar_spaces (team_id, user_id, project_id) VALUES ($1, $2, $3) \
		 ON CONFLICT DO NOTHING",
	)
	.bind(team)
	.bind(user)
	.bind(project)
	.execute(&mut *tx)
	.await?
	.rows_affected()
		== 1;
	let mut ids = [None, None];
	if !first {
		return Ok(ids);
	}
	let resources = resources_of(&mut *tx, perms, project).await?;
	for (position, folder) in default_folders(project, &resources).iter().enumerate() {
		let id = insert_folder(&mut *tx, user, team, project, &folder.name, position).await?;
		for r in &folder.members {
			sqlx::query(upsert(r.kind, "folder_id", "$4"))
				.bind(team)
				.bind(user)
				.bind(r.id)
				.bind(id)
				.execute(&mut *tx)
				.await?;
		}
		ids[usize::from(folder.id == DEFAULT_DATA)] = Some(id);
	}
	Ok(ids)
}

async fn insert_folder(
	tx: &mut PgConnection,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	name: &str,
	position: usize,
) -> Result<i64, sqlx::Error> {
	sqlx::query_scalar(
		"INSERT INTO sidebar_folders (team_id, user_id, project_id, name, position) \
		 VALUES ($1, $2, $3, $4, $5) RETURNING id",
	)
	.bind(team)
	.bind(user)
	.bind(project)
	.bind(name)
	.bind(i32::try_from(position).unwrap_or(i32::MAX))
	.fetch_one(tx)
	.await
}

async fn project_in_team(
	db: &PgPool,
	perms: &Permissions,
	team: TeamId,
	project: ProjectId,
) -> AppResult<()> {
	if !perms.can(Action::Read, Resource::Project) {
		return Err(ServerError::NotFound);
	}
	crate::scope::project(db, team, project).await.map(|_| ())
}

/// A folder of this person in this project, after storing the defaults if that is what
/// `folder` names.
async fn folder_of(
	tx: &mut PgConnection,
	perms: &Permissions,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	folder: i64,
) -> AppResult<i64> {
	let ids = arrange(&mut *tx, perms, user, team, project).await?;
	let id = match folder {
		DEFAULT_APPS => ids[0],
		DEFAULT_DATA => ids[1],
		id => Some(id),
	}
	.ok_or(ServerError::NotFound)?;
	sqlx::query_scalar(
		"SELECT id FROM sidebar_folders \
		 WHERE id = $1 AND user_id = $2 AND team_id = $3 AND project_id = $4",
	)
	.bind(id)
	.bind(user)
	.bind(team)
	.bind(project)
	.fetch_optional(tx)
	.await?
	.ok_or(ServerError::NotFound)
}

fn folder_name(name: &str) -> AppResult<&str> {
	let name = name.trim();
	validate::text("Folder name", name, MAX_NAME_LEN)?;
	Ok(name)
}

/// Adds a folder after the project's others.
///
/// # Errors
/// The project is not the team's, the name is empty or long, or there are too many folders.
pub async fn create_folder(
	db: &PgPool,
	perms: &Permissions,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	name: &str,
) -> AppResult<i64> {
	let name = folder_name(name)?;
	project_in_team(db, perms, team, project).await?;
	let mut tx = db.begin().await?;
	arrange(&mut tx, perms, user, team, project).await?;
	let (count, next): (i64, i32) = sqlx::query_as(
		"SELECT COUNT(*), COALESCE(MAX(position), -1) + 1 FROM sidebar_folders \
		 WHERE user_id = $1 AND project_id = $2",
	)
	.bind(user)
	.bind(project)
	.fetch_one(&mut *tx)
	.await?;
	if count >= MAX_FOLDERS {
		return Err(ServerError::Validation(format!(
			"A project can have {MAX_FOLDERS} folders."
		)));
	}
	let id = insert_folder(
		&mut tx,
		user,
		team,
		project,
		name,
		usize::try_from(next).unwrap_or(0),
	)
	.await?;
	tx.commit().await?;
	Ok(id)
}

/// What to do to a folder.
#[derive(Debug, Clone, Copy)]
pub enum FolderChange<'a> {
	Rename(&'a str),
	Open(bool),
	/// The resources stay, loose.
	Delete,
}

/// # Errors
/// The folder is not this person's, or the new name is empty or long.
pub async fn change_folder(
	db: &PgPool,
	perms: &Permissions,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	folder: i64,
	change: FolderChange<'_>,
) -> AppResult<()> {
	if let FolderChange::Rename(name) = change {
		folder_name(name)?;
	}
	project_in_team(db, perms, team, project).await?;
	let mut tx = db.begin().await?;
	let id = folder_of(&mut tx, perms, user, team, project, folder).await?;
	let query = match change {
		FolderChange::Rename(name) => {
			sqlx::query("UPDATE sidebar_folders SET name = $2 WHERE id = $1")
				.bind(id)
				.bind(folder_name(name)?)
		}
		FolderChange::Open(open) => {
			sqlx::query("UPDATE sidebar_folders SET open = $2 WHERE id = $1")
				.bind(id)
				.bind(open)
		}
		FolderChange::Delete => sqlx::query("DELETE FROM sidebar_folders WHERE id = $1").bind(id),
	};
	query.execute(&mut *tx).await?;
	tx.commit().await?;
	Ok(())
}

/// Puts a resource in a folder of its own project, or (`None`) takes it out.
///
/// # Errors
/// The resource is not the team's, or the folder is not this person's in that project.
pub async fn move_to(
	db: &PgPool,
	perms: &Permissions,
	user: UserId,
	team: TeamId,
	r: ResourceRef,
	folder: Option<i64>,
) -> AppResult<()> {
	let project = project_of(db, perms, team, r).await?;
	let mut tx = db.begin().await?;
	let folder = if let Some(folder) = folder {
		Some(folder_of(&mut tx, perms, user, team, project, folder).await?)
	} else {
		arrange(&mut tx, perms, user, team, project).await?;
		None
	};
	sqlx::query(upsert(r.kind, "folder_id", "$4"))
		.bind(team)
		.bind(user)
		.bind(r.id)
		.bind(folder)
		.execute(&mut *tx)
		.await?;
	tx.commit().await?;
	Ok(())
}
