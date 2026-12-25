//! What the web shell lists around every page: each project of a team with its resources, and
//! whether any of them wants attention. One query, read on page loads only.

use sqlx::PgPool;

use super::overview::ResourceKind;
use crate::auth::permission::{Action, Permissions, Resource};
use crate::ids::{EnvironmentId, ProjectId, TeamId};

/// A resource's state as the shell shows it: only trouble and work in progress get a mark.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NavState {
	/// Running, stopped on purpose, or never deployed.
	#[default]
	Quiet,
	/// Queued, building, deploying or starting.
	Busy,
	/// The last settled deployment or provisioning failed or crashed.
	Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NavResource {
	pub kind: ResourceKind,
	pub id: i64,
	pub environment: EnvironmentId,
	pub environment_name: String,
	pub name: String,
	/// A database's engine (`postgres`, `redis`, ...), for the colour of its tile.
	pub engine: Option<String>,
	pub state: NavState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NavProject {
	pub id: ProjectId,
	pub name: String,
	/// Applications, then databases, models, stacks and volumes; by name within a kind.
	pub resources: Vec<NavResource>,
}

#[derive(sqlx::FromRow)]
struct Row {
	project: ProjectId,
	project_name: String,
	kind: Option<String>,
	id: Option<i64>,
	environment: Option<EnvironmentId>,
	environment_name: Option<String>,
	name: Option<String>,
	engine: Option<String>,
	busy: Option<bool>,
	failed: Option<bool>,
}

/// The team's projects with their resources, sorted by name. `perms` is the caller's set in
/// `team` (from `permission::granted`): without `read project` there is nothing, and a kind the
/// caller may not read is left out.
///
/// # Errors
/// The database rejects the read.
pub async fn sidebar(
	db: &PgPool,
	perms: &Permissions,
	team: TeamId,
) -> Result<Vec<NavProject>, sqlx::Error> {
	let can = |resource| perms.can(Action::Read, resource);
	if !can(Resource::Project) {
		return Ok(Vec::new());
	}
	let rows = sqlx::query_as::<_, Row>(
		"SELECT p.id AS project, p.name AS project_name, r.kind, r.id, r.environment,
			e.name::TEXT AS environment_name, r.name, r.engine,
			r.busy, r.failed
		FROM projects p
		LEFT JOIN (
			SELECT a.project_id, 1 AS rank, 'application' AS kind, a.id, a.environment_id AS environment,
				a.name::TEXT AS name, NULL::TEXT AS engine,
				EXISTS (SELECT 1 FROM deployments d WHERE d.application_id = a.id
					AND d.status IN ('queued', 'building', 'deploying')) AS busy,
				COALESCE((SELECT d.status IN ('failed', 'crashed') FROM deployments d
					WHERE d.application_id = a.id AND d.status NOT IN ('queued', 'building', 'deploying')
					ORDER BY d.id DESC LIMIT 1), FALSE) AS failed
			FROM applications a WHERE $2
			UNION ALL
			SELECT project_id, 2, 'database', id, environment_id, name::TEXT, engine::TEXT,
				status IN ('pending', 'upgrading'), status = 'failed' FROM databases WHERE $3
			UNION ALL
			SELECT project_id, 3, 'model', id, environment_id, name::TEXT, NULL,
				status = 'starting', status = 'failed' FROM models WHERE $4
			UNION ALL
			SELECT project_id, 4, 'stack', id, environment_id, name::TEXT, NULL,
				status = 'deploying', status = 'failed' FROM stacks WHERE $5
			UNION ALL
			SELECT e.project_id, 5, 'volume', v.id, v.environment_id, v.label::TEXT, NULL,
				FALSE, FALSE FROM volumes v JOIN environments e ON e.id = v.environment_id WHERE $6
			UNION ALL
			SELECT e.project_id, 6, 'external', x.id, x.environment_id, x.name::TEXT, x.preset::TEXT,
				FALSE, FALSE FROM external_resources x JOIN environments e ON e.id = x.environment_id
				WHERE $7
			UNION ALL
			SELECT e.project_id, 7, 'bucket', b.id, b.environment_id, b.name::TEXT, NULL,
				b.status = 'pending', b.status = 'failed'
				FROM buckets b JOIN environments e ON e.id = b.environment_id WHERE $8
		) r ON r.project_id = p.id
		LEFT JOIN environments e ON e.id = r.environment
		WHERE p.team_id = $1
		ORDER BY p.name, p.id, r.rank, r.name, r.id",
	)
	.bind(team)
	.bind(can(Resource::Application))
	.bind(can(Resource::Database))
	.bind(can(Resource::Model))
	.bind(can(Resource::Stack))
	.bind(can(Resource::Volume))
	.bind(can(Resource::ExternalResource))
	.bind(can(Resource::Bucket))
	.fetch_all(db)
	.await?;

	let mut projects: Vec<NavProject> = Vec::new();
	for row in rows {
		if projects.last().is_none_or(|p| p.id != row.project) {
			projects.push(NavProject {
				id: row.project,
				name: row.project_name,
				resources: Vec::new(),
			});
		}
		let (Some(kind), Some(id), Some(environment), Some(name), Some(project)) = (
			row.kind.as_deref().and_then(ResourceKind::from_slug),
			row.id,
			row.environment,
			row.name,
			projects.last_mut(),
		) else {
			continue;
		};
		project.resources.push(NavResource {
			kind,
			id,
			environment,
			environment_name: row.environment_name.unwrap_or_default(),
			name,
			engine: row.engine,
			state: if row.busy == Some(true) {
				NavState::Busy
			} else if row.failed == Some(true) {
				NavState::Failed
			} else {
				NavState::Quiet
			},
		});
	}
	Ok(projects)
}

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::*;
	use crate::auth::permission;
	use crate::ids::UserId;
	use crate::tests::{call, db_test, state, user_with_team};

	#[db_test(migrator = "crate::db::MIGRATOR")]
	async fn resources_carry_their_state_and_a_kind_the_role_may_not_read_is_left_out(db: PgPool) {
		let app = crate::routes::routes(state(db.clone())).await.unwrap();
		let (token, team) = user_with_team(&app, "alice").await;
		let base = format!("/api/v1/teams/{team}/projects");
		let (_, project) = call(
			&app,
			"POST",
			&base,
			Some(&token),
			Some(json!({ "name": "web", "slug": "web" })),
		)
		.await;
		let project = project["id"].as_i64().unwrap();
		call(
			&app,
			"POST",
			&base,
			Some(&token),
			Some(json!({ "name": "empty", "slug": "empty" })),
		)
		.await;
		let server: i64 = sqlx::query_scalar("SELECT id FROM servers WHERE team_id = $1")
			.bind(team)
			.fetch_one(&db)
			.await
			.unwrap();
		for name in ["api", "old"] {
			let (s, body) = call(
				&app,
				"POST",
				&format!("{base}/{project}/applications"),
				Some(&token),
				Some(json!({ "name": name, "slug": name, "server_id": server, "image": "nginx:1.27", "container_port": 80 })),
			)
			.await;
			assert!(s.is_success(), "{body}");
			let id = body["id"].as_i64().unwrap();
			let (s, body) = call(
				&app,
				"POST",
				&format!("{base}/{project}/applications/{id}/deployments"),
				Some(&token),
				None,
			)
			.await;
			assert!(s.is_success(), "{body}");
		}
		// `old` crashed; `api` is still queued.
		sqlx::query(
			"UPDATE deployments SET status = 'crashed' WHERE application_id IN
				(SELECT id FROM applications WHERE name = 'old')",
		)
		.execute(&db)
		.await
		.unwrap();

		let user: i64 = sqlx::query_scalar("SELECT user_id FROM team_members WHERE team_id = $1")
			.bind(team)
			.fetch_one(&db)
			.await
			.unwrap();
		let perms = permission::granted(&db, UserId(user), TeamId(team))
			.await
			.unwrap();
		let projects = sidebar(&db, &perms, TeamId(team)).await.unwrap();
		assert_eq!(
			projects.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
			["empty", "web"]
		);
		assert!(projects[0].resources.is_empty());
		assert_eq!(
			projects[1]
				.resources
				.iter()
				.map(|r| (r.name.as_str(), r.state))
				.collect::<Vec<_>>(),
			[("api", NavState::Busy), ("old", NavState::Failed)]
		);

		// Someone outside the team gets nothing.
		let outsider = permission::granted(&db, UserId(user + 1), TeamId(team))
			.await
			.unwrap();
		assert!(
			sidebar(&db, &outsider, TeamId(team))
				.await
				.unwrap()
				.is_empty()
		);
	}
}
