//! Volume sources: folders an administrator registers on a server, and grants to teams. A team
//! never types a host path; it picks a source and a folder inside it.

use axum::http::Method;
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool};

use crate::audit::{Diff, Target};
use crate::error::{AppResult, ServerError};
use crate::ids::{ServerId, TeamId, UserId, VolumeId, VolumeSourceId};
use crate::quotas::service::is_instance_admin;
use crate::state::AppState;

pub mod routes;

/// Whether teams see only a folder of their own below the root, or the root itself.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, sqlx::Type, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[sqlx(type_name = "varchar", rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum Isolation {
	#[default]
	PerTeam,
	Whole,
}

/// Whether the folder is relabelled for `SELinux`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, sqlx::Type, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[sqlx(type_name = "varchar", rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum Relabel {
	#[default]
	None,
	Shared,
}

/// A row of `volume_sources` with its server's name. The root is the administrator's to see.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "VolumeSourcesSource"))]
pub struct Source {
	pub id: VolumeSourceId,
	pub name: String,
	pub server_id: ServerId,
	pub server: String,
	pub root: String,
	pub isolation: Isolation,
	pub read_only: bool,
	pub relabel: Relabel,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Team {
	#[serde(skip)]
	source_id: VolumeSourceId,
	pub id: TeamId,
	pub name: String,
}

/// A source as the administrator sees it.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "VolumeSourcesView"))]
pub struct View {
	#[serde(flatten)]
	pub source: Source,
	/// The teams it is granted to.
	pub teams: Vec<Team>,
	/// How many volumes use it.
	pub volumes: i64,
}

/// A source as a team it is granted to sees it: never the root.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Offer {
	pub id: VolumeSourceId,
	pub name: String,
	pub server_id: ServerId,
	pub server: String,
	pub isolation: Isolation,
	pub read_only: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct NewSource {
	pub name: String,
	pub server_id: ServerId,
	pub root: String,
	#[serde(default)]
	pub isolation: Isolation,
	/// A `whole` source is read only unless this says otherwise.
	#[serde(default)]
	pub read_only: Option<bool>,
	#[serde(default)]
	pub relabel: Relabel,
}

/// What may change. The server, root and isolation decide which data a volume sees, so another
/// one is another source.
#[derive(Debug, Clone, Default, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "VolumeSourcesChange"))]
pub struct Change {
	#[serde(default)]
	pub name: Option<String>,
	#[serde(default)]
	pub read_only: Option<bool>,
	#[serde(default)]
	pub relabel: Option<Relabel>,
}

const COLUMNS: &str = "s.id, s.name::TEXT AS name, s.server_id, v.name::TEXT AS server, \
	s.root::TEXT AS root, s.isolation, s.read_only, s.relabel";
const NAME_CONSTRAINT: &str = "volume_sources_name_key";

fn validation(message: impl Into<String>) -> ServerError {
	ServerError::Validation(message.into())
}

fn check_name(name: &str) -> AppResult<&str> {
	let name = name.trim();
	if name.is_empty() || name.chars().count() > 60 || name.chars().any(char::is_control) {
		return Err(validation("a source name has 1 to 60 characters"));
	}
	Ok(name)
}

/// The parts of `path`, refusing what could leave the folder it is below or break a mount.
fn parts(path: &str) -> Option<Vec<&str>> {
	if path.chars().any(|c| c == ':' || c.is_control()) {
		return None;
	}
	let parts: Vec<&str> = path
		.split('/')
		.filter(|p| !matches!(*p, "" | "."))
		.collect();
	(!parts.contains(&"..")).then_some(parts)
}

fn check_root(root: &str) -> AppResult<String> {
	let root = root.trim();
	match parts(root) {
		Some(parts) if root.starts_with('/') && !parts.is_empty() && root.len() <= 1024 => {
			Ok(format!("/{}", parts.join("/")))
		}
		_ => Err(validation(
			"the root is an absolute folder other than /, without .. or :",
		)),
	}
}

/// A subpath in its one spelling: relative, no `..`, at most 255 bytes.
///
/// # Errors
/// It is none of those.
pub fn check_subpath(subpath: &str) -> AppResult<String> {
	let subpath = subpath.trim();
	match parts(subpath) {
		Some(parts) if !subpath.starts_with('/') && subpath.len() <= 255 => Ok(parts.join("/")),
		_ => Err(validation(
			"the subpath is a relative folder of at most 255 bytes, without .. or :",
		)),
	}
}

fn name_taken(e: sqlx::Error) -> ServerError {
	if crate::db::is_unique_violation(&e, NAME_CONSTRAINT) {
		ServerError::Conflict("a volume source with that name already exists".to_owned())
	} else {
		e.into()
	}
}

/// Sources are the instance administrator's; to anyone else they do not exist.
async fn require(db: &PgPool, user: UserId) -> AppResult<()> {
	if is_instance_admin(db, user).await? {
		Ok(())
	} else {
		Err(ServerError::NotFound)
	}
}

async fn find(
	db: impl sqlx::PgExecutor<'_>,
	id: VolumeSourceId,
) -> Result<Option<Source>, sqlx::Error> {
	sqlx::query_as::<_, Source>(sqlx::AssertSqlSafe(format!(
		"SELECT {COLUMNS} FROM volume_sources s JOIN servers v ON v.id = s.server_id
		WHERE s.id = $1"
	)))
	.bind(id)
	.fetch_optional(db)
	.await
}

async fn one(db: &PgPool, id: VolumeSourceId) -> AppResult<Source> {
	find(db, id).await?.ok_or(ServerError::NotFound)
}

/// The volumes on a source, and the sandboxes whose container may still have it mounted, of one
/// team or of all, as `name (team)`.
async fn used_by(
	db: impl sqlx::PgExecutor<'_>,
	id: VolumeSourceId,
	team: Option<TeamId>,
) -> Result<Vec<String>, sqlx::Error> {
	sqlx::query_scalar(
		"SELECT label FROM (
			SELECT v.label || ' (' || t.name || ')' AS label FROM volumes v
			JOIN environments e ON e.id = v.environment_id
			JOIN projects p ON p.id = e.project_id
			JOIN teams t ON t.id = p.team_id
			WHERE v.source_id = $1 AND ($2::BIGINT IS NULL OR t.id = $2)
			UNION ALL
			SELECT 'sandbox ' || s.name || ' (' || t.name || ')' FROM sandboxes s
			JOIN teams t ON t.id = s.team_id
			WHERE NOT s.removed AND s.workspace->>'kind' = 'source'
				AND s.workspace->>'source_id' = $1::TEXT AND ($2::BIGINT IS NULL OR t.id = $2)
		) u ORDER BY label",
	)
	.bind(id)
	.bind(team)
	.fetch_all(db)
	.await
}

