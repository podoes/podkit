//! The only place a team-owned resource is fetched by its own id. Each fn
//! joins up to the owning team, so another team's id behaves exactly like a
//! missing one: the slice's `NotFound`, never `Forbidden`.

use sqlx::PgPool;

use crate::applications::{Application, BuildStrategy, SourceKind};
use crate::backups::BackupTarget;
use crate::databases::{Database, DatabaseStatus, EngineKind};
use crate::environments::Environment;
use crate::error::{AppResult, ServerError};
use crate::ids::{
	ApplicationId, BackupTargetId, DatabaseId, EnvironmentId, GitProviderId, ProjectId, RegistryId,
	ServerId, SshKeyId, TeamId,
};
use crate::projects::Project;
use crate::servers::{Server, ServerStatus};

pub async fn project(db: &PgPool, team: TeamId, id: ProjectId) -> AppResult<Project> {
	sqlx::query_as!(
		Project,
		r#"
			SELECT id AS "id: ProjectId", team_id AS "team_id: TeamId", name, slug
			FROM projects
			WHERE id = $2 AND team_id = $1
		"#,
		team as TeamId,
		id as ProjectId
	)
	.fetch_optional(db)
	.await?
	.ok_or(ServerError::ProjectNotFound)
}

pub async fn environment(
	db: &PgPool,
	team: TeamId,
	project: ProjectId,
	id: EnvironmentId,
) -> AppResult<Environment> {
	sqlx::query_as!(
		Environment,
		r#"
			SELECT e.id AS "id: EnvironmentId", e.project_id AS "project_id: ProjectId",
				e.name, e.slug, e.position, e.created_at
			FROM environments e
			JOIN projects p ON p.id = e.project_id
			WHERE e.id = $3 AND e.project_id = $2 AND p.team_id = $1
		"#,
		team as TeamId,
		project as ProjectId,
		id as EnvironmentId
	)
	.fetch_optional(db)
	.await?
	.ok_or(ServerError::EnvironmentNotFound)
}

pub async fn application(
	db: &PgPool,
	team: TeamId,
	project: ProjectId,
	id: ApplicationId,
) -> AppResult<Application> {
	sqlx::query_as!(
		Application,
		r#"
			SELECT a.id AS "id: ApplicationId", a.project_id AS "project_id: ProjectId", a.environment_id AS "environment_id: EnvironmentId",
				a.server_id AS "server_id: ServerId", a.name, a.slug, a.repo_url, a.git_ref,
				a.source_kind AS "source_kind: SourceKind", a.image, a.registry_auth, a.registry_id AS "registry_id: RegistryId",
				a.deploy_key_id AS "deploy_key_id: SshKeyId", a.git_token, a.build_strategy AS "build_strategy: BuildStrategy",
				a.dockerfile_path, a.container_port, a.webhook_secret, a.memory_limit_mb,
				a.cpu_limit, a.git_provider_id AS "git_provider_id: GitProviderId", a.git_repo, a.git_hook_id
			FROM applications a
			JOIN projects p ON p.id = a.project_id
			WHERE a.id = $3 AND a.project_id = $2 AND p.team_id = $1
		"#,
		team as TeamId,
		project as ProjectId,
		id as ApplicationId
	)
	.fetch_optional(db)
	.await?
	.ok_or(ServerError::ApplicationNotFound)
}

/// A scheduled task of the team's project.
pub async fn cron_task(
	db: &PgPool,
	team: TeamId,
	project: ProjectId,
	id: crate::ids::CronTaskId,
) -> AppResult<crate::cron::CronTask> {
	sqlx::query_as(concat!(
		"SELECT ",
		crate::cron::task_cols!(),
		" FROM cron_tasks
		WHERE id = $3 AND project_id = $2
			AND EXISTS (SELECT 1 FROM projects WHERE id = $2 AND team_id = $1)"
	))
	.bind(team)
	.bind(project)
	.bind(id)
	.fetch_optional(db)
	.await?
	.ok_or(ServerError::CronNotFound("task"))
}

pub async fn git_provider(
	db: &PgPool,
	team: TeamId,
	id: GitProviderId,
) -> AppResult<crate::git_providers::GitProvider> {
	crate::git_providers::find(db, team, id)
		.await?
		.ok_or(ServerError::GitProviderNotFound)
}

pub async fn ssh_key(
	db: &PgPool,
	team: TeamId,
	id: SshKeyId,
) -> AppResult<crate::ssh_keys::SshKey> {
	crate::ssh_keys::find(db, team, id)
		.await?
		.ok_or(ServerError::SshKeyNotFound)
}

pub async fn server(db: &PgPool, team: TeamId, id: ServerId) -> AppResult<Server> {
	sqlx::query_as!(
		Server,
		r#"
			SELECT id AS "id: ServerId", team_id AS "team_id: TeamId", name, hostname, ssh_port,
				ssh_user, ssh_key_id AS "ssh_key_id: SshKeyId", podman_socket_path, is_local,
				status AS "status: ServerStatus", host_key, agent_socket_path, agent_version,
				arch, status_message, ingress_proxy,
				hardware AS "hardware?: sqlx::types::Json<proto::Hardware>", hardware_at
			FROM servers
			WHERE id = $2 AND team_id = $1
		"#,
		team as TeamId,
		id as ServerId
	)
	.fetch_optional(db)
	.await?
	.ok_or(ServerError::ServerNotFound)
}

