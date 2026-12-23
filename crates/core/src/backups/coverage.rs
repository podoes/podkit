//! What a team backs up: every database and volume with its schedule, destination and
//! newest backup, for the destinations page. Read only.

use sqlx::PgPool;
use time::OffsetDateTime;

use super::BackupStatus;
use crate::auth::permission::{Action, Resource, authorize, granted};
use crate::error::AppResult;
use crate::ids::{
	ApplicationId, BackupTargetId, DatabaseId, ProjectId, StackId, TeamId, UserId, VolumeId,
};
use crate::volume_backups::DEFAULT_KEEP;

/// Who owns the data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
	/// A data volume no application mounts.
	Volume(VolumeId),
	Database(DatabaseId),
	Application(ApplicationId),
	Stack(StackId),
}

/// The newest backup, whatever became of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LastBackup {
	pub status: BackupStatus,
	pub size_bytes: Option<i64>,
	pub at: OffsetDateTime,
}

/// One database, or one volume of an application or stack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Covered {
	pub project: ProjectId,
	pub owner: Owner,
	/// The database's, application's or stack's name.
	pub name: String,
	/// The mount path of an application volume or the compose name of a stack volume.
	pub volume: Option<String>,
	/// An application volume's id, which is its page's address.
	pub volume_id: Option<VolumeId>,
	pub schedule: Option<String>,
	pub keep: i32,
	pub target: Option<BackupTargetId>,
	pub last: Option<LastBackup>,
	/// A succeeded backup whose destination still exists.
	pub restorable: bool,
}

#[derive(sqlx::FromRow)]
struct Row {
	kind: String,
	project_id: ProjectId,
	owner: i64,
	name: String,
	volume: Option<String>,
	volume_id: Option<VolumeId>,
	schedule: Option<String>,
	keep: i32,
	target: Option<BackupTargetId>,
	last_status: Option<BackupStatus>,
	last_size: Option<i64>,
	last_at: Option<OffsetDateTime>,
	restorable: bool,
}