/// Locks the source's row, so a volume cannot appear on it while it is taken away.
async fn lock(conn: &mut PgConnection, id: VolumeSourceId) -> AppResult<()> {
	sqlx::query("SELECT id FROM volume_sources WHERE id = $1 FOR UPDATE")
		.bind(id)
		.fetch_optional(conn)
		.await?
		.map(drop)
		.ok_or(ServerError::NotFound)
}

/// The source for a new volume of `team`, held until the transaction ends. An ungranted one
/// is not found.
///
/// # Errors
/// No such source for the team.
pub async fn granted(
	conn: &mut PgConnection,
	id: VolumeSourceId,
	team: TeamId,
) -> AppResult<Source> {
	sqlx::query_as::<_, Source>(sqlx::AssertSqlSafe(format!(
		"SELECT {COLUMNS} FROM volume_sources s JOIN servers v ON v.id = s.server_id
		WHERE s.id = $1 AND EXISTS (SELECT 1 FROM volume_source_grants g
			WHERE g.source_id = s.id AND g.team_id = $2)
		FOR SHARE OF s"
	)))
	.bind(id)
	.bind(team)
	.fetch_optional(conn)
	.await?
	.ok_or(ServerError::NotFound)
}

/// The sources granted to `team`, by name.
pub async fn offers(
	db: impl sqlx::PgExecutor<'_>,
	team: TeamId,
) -> Result<Vec<Offer>, sqlx::Error> {
	sqlx::query_as::<_, Offer>(
		"SELECT s.id, s.name::TEXT AS name, s.server_id, v.name::TEXT AS server, s.isolation,
			s.read_only
		FROM volume_sources s JOIN servers v ON v.id = s.server_id
		JOIN volume_source_grants g ON g.source_id = s.id
		WHERE g.team_id = $1 ORDER BY s.name, s.id",
	)
	.bind(team)
	.fetch_all(db)
	.await
}

/// What the agent is told to mount for a sourced volume. A team's own folder is named by the
/// control plane, never by the tenant.
///
/// # Errors
/// The database fails, or the volume has no source.
pub async fn mount(
	db: impl sqlx::PgExecutor<'_>,
	volume: VolumeId,
) -> Result<proto::VolumeSource, sqlx::Error> {
	let (root, relabel, isolation, subpath, team): (String, Relabel, Isolation, String, TeamId) =
		sqlx::query_as(
			"SELECT s.root::TEXT, s.relabel, s.isolation, v.subpath::TEXT, p.team_id
			FROM volumes v JOIN volume_sources s ON s.id = v.source_id
			JOIN environments e ON e.id = v.environment_id
			JOIN projects p ON p.id = e.project_id
			WHERE v.id = $1",
		)
		.bind(volume)
		.fetch_one(db)
		.await?;
	Ok(folder(root, relabel, isolation, team, &subpath))
}

