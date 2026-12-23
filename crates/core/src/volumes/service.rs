//! Volume use cases shared by the JSON API and the web UI: authorize, then
//! scope, then validate, then touch the database or the agent.

use axum::http::Method;
use sqlx::PgPool;

use super::{MOUNT_PATH_CONSTRAINT, Volume};
use crate::audit::{self, Diff, Target};
use crate::auth::permission::{Action, Resource, authorize};
use crate::db::is_unique_violation;
use crate::error::{AppResult, ServerError};
use crate::ids::{ApplicationId, ProjectId, ServerId, TeamId, UserId, VolumeId};
use crate::state::AppState;
use crate::{scope, validate};

/// Adds a volume to an application; needs `create volume`. It is only
/// mounted from the next deploy on.
pub async fn create(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
	mount_path: &str,
) -> AppResult<Volume> {
	authorize(db, user, team, Action::Create, Resource::Volume).await?;
	let app = scope::application(db, team, project, app).await?;
	if crate::failover::is_auto(db, app.id).await? {
		return Err(ServerError::Validation(
			"This application is set to fail over to another server, which a volume prevents: its data stays on one server. Turn failover off first."
				.to_string(),
		));
	}

	let scaled = crate::replicas::config(db, app.id)
		.await?
		.is_some_and(|c| c.is_scaled());
	crate::canary::check_volumes(db, app.id, 1, scaled).await?;

	if !validate::abs_path(mount_path) {
		return Err(ServerError::Validation(
			"mount_path must be an absolute path other than /".to_string(),
		));
	}
	let volume = super::insert(db, app.id, mount_path).await.map_err(|e| {
		if is_unique_violation(&e, MOUNT_PATH_CONSTRAINT) {
			ServerError::Conflict("a volume is already mounted at that path".to_string())
		} else {
			e.into()
		}
	})?;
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
) -> AppResult<Vec<Volume>> {
	authorize(db, user, team, Action::Read, Resource::Volume).await?;
	let app = scope::application(db, team, project, app).await?;
	Ok(super::list(db, app.id).await?)
}

/// An application volume on one server, with what mounts it.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct ServerVolume {
	pub name: String,
	pub mount_path: String,
	pub application_id: i64,
	pub application_name: String,
	pub project_id: i64,
	pub project_name: String,
}

/// The volumes of the team's applications that run on `server`; needs `read volume`. A server
/// lent to other teams also holds their volumes, which this never lists.
pub async fn on_server(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	server: ServerId,
) -> AppResult<Vec<ServerVolume>> {
	authorize(db, user, team, Action::Read, Resource::Volume).await?;
	Ok(sqlx::query_as(
		"SELECT v.name, v.mount_path, a.id AS application_id, a.name AS application_name, \
			 p.id AS project_id, p.name AS project_name \
		 FROM volumes v \
		 JOIN applications a ON a.id = v.application_id \
		 JOIN projects p ON p.id = a.project_id \
		 WHERE p.team_id = $1 AND a.server_id = $2 \
		 ORDER BY p.name, a.name, v.mount_path",
	)
	.bind(team.0)
	.bind(server.0)
	.fetch_all(db)
	.await?)
}

/// Removes the volume and its data from the server, then its row. A volume
/// still mounted by a running container is refused: stop the application
/// first. Needs `delete volume`.
pub async fn remove(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
	id: VolumeId,
) -> AppResult<VolumeId> {
	authorize(&s.db, user, team, Action::Delete, Resource::Volume).await?;
	let app = scope::application(&s.db, team, project, app).await?;
	let volume = super::find(&s.db, app.id, id)
		.await?
		.ok_or(ServerError::VolumeNotFound)?;

	let server = scope::resource_server(&s.db, team, app.server_id).await?;
	s.agents
		.client(s, &server)
		.await?
		.send(Method::DELETE, &format!("/v1/volumes/{}", volume.name))
		.await
		.map_err(|e| match e {
			ServerError::Conflict(_) => {
				ServerError::Conflict("volume is in use; stop the application first".to_string())
			}
			e => e,
		})?;

	super::delete(&s.db, app.id, volume.id).await?;
	audit::log(
		&s.db,
		user,
		team,
		"volume.delete",
		Target::new("volume", volume.id).in_project(project),
		Diff::new().set("application_id", app.id.0),
	)
	.await;
	Ok(volume.id)
}