/// A server the team may place new resources on: its own, or one lent to it with a grant.
/// For the server's own settings, shell and network use [`server`], which only takes the owner.
pub async fn placeable_server(db: &PgPool, team: TeamId, id: ServerId) -> AppResult<Server> {
	sqlx::query_as::<_, Server>(
		"SELECT id, team_id, name, hostname, ssh_port, ssh_user, ssh_key_id,
			podman_socket_path, is_local, status, host_key, agent_socket_path, agent_version, arch,
			status_message, ingress_proxy, hardware, hardware_at FROM servers
		WHERE id = $2 AND (team_id = $1
			OR EXISTS (SELECT 1 FROM server_grants g WHERE g.server_id = servers.id AND g.team_id = $1))",
	)
	.bind(team)
	.bind(id)
	.fetch_optional(db)
	.await?
	.ok_or(ServerError::ServerNotFound)
}

/// The server one of the team's resources runs on: as [`placeable_server`], and also a server
/// whose grant was revoked while the team still has something on it, so it can still run,
/// stop and delete that.
pub async fn resource_server(db: &PgPool, team: TeamId, id: ServerId) -> AppResult<Server> {
	sqlx::query_as::<_, Server>(
		"SELECT id, team_id, name, hostname, ssh_port, ssh_user, ssh_key_id,
			podman_socket_path, is_local, status, host_key, agent_socket_path, agent_version, arch,
			status_message, ingress_proxy, hardware, hardware_at FROM servers
		WHERE id = $2 AND (team_id = $1
			OR EXISTS (SELECT 1 FROM server_grants g WHERE g.server_id = servers.id AND g.team_id = $1)
			OR EXISTS (SELECT 1 FROM applications a JOIN projects p ON p.id = a.project_id
				WHERE a.server_id = servers.id AND p.team_id = $1)
			OR EXISTS (SELECT 1 FROM databases d JOIN projects p ON p.id = d.project_id
				WHERE d.server_id = servers.id AND p.team_id = $1)
			OR EXISTS (SELECT 1 FROM models m JOIN projects p ON p.id = m.project_id
				WHERE m.server_id = servers.id AND p.team_id = $1)
			OR EXISTS (SELECT 1 FROM stacks k JOIN projects p ON p.id = k.project_id
				WHERE k.server_id = servers.id AND p.team_id = $1)
			OR EXISTS (SELECT 1 FROM volumes v JOIN environments e ON e.id = v.environment_id
				JOIN projects p ON p.id = e.project_id
				WHERE v.server_id = servers.id AND p.team_id = $1))",
	)
	.bind(team)
	.bind(id)
	.fetch_optional(db)
	.await?
	.ok_or(ServerError::ServerNotFound)
}

pub async fn database(
	db: &PgPool,
	team: TeamId,
	project: ProjectId,
	id: DatabaseId,
) -> AppResult<Database> {
	sqlx::query_as!(
		Database,
		r#"
			SELECT d.id AS "id: DatabaseId", d.project_id AS "project_id: ProjectId", d.environment_id AS "environment_id: EnvironmentId",
				d.server_id AS "server_id: ServerId", d.name, d.engine AS "engine: EngineKind",
				d.version, d.credentials, d.public_port, d.memory_limit_mb, d.cpu_limit,
				d.status AS "status: DatabaseStatus", d.status_message, d.container_id,
				d.backup_target_id AS "backup_target_id: BackupTargetId", d.backup_schedule,
				d.backup_keep, d.backup_next_run_at, d.pitr_enabled, d.pitr_base_schedule,
				d.pitr_archived_until
			FROM databases d
			JOIN projects p ON p.id = d.project_id
			WHERE d.id = $3 AND d.project_id = $2 AND p.team_id = $1
		"#,
		team as TeamId,
		project as ProjectId,
		id as DatabaseId
	)
	.fetch_optional(db)
	.await?
	.ok_or(ServerError::DatabaseNotFound)
}

pub async fn backup_target(
	db: &PgPool,
	team: TeamId,
	id: BackupTargetId,
) -> AppResult<BackupTarget> {
	sqlx::query_as!(
		BackupTarget,
		r#"
			SELECT id AS "id: BackupTargetId", team_id AS "team_id: TeamId", name, endpoint,
				region, bucket, path_style, prefix, access_key_id, secret_access_key, created_at
			FROM backup_targets
			WHERE id = $2 AND team_id = $1
		"#,
		team as TeamId,
		id as BackupTargetId
	)
	.fetch_optional(db)
	.await?
	.ok_or(ServerError::BackupTargetNotFound)
}

pub async fn registry(
	db: &PgPool,
	team: TeamId,
	id: RegistryId,
) -> AppResult<crate::registries::Registry> {
	sqlx::query_as!(
		crate::registries::Registry,
		r#"
			SELECT id AS "id: RegistryId", name, url,
				username, password, created_at
			FROM registries
			WHERE id = $2 AND team_id = $1
		"#,
		team as TeamId,
		id as RegistryId
	)
	.fetch_optional(db)
	.await?
	.ok_or(ServerError::RegistryNotFound)
}

pub async fn model(
	db: &PgPool,
	team: TeamId,
	project: ProjectId,
	id: crate::ids::ModelId,
) -> AppResult<crate::models::Model> {
	crate::models::find_scoped(db, team, project, id)
		.await?
		.ok_or(ServerError::ModelNotFound)
}

pub async fn stack(
	db: &PgPool,
	team: TeamId,
	project: ProjectId,
	id: crate::ids::StackId,
) -> AppResult<crate::stacks::Stack> {
	crate::stacks::find_scoped(db, team, project, id)
		.await?
		.ok_or(ServerError::StackNotFound)
}