/// The folder of `subpath` under a source's root that is `team`'s.
fn folder(
	root: String,
	relabel: Relabel,
	isolation: Isolation,
	team: TeamId,
	subpath: &str,
) -> proto::VolumeSource {
	let subpath = match isolation {
		Isolation::Whole => subpath.to_owned(),
		Isolation::PerTeam if subpath.is_empty() => format!("team-{team}"),
		Isolation::PerTeam => format!("team-{team}/{subpath}"),
	};
	proto::VolumeSource::HostPath {
		root,
		subpath,
		relabel: relabel == Relabel::Shared,
	}
}

impl Source {
	/// What the agent is told to mount for `team`'s `subpath` of this source.
	#[must_use]
	pub fn folder(&self, team: TeamId, subpath: &str) -> proto::VolumeSource {
		folder(
			self.root.clone(),
			self.relabel,
			self.isolation,
			team,
			subpath,
		)
	}
}

/// Every source with its grants; instance administrator only.
pub async fn list(db: &PgPool, user: UserId) -> AppResult<Vec<View>> {
	require(db, user).await?;
	let sources = sqlx::query_as::<_, Source>(sqlx::AssertSqlSafe(format!(
		"SELECT {COLUMNS} FROM volume_sources s JOIN servers v ON v.id = s.server_id
		ORDER BY s.name, s.id"
	)))
	.fetch_all(db)
	.await?;
	let mut teams: Vec<Team> = sqlx::query_as(
		"SELECT g.source_id, t.id, t.name::TEXT AS name FROM volume_source_grants g
		JOIN teams t ON t.id = g.team_id ORDER BY t.name, t.id",
	)
	.fetch_all(db)
	.await?;
	let counts: Vec<(VolumeSourceId, i64)> = sqlx::query_as(
		"SELECT source_id, COUNT(*) FROM volumes WHERE source_id IS NOT NULL GROUP BY source_id",
	)
	.fetch_all(db)
	.await?;
	Ok(sources
		.into_iter()
		.map(|source| {
			let (mine, rest) = std::mem::take(&mut teams)
				.into_iter()
				.partition(|t| t.source_id == source.id);
			teams = rest;
			let volumes = counts
				.iter()
				.find(|(id, _)| *id == source.id)
				.map_or(0, |c| c.1);
			View {
				source,
				teams: mine,
				volumes,
			}
		})
		.collect())
}

/// Every server a source can be registered on, `(id, name)`; instance administrator only.
pub async fn servers(db: &PgPool, user: UserId) -> AppResult<Vec<(ServerId, String)>> {
	require(db, user).await?;
	Ok(
		sqlx::query_as("SELECT id, name::TEXT FROM servers ORDER BY name, id")
			.fetch_all(db)
			.await?,
	)
}

/// Every team a source can be granted to, `(id, name)`; instance administrator only.
pub async fn teams(db: &PgPool, user: UserId) -> AppResult<Vec<(TeamId, String)>> {
	require(db, user).await?;
	Ok(
		sqlx::query_as("SELECT id, name::TEXT FROM teams ORDER BY name, id")
			.fetch_all(db)
			.await?,
	)
}

async fn audit(
	db: &PgPool,
	user: UserId,
	action: &str,
	id: VolumeSourceId,
	name: &str,
	diff: Diff,
) {
	crate::admin::service::record(
		db,
		user,
		action,
		Target::new("volume_source", id.0).named(name),
		diff,
	)
	.await;
}

/// Registers a source; instance administrator only.
pub async fn create(db: &PgPool, user: UserId, new: NewSource) -> AppResult<Source> {
	require(db, user).await?;
	let name = check_name(&new.name)?;
	let root = check_root(&new.root)?;
	if crate::servers::find(db, new.server_id).await?.is_none() {
		return Err(ServerError::ServerNotFound);
	}
	let id = VolumeSourceId::generate();
	let read_only = new.read_only.unwrap_or(new.isolation == Isolation::Whole);
	sqlx::query(
		"INSERT INTO volume_sources (id, name, server_id, root, isolation, read_only, relabel)
		VALUES ($1, $2, $3, $4, $5, $6, $7)",
	)
	.bind(id)
	.bind(name)
	.bind(new.server_id)
	.bind(&root)
	.bind(new.isolation)
	.bind(read_only)
	.bind(new.relabel)
	.execute(db)
	.await
	.map_err(name_taken)?;
	let diff = Diff::new()
		.set("server_id", new.server_id.0)
		.set("root", root)
		.set("read_only", read_only);
	audit(db, user, "volume_source.create", id, name, diff).await;
	one(db, id).await
}