/// The team's databases (Redis has no backups), application volumes and the stack volumes
/// that have backup settings, by name. Needs `read backup`; a kind the caller may not read is
/// left out.
///
/// # Errors
/// `Forbidden`, or the database failing.
pub async fn list(db: &PgPool, user: UserId, team: TeamId) -> AppResult<Vec<Covered>> {
	authorize(db, user, team, Action::Read, Resource::Backup).await?;
	let perms = granted(db, user, team).await?;
	let can = |resource| perms.can(Action::Read, resource);
	let rows = sqlx::query_as::<_, Row>(
		"SELECT * FROM (
			SELECT 'database' AS kind, d.project_id, d.id AS owner, d.name::TEXT AS name,
				NULL::TEXT AS volume, NULL::BIGINT AS volume_id, d.backup_schedule::TEXT AS schedule, d.backup_keep AS keep,
				d.backup_target_id AS target, l.status AS last_status, l.size_bytes AS last_size,
				l.created_at AS last_at,
				EXISTS (SELECT 1 FROM backups b WHERE b.database_id = d.id
					AND b.status = 'succeeded' AND b.target_id IS NOT NULL) AS restorable
			FROM databases d JOIN projects p ON p.id = d.project_id
			LEFT JOIN LATERAL (SELECT status, size_bytes, created_at FROM backups
				WHERE database_id = d.id ORDER BY id DESC LIMIT 1) l ON TRUE
			WHERE p.team_id = $1 AND $2 AND d.engine <> 'redis'
			UNION ALL
			SELECT CASE WHEN m.id IS NULL THEN 'volume' ELSE 'application' END, e.project_id,
				COALESCE(m.id, v.id), COALESCE(m.name, v.label)::TEXT,
				COALESCE(m.mount_path, v.label)::TEXT, v.id,
				vp.schedule::TEXT, COALESCE(vp.keep, $5), vp.target_id, l.status, l.size_bytes,
				l.created_at,
				EXISTS (SELECT 1 FROM volume_backups b WHERE b.policy_id = vp.id
					AND b.status = 'succeeded' AND b.target_id IS NOT NULL)
			FROM volumes v JOIN environments e ON e.id = v.environment_id
			JOIN projects p ON p.id = e.project_id
			-- The volume is listed once, under the first application that mounts it.
			LEFT JOIN LATERAL (SELECT a.id, a.name, vm.mount_path FROM volume_mounts vm
				JOIN applications a ON a.id = vm.application_id
				WHERE vm.volume_id = v.id ORDER BY a.name, a.id LIMIT 1) m ON TRUE
			LEFT JOIN volume_backup_policies vp ON vp.volume_id = v.id
			LEFT JOIN LATERAL (SELECT status, size_bytes, created_at FROM volume_backups
				WHERE policy_id = vp.id ORDER BY id DESC LIMIT 1) l ON TRUE
			WHERE p.team_id = $1 AND $3 AND v.kind = 'data' AND v.source_id IS NULL
			UNION ALL
			SELECT 'stack', s.project_id, s.id, s.name::TEXT, vp.label::TEXT, NULL::BIGINT,
				vp.schedule::TEXT,
				vp.keep, vp.target_id, l.status, l.size_bytes, l.created_at,
				EXISTS (SELECT 1 FROM volume_backups b WHERE b.policy_id = vp.id
					AND b.status = 'succeeded' AND b.target_id IS NOT NULL)
			FROM volume_backup_policies vp JOIN stacks s ON s.id = vp.stack_id
			JOIN projects p ON p.id = s.project_id
			LEFT JOIN LATERAL (SELECT status, size_bytes, created_at FROM volume_backups
				WHERE policy_id = vp.id ORDER BY id DESC LIMIT 1) l ON TRUE
			WHERE p.team_id = $1 AND $4
		) r ORDER BY r.name, r.volume NULLS FIRST, r.owner",
	)
	.bind(team)
	.bind(can(Resource::Database))
	.bind(can(Resource::Application))
	.bind(can(Resource::Stack))
	.bind(DEFAULT_KEEP)
	.fetch_all(db)
	.await?;
	Ok(rows
		.into_iter()
		.map(|r| Covered {
			project: r.project_id,
			owner: match r.kind.as_str() {
				"database" => Owner::Database(DatabaseId(r.owner)),
				"application" => Owner::Application(ApplicationId(r.owner)),
				"volume" => Owner::Volume(VolumeId(r.owner)),
				_ => Owner::Stack(StackId(r.owner)),
			},
			name: r.name,
			volume: r.volume,
			volume_id: r.volume_id,
			schedule: r.schedule,
			keep: r.keep,
			target: r.target,
			last: r.last_status.zip(r.last_at).map(|(status, at)| LastBackup {
				status,
				size_bytes: r.last_size,
				at,
			}),
			restorable: r.restorable,
		})
		.collect())
}

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::*;
	use crate::tests::{call, db_test, state, user_with_team};

	#[db_test(migrator = "crate::db::MIGRATOR")]
	async fn databases_and_volumes_are_listed_with_their_newest_backup(db: PgPool) {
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
		let server: i64 = sqlx::query_scalar("SELECT id FROM servers WHERE team_id = $1")
			.bind(team)
			.fetch_one(&db)
			.await
			.unwrap();
		for (name, engine) in [("pg", "postgres"), ("kv", "redis")] {
			let (s, body) = call(
				&app,
				"POST",
				&format!("{base}/{project}/databases"),
				Some(&token),
				Some(json!({ "name": name, "engine": engine, "server_id": server })),
			)
			.await;
			assert!(s.is_success(), "{body}");
		}
		let (s, created) = call(
			&app,
			"POST",
			&format!("{base}/{project}/applications"),
			Some(&token),
			Some(json!({ "name": "api", "slug": "api", "server_id": server, "image": "nginx:1.27", "container_port": 80 })),
		)
		.await;
		assert!(s.is_success(), "{created}");
		let application = created["id"].as_i64().unwrap();
		let (s, body) = call(
			&app,
			"POST",
			&format!("{base}/{project}/applications/{application}/volumes"),
			Some(&token),
			Some(json!({ "mount_path": "/data" })),
		)
		.await;
		assert!(s.is_success(), "{body}");
		sqlx::query(
			"INSERT INTO backups (id, database_id, status, size_bytes)
			SELECT n, id, CASE n WHEN 1 THEN 'succeeded' ELSE 'failed' END, 10 * n
			FROM databases, generate_series(1, 2) n WHERE name = 'pg'",
		)
		.execute(&db)
		.await
		.unwrap();

		let user: i64 = sqlx::query_scalar("SELECT user_id FROM team_members WHERE team_id = $1")
			.bind(team)
			.fetch_one(&db)
			.await
			.unwrap();
		let rows = list(&db, UserId(user), TeamId(team)).await.unwrap();
		assert_eq!(
			rows.iter()
				.map(|r| (r.name.as_str(), r.volume.as_deref(), r.keep))
				.collect::<Vec<_>>(),
			[("api", Some("/data"), 7), ("pg", None, 7)]
		);
		assert_eq!(rows[0].last, None);
		let last = rows[1].last.unwrap();
		assert_eq!(
			(last.status, last.size_bytes),
			(BackupStatus::Failed, Some(20))
		);
		// The older success has no destination, so nothing can be restored.
		assert!(!rows[1].restorable);

		let outsider = list(&db, UserId(user + 1), TeamId(team)).await;
		assert!(outsider.is_err());
	}
}
