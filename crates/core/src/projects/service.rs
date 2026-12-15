//! Project use cases shared by the JSON API and the web UI: authorize, then
//! scope, then validate, then touch the database.

use sqlx::PgPool;

use super::Project;
use crate::audit::{self, Diff, Target};
use crate::auth::permission::{Action, Resource, authorize};
use crate::error::{AppResult, ServerError};
use crate::ids::{ProjectId, TeamId, UserId};
use crate::networks;
use crate::scope;
use crate::state::AppState;
use crate::validate;

/// Constraint violated when a team reuses a project slug.
const SLUG_UNIQUE: &str = "projects_team_id_slug_key";

const MAX_NAME_LEN: usize = 60;

/// A project of the team's list.
#[derive(Debug, Clone)]
pub struct ProjectSummary {
	pub project: Project,
}

/// One project. The resources it holds are `overview::environment_view`.
#[derive(Debug, Clone)]
pub struct ProjectDetail {
	pub project: Project,
}

/// A project name trimmed, 1 to 60 characters.
pub(super) fn validate_name(name: &str) -> AppResult<String> {
	let name = name.trim();
	if name.is_empty() || name.chars().count() > MAX_NAME_LEN {
		return Err(ServerError::Validation(format!(
			"Name must be 1 to {MAX_NAME_LEN} characters."
		)));
	}
	Ok(name.to_owned())
}

/// Creates a project; the caller must hold `create project` on the team.
pub async fn create(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	name: &str,
	slug: &str,
) -> AppResult<Project> {
	authorize(db, user, team, Action::Create, Resource::Project).await?;

	let name = validate_name(name)?;
	if !validate::slug(slug) {
		return Err(ServerError::Validation(
			"Slug must be 1 to 60 lowercase letters, digits or hyphens, and not start or end with a hyphen."
				.to_owned(),
		));
	}

	let mut tx = db.begin().await?;
	crate::teams::hold(&mut tx, team).await?;
	let project = super::insert(&mut *tx, team, &name, slug)
		.await
		.map_err(|e| {
			if crate::db::is_unique_violation(&e, SLUG_UNIQUE) {
				ServerError::Conflict("A project with that slug already exists.".to_owned())
			} else {
				e.into()
			}
		})?;
	tx.commit().await?;
	audit::log(
		db,
		user,
		team,
		"project.create",
		Target::new("project", project.id)
			.named(&project.slug)
			.in_project(project.id),
		Diff::new().set("name", name).set("slug", slug),
	)
	.await;
	Ok(project)
}

/// Lists a team's projects; needs `read project`.
pub async fn list(db: &PgPool, user: UserId, team: TeamId) -> AppResult<Vec<ProjectSummary>> {
	authorize(db, user, team, Action::Read, Resource::Project).await?;
	Ok(super::list_by_team(db, team).await?)
}

/// One project; needs `read project`. A project of another team is
/// `ProjectNotFound`.
pub async fn find(db: &PgPool, user: UserId, team: TeamId, id: ProjectId) -> AppResult<Project> {
	authorize(db, user, team, Action::Read, Resource::Project).await?;
	scope::project(db, team, id).await
}

/// One project; needs `read project`. A project of another team is `ProjectNotFound`.
pub async fn get(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	id: ProjectId,
) -> AppResult<ProjectDetail> {
	let project = find(db, user, team, id).await?;
	Ok(ProjectDetail { project })
}

/// Deletes a project; needs `delete project`. Returns the deleted project. Refused with a 409
/// while the project holds resources: their containers would outlive it. Once it is gone, the
/// Podman networks of its environments are removed from the servers in the background
/// ([`crate::networks::cleanup`]).
///
/// The project row is locked before anything is read, so a create under it (which takes a share
/// lock on that row at its foreign key) either finishes first and is counted, which refuses the
/// delete, or comes after and finds no project (404, see [`crate::error::vanished_parent`]).
/// Without the lock a create between the check and the delete would be removed with the project.
pub async fn remove(
	state: &AppState,
	user: UserId,
	team: TeamId,
	id: ProjectId,
) -> AppResult<Project> {
	let db = &state.db;
	authorize(db, user, team, Action::Delete, Resource::Project).await?;
	let project = scope::project(db, team, id).await?;
	let mut tx = db.begin().await?;
	super::lock(&mut tx, team, project.id).await?;
	let resources = super::resources(&mut *tx, project.id).await?;
	if !resources.is_empty() {
		return Err(ServerError::Conflict(format!(
			"The {} project still has resources; delete them first: {}.",
			project.name,
			crate::environments::service::list_resources(&resources)
		)));
	}
	// The `networks` rows go with the environments, so the servers are read first.
	let environments: Vec<_> = crate::environments::list_by_project(&mut *tx, project.id)
		.await?
		.into_iter()
		.map(|e| e.id)
		.collect();
	let servers = networks::cleanup::servers_of_environments(&mut tx, &environments).await?;
	super::delete(&mut *tx, team, project.id).await?;
	tx.commit().await?;
	networks::cleanup::kick(state, servers);
	audit::log(
		db,
		user,
		team,
		"project.delete",
		Target::new("project", project.id).named(&project.slug),
		Diff::new().set("name", project.name.clone()),
	)
	.await;
	Ok(project)
}