/// Renames a source or changes how it is mounted from the next deploy on.
pub async fn update(
	db: &PgPool,
	user: UserId,
	id: VolumeSourceId,
	change: Change,
) -> AppResult<Source> {
	require(db, user).await?;
	let before = one(db, id).await?;
	let name = change.name.as_deref().map(check_name).transpose()?;
	sqlx::query(
		"UPDATE volume_sources SET name = COALESCE($2, name), read_only = COALESCE($3, read_only),
			relabel = COALESCE($4, relabel) WHERE id = $1",
	)
	.bind(id)
	.bind(name)
	.bind(change.read_only)
	.bind(change.relabel)
	.execute(db)
	.await
	.map_err(name_taken)?;
	let after = one(db, id).await?;
	let diff = Diff::new()
		.changed("name", before.name, after.name.clone())
		.changed("read_only", before.read_only, after.read_only)
		.changed(
			"relabel",
			before.relabel == Relabel::Shared,
			after.relabel == Relabel::Shared,
		);
	audit(db, user, "volume_source.update", id, &after.name, diff).await;
	Ok(after)
}

/// Unregisters a source; refused while a volume uses it. The folder is not touched.
pub async fn delete(db: &PgPool, user: UserId, id: VolumeSourceId) -> AppResult<()> {
	require(db, user).await?;
	let source = one(db, id).await?;
	let mut tx = db.begin().await?;
	lock(&mut tx, id).await?;
	let volumes = used_by(&mut *tx, id, None).await?;
	if !volumes.is_empty() {
		return Err(ServerError::Conflict(format!(
			"{} is used by the volumes {}. Delete them first.",
			source.name,
			volumes.join(", ")
		)));
	}
	sqlx::query("DELETE FROM volume_sources WHERE id = $1")
		.bind(id)
		.execute(&mut *tx)
		.await?;
	tx.commit().await?;
	audit(
		db,
		user,
		"volume_source.delete",
		id,
		&source.name,
		Diff::new(),
	)
	.await;
	Ok(())
}

/// Lets `team` make volumes on the source.
pub async fn grant(db: &PgPool, user: UserId, id: VolumeSourceId, team: TeamId) -> AppResult<()> {
	require(db, user).await?;
	let source = one(db, id).await?;
	sqlx::query(
		"INSERT INTO volume_source_grants (source_id, team_id) VALUES ($1, $2)
		ON CONFLICT DO NOTHING",
	)
	.bind(id)
	.bind(team)
	.execute(db)
	.await?;
	let diff = Diff::new().set("team_id", team.0);
	audit(db, user, "volume_source.grant", id, &source.name, diff).await;
	Ok(())
}

/// Takes the grant back; refused while the team has volumes on the source.
pub async fn revoke(db: &PgPool, user: UserId, id: VolumeSourceId, team: TeamId) -> AppResult<()> {
	require(db, user).await?;
	let source = one(db, id).await?;
	let mut tx = db.begin().await?;
	lock(&mut tx, id).await?;
	let volumes = used_by(&mut *tx, id, Some(team)).await?;
	if !volumes.is_empty() {
		return Err(ServerError::Conflict(format!(
			"The team still has the volumes {} on {}. Delete them first.",
			volumes.join(", "),
			source.name
		)));
	}
	sqlx::query("DELETE FROM volume_source_grants WHERE source_id = $1 AND team_id = $2")
		.bind(id)
		.bind(team)
		.execute(&mut *tx)
		.await?;
	tx.commit().await?;
	let diff = Diff::new().set("team_id", team.0);
	audit(db, user, "volume_source.revoke", id, &source.name, diff).await;
	Ok(())
}

/// Asks the server's agent whether it can read the source's root.
///
/// # Errors
/// What the agent said, or that it is too old to be asked.
pub async fn test(s: &AppState, user: UserId, id: VolumeSourceId) -> AppResult<()> {
	require(&s.db, user).await?;
	let source = one(&s.db, id).await?;
	let server = crate::servers::find(&s.db, source.server_id)
		.await?
		.ok_or(ServerError::ServerNotFound)?;
	let client = s.agents.client(s, &server).await?;
	client.require_volume_sources().await?;
	Ok(client
		.send_json(
			Method::POST,
			"/v1/volume-sources/probe",
			&proto::ProbeSourceRequest { root: source.root },
		)
		.await?)
}
