//! The places the team chose for canvas nodes: one per node, shared by everyone, the last
//! write wins. A place is relative to the node's environment frame, so it is the same whether
//! the canvas shows one environment or all of them.

use std::collections::HashMap;

use sqlx::PgConnection;

use super::layout::{MAX_PLACE, MIN_PLACE_X, MIN_PLACE_Y, SNAP};
use super::{Node, NodeKey};
use crate::auth::permission::{Action, Resource, authorize};
use crate::error::{AppResult, ServerError};
use crate::ids::{EnvironmentId, ProjectId, TeamId, UserId};
use crate::projects::overview::ResourceKind;
use crate::scope;
use crate::state::AppState;

/// The table a kind of node is a row of. A new kind needs the delete trigger on its table.
pub(super) const fn table(kind: ResourceKind) -> &'static str {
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

/// The row of a node's table that is in project `$5`, as `(id, environment_id)`, held until
/// the place is stored.
fn row(kind: ResourceKind) -> String {
	let table = table(kind);
	match kind {
		ResourceKind::Application
		| ResourceKind::Database
		| ResourceKind::Model
		| ResourceKind::Stack => format!(
			"SELECT $1, id, environment_id, $3, $4 FROM {table}
			WHERE id = $2 AND project_id = $5 FOR SHARE"
		),
		ResourceKind::Volume | ResourceKind::External | ResourceKind::Bucket => format!(
			"SELECT $1, v.id, v.environment_id, $3, $4 FROM {table} v
			JOIN environments e ON e.id = v.environment_id
			WHERE v.id = $2 AND e.project_id = $5 FOR SHARE OF v"
		),
		// The domain node of a public storage bucket goes by the bucket's id.
		ResourceKind::Domain => format!(
			"SELECT $1, n.id, n.environment_id, $3, $4 FROM (
				SELECT d.id, a.environment_id, a.project_id FROM {table} d
					JOIN applications a ON a.id = d.application_id
				UNION ALL
				SELECT b.id, b.environment_id, e.project_id FROM buckets b
					JOIN environments e ON e.id = b.environment_id WHERE b.domain IS NOT NULL
			) n WHERE n.id = $2 AND n.project_id = $5"
		),
	}
}

/// A place a client asked for, pulled inside the frame and onto the grid.
#[must_use]
pub fn snap(x: i32, y: i32) -> (i32, i32) {
	let on_grid = |v: i32, min: i32| (v.clamp(min, MAX_PLACE) + SNAP / 2) / SNAP * SNAP;
	(on_grid(x, MIN_PLACE_X), on_grid(y, MIN_PLACE_Y))
}

/// The saved places of `nodes`. One saved in another environment than the node is now in does
/// not count.
pub(super) async fn load(
	s: &AppState,
	project: ProjectId,
	nodes: &[Node],
) -> Result<HashMap<NodeKey, (i32, i32)>, sqlx::Error> {
	let rows: Vec<(String, i64, EnvironmentId, i32, i32)> = sqlx::query_as(
		"SELECT p.node_kind, p.node_id, p.environment_id, p.x, p.y FROM canvas_positions p
		JOIN environments e ON e.id = p.environment_id WHERE e.project_id = $1",
	)
	.bind(project)
	.fetch_all(&s.db)
	.await?;
	Ok(rows
		.into_iter()
		.filter_map(|(kind, id, env, x, y)| {
			let kind = ResourceKind::from_slug(&kind)?;
			let key = NodeKey::new(kind, id);
			nodes
				.iter()
				.any(|n| n.key == key && n.environment == env)
				.then_some((key, (x, y)))
		})
		.collect())
}

/// Places a node of the project; needs `update project`. Returns the place as stored.
///
/// # Errors
/// `Forbidden`, `ProjectNotFound`, `NotFound` when the project has no such node, or the
/// database failing.
pub async fn save(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	node: NodeKey,
	x: i32,
	y: i32,
) -> AppResult<(i32, i32)> {
	authorize(&s.db, user, team, Action::Update, Resource::Project).await?;
	let project = scope::project(&s.db, team, project).await?;
	let (x, y) = snap(x, y);
	// One statement, holding the node's row: it cannot be deleted in between and leave a
	// place behind.
	let saved = sqlx::query(sqlx::AssertSqlSafe(format!(
		"INSERT INTO canvas_positions (node_kind, node_id, environment_id, x, y)
		{}
		ON CONFLICT (node_kind, node_id) DO UPDATE
		SET environment_id = EXCLUDED.environment_id, x = EXCLUDED.x, y = EXCLUDED.y,
			updated_at = now()",
		row(node.kind)
	)))
	.bind(node.kind.slug())
	.bind(node.id)
	.bind(x)
	.bind(y)
	.bind(project.id)
	.execute(&s.db)
	.await?;
	if saved.rows_affected() == 0 {
		return Err(ServerError::NotFound);
	}
	Ok((x, y))
}

/// Forgets the saved places of one environment of the project, or of all of them; needs
/// `update project`.
///
/// # Errors
/// `Forbidden`, `ProjectNotFound`, or the database failing.
pub async fn tidy(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	environment: Option<EnvironmentId>,
) -> AppResult<()> {
	authorize(&s.db, user, team, Action::Update, Resource::Project).await?;
	let project = scope::project(&s.db, team, project).await?;
	sqlx::query(
		"DELETE FROM canvas_positions WHERE environment_id IN
		(SELECT id FROM environments WHERE project_id = $1 AND ($2::BIGINT IS NULL OR id = $2))",
	)
	.bind(project.id)
	.bind(environment)
	.execute(&s.db)
	.await?;
	Ok(())
}

/// Gives `to`, a copy of the node `from` in the environment `into`, the same place.
pub(crate) async fn copy(
	conn: &mut PgConnection,
	into: EnvironmentId,
	kind: ResourceKind,
	from: i64,
	to: i64,
) -> Result<(), sqlx::Error> {
	sqlx::query(
		"INSERT INTO canvas_positions (node_kind, node_id, environment_id, x, y)
		SELECT node_kind, $3, $4, x, y FROM canvas_positions WHERE node_kind = $1 AND node_id = $2",
	)
	.bind(kind.slug())
	.bind(from)
	.bind(to)
	.bind(into)
	.execute(conn)
	.await?;
	Ok(())
}
