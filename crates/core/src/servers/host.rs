//! Everything on a server's host, podkit's or not: its containers, and the images and volumes
//! nothing uses.
//!
//! This reaches what no team made with podkit, so it is stricter than the rest of a server's
//! pages: the team must own the server (a lent one is not found), hold the `host_container`
//! permission, and for the `local` server, which is the same machine for every team, be acting
//! as the instance administrator in a session. The agent decides what is podkit's and refuses
//! to show the inside of it or act on it.

use std::collections::{HashMap, HashSet};

use futures_util::stream::BoxStream;
use proto::host::{
	FEATURE_HOST_CONTAINERS, HostAction, HostContainer, HostInspect, HostSecrets, PruneRequest,
	Pruned, Reclaimable, ReclaimableRequest, is_full_id,
};
use reqwest::Method;
use serde::Serialize;
use sqlx::PgPool;

use super::Server;
use crate::agents::AgentClient;
use crate::agents::FleetError;
use crate::audit::{self, Diff, Target};
use crate::auth::permission::{self, Action, Resource, authorize};
use crate::auth::tokens::Scope;
use crate::error::{AppResult, ServerError};
use crate::ids::{ServerId, TeamId};
use crate::quotas::service::is_instance_admin;
use crate::scope;
use crate::state::AppState;
use crate::terminal::service::Caller;

/// The most log lines one read starts with.
const MAX_TAIL: u32 = 5000;

/// podkit's own services, the same for every team: their names and images say nothing about one.
const PLATFORM: [&str; 7] = [
	proto::TRAEFIK_CONTAINER,
	proto::PODGATE_CONTAINER,
	"podkit-podgate-provider",
	"podkit-ingress-refresh",
	"podkit-cloudflared",
	"podkit-forwarder",
	"podkit-gateway",
];

/// What stands for the name of a podkit container that is not the viewer's team's.
pub const HIDDEN_NAME: &str = "podkit container";

/// The resource a podkit container runs, with its names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Owner {
	/// `application`, `database`, `model` or `stack`.
	pub kind: String,
	pub id: i64,
	pub name: String,
	pub project_id: i64,
	pub project_name: String,
	pub team_id: i64,
	pub team_name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct ContainerView {
	pub id: String,
	/// [`HIDDEN_NAME`] for another team's.
	pub name: String,
	/// Empty for another team's.
	pub image: String,
	pub state: proto::ContainerState,
	pub ports: Vec<String>,
	/// Unix time it was created.
	pub created: i64,
	pub cpu_percent: Option<f64>,
	pub mem_used: Option<u64>,
	/// podkit's: read-only here.
	pub managed: bool,
	pub owner: Option<Owner>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "ServersHostListing"))]
pub struct Listing {
	/// Whose Podman the agent reads.
	pub user: Option<String>,
	pub rootless: Option<bool>,
	pub containers: Vec<ContainerView>,
}

/// The server, when `caller` may do `action` to its host.
///
/// # Errors
/// `NotFound` outside the team, `Forbidden` without the permission or, on the `local` server,
/// without being the instance administrator in a session; `ServerNotFound` for a server the
/// team does not own.
pub async fn access(
	db: &PgPool,
	caller: &Caller,
	team: TeamId,
	id: ServerId,
	action: Action,
) -> AppResult<Server> {
	if caller
		.grant
		.as_ref()
		.is_some_and(|g| g.team != team || g.is_limited())
	{
		return Err(ServerError::NotFound);
	}
	authorize(db, caller.user, team, action, Resource::HostContainer).await?;
	let server = scope::server(db, team, id).await?;
	if server.is_local && (caller.grant.is_some() || !is_instance_admin(db, caller.user).await?) {
		return Err(ServerError::Forbidden);
	}
	Ok(server)
}

async fn client(s: &AppState, server: &Server) -> AppResult<AgentClient> {
	let client = s.agents.client(s, server).await?;
	let health = client.health().await?;
	if health.features.iter().any(|f| f == FEATURE_HOST_CONTAINERS) {
		return Ok(client);
	}
	Err(ServerError::Conflict(format!(
		"the agent on server {} (version {}) is too old to show its containers: update podkit-agent",
		server.name, health.version
	)))
}

fn full_id(id: &str) -> AppResult<()> {
	if is_full_id(id) {
		Ok(())
	} else {
		Err(ServerError::Validation(
			"A container is named by its full 64-digit id.".to_owned(),
		))
	}
}

/// The resources the containers run, by `(kind, id)`.
async fn owners(
	db: &PgPool,
	containers: &[HostContainer],
) -> Result<HashMap<(String, i64), Owner>, sqlx::Error> {
	let (kinds, ids): (Vec<&str>, Vec<i64>) = containers
		.iter()
		.filter_map(|c| c.managed.as_ref()?.resource.as_ref())
		.map(|r| (r.kind.as_str(), r.id))
		.unzip();
	let rows: Vec<(String, i64, String, i64, String, i64, String)> = sqlx::query_as(
		"SELECT r.kind, r.id, r.name, p.id, p.name, t.id, t.name FROM project_resources r
		JOIN projects p ON p.id = r.project_id JOIN teams t ON t.id = p.team_id
		WHERE (r.kind, r.id) IN (SELECT * FROM UNNEST($1::text[], $2::bigint[]))",
	)
	.bind(kinds)
	.bind(ids)
	.fetch_all(db)
	.await?;
	Ok(rows
		.into_iter()
		.map(
			|(kind, id, name, project_id, project_name, team_id, team_name)| {
				(
					(kind.clone(), id),
					Owner {
						kind,
						id,
						name,
						project_id,
						project_name,
						team_id,
						team_name,
					},
				)
			},
		)
		.collect())
}

/// One container as `team` may see it: a podkit container that is not the team's keeps its
/// figures and loses every name, unless the viewer is the instance administrator.
fn view(c: HostContainer, owner: Option<Owner>, team: TeamId, admin: bool) -> ContainerView {
	let managed = c.managed.is_some();
	let named = !managed
		|| admin
		|| owner.as_ref().is_some_and(|o| o.team_id == team.0)
		|| PLATFORM.contains(&c.name.as_str());
	ContainerView {
		id: c.id,
		name: if named {
			c.name
		} else {
			HIDDEN_NAME.to_owned()
		},
		image: if named { c.image } else { String::new() },
		state: c.state,
		ports: c.ports,
		created: c.created,
		cpu_percent: c.cpu_percent,
		mem_used: c.mem_used,
		managed,
		owner: owner.filter(|_| named),
	}
}

/// Every container on the server's host.
///
/// # Errors
/// See [`access`]; `Conflict` for an agent that cannot.
pub async fn list(s: &AppState, caller: &Caller, team: TeamId, id: ServerId) -> AppResult<Listing> {
	let server = access(&s.db, caller, team, id, Action::Read).await?;
	let host: proto::host::HostContainers = client(s, &server)
		.await?
		.json(Method::GET, "/v1/host/containers", None::<&()>)
		.await?;
	let owners = owners(&s.db, &host.containers).await?;
	let admin = is_instance_admin(&s.db, caller.user).await?;
	Ok(Listing {
		user: host.user,
		rootless: host.rootless,
		containers: host
			.containers
			.into_iter()
			.map(|c| {
				let owner = c
					.managed
					.as_ref()
					.and_then(|m| m.resource.as_ref())
					.and_then(|r| owners.get(&(r.kind.clone(), r.id)).cloned());
				view(c, owner, team, admin)
			})
			.collect(),
	})
}

/// Whether `caller` may see environment values: the permission that reveals variables and, for a
/// token, `read:sensitive`.
///
/// # Errors
/// Database failures only.
pub async fn may_reveal(db: &PgPool, caller: &Caller, team: TeamId) -> AppResult<bool> {
	Ok(caller
		.grant
		.as_ref()
		.is_none_or(|g| g.allows(Scope::ReadSensitive))
		&& permission::granted(db, caller.user, team)
			.await?
			.can(Action::Read, Resource::EnvVar))
}

/// One container podkit did not make. With `reveal`, its environment values, command line,
/// labels and healthcheck; without, only the variable and label names, since any of the rest can
/// carry a credential.
///
/// # Errors
/// See [`access`]; `Forbidden` or `MissingScope` for `reveal` without the right to; `Conflict`
/// for a podkit container.
pub async fn inspect(
	s: &AppState,
	caller: &Caller,
	team: TeamId,
	id: ServerId,
	container: &str,
	reveal: bool,
) -> AppResult<HostInspect> {
	let server = access(&s.db, caller, team, id, Action::Read).await?;
	full_id(container)?;
	if reveal {
		if let Some(grant) = &caller.grant
			&& !grant.allows(Scope::ReadSensitive)
		{
			return Err(ServerError::MissingScope(Scope::ReadSensitive.as_str()));
		}
		authorize(&s.db, caller.user, team, Action::Read, Resource::EnvVar).await?;
	}
	let mut found: HostInspect = client(s, &server)
		.await?
		.json(
			Method::GET,
			&format!("/v1/host/containers/{container}?reveal={reveal}"),
			None::<&()>,
		)
		.await?;
	if reveal {
		audit::log(
			&s.db,
			caller.user,
			team,
			"server.container.reveal",
			Target::new("server", server.id).named(&server.name),
			Diff::new().set("container", found.name.clone()),
		)
		.await;
	} else {
		found.secrets = None::<HostSecrets>;
	}
	Ok(found)
}

/// The log of a container podkit did not make.
///
/// # Errors
/// See [`access`]; `Conflict` for a podkit container.
pub async fn logs(
	s: &AppState,
	caller: &Caller,
	team: TeamId,
	id: ServerId,
	container: &str,
	tail: u32,
	follow: bool,
) -> AppResult<BoxStream<'static, Result<proto::Event, FleetError>>> {
	let server = access(&s.db, caller, team, id, Action::Read).await?;
	full_id(container)?;
	let tail = tail.min(MAX_TAIL);
	Ok(client(s, &server)
		.await?
		.stream(
			Method::GET,
			&format!("/v1/host/containers/{container}/logs?tail={tail}&follow={follow}"),
			None::<&()>,
		)
		.await?)
}

/// Starts, stops, restarts or removes a container podkit did not make. Removing needs `delete`,
/// the rest `update`.
///
/// # Errors
/// See [`access`]; `Conflict` for a podkit container, `Validation` for one that is gone.
pub async fn act(
	s: &AppState,
	caller: &Caller,
	team: TeamId,
	id: ServerId,
	container: &str,
	action: HostAction,
) -> AppResult<()> {
	let needed = if action == HostAction::Remove {
		Action::Delete
	} else {
		Action::Update
	};
	let server = access(&s.db, caller, team, id, needed).await?;
	full_id(container)?;
	let client = client(s, &server).await?;
	// For the audit row: a removed container has no name to ask for afterwards.
	let found: HostInspect = client
		.json(
			Method::GET,
			&format!("/v1/host/containers/{container}"),
			None::<&()>,
		)
		.await?;
	client
		.send(
			Method::POST,
			&format!("/v1/host/containers/{container}/{}", action.as_str()),
		)
		.await?;
	audit::log(
		&s.db,
		caller.user,
		team,
		&format!("server.container.{}", action.as_str()),
		Target::new("server", server.id).named(&server.name),
		Diff::new()
			.set("container", found.name)
			.set("id", found.id)
			.set("image", found.image),
	)
	.await;
	Ok(())
}

/// The images a later deploy may run on this host as they are: what the deployments (a rollback
/// reuses one), applications and stack services name. The list goes to the server's agent, so it
/// holds only the resources placed on the host and those of the teams that own or borrow a row of
/// it, whose pools, failover and moves can bring a resource here without pulling again.
async fn kept_images(db: &PgPool, id: ServerId) -> Result<Vec<String>, sqlx::Error> {
	let hosts: Vec<i64> = super::host_ids(db, id)
		.await?
		.into_iter()
		.map(|h| h.0)
		.collect();
	sqlx::query_scalar(
		"WITH teams_here AS (
			SELECT team_id FROM servers WHERE id = ANY($1)
			UNION SELECT team_id FROM server_grants WHERE server_id = ANY($1)
		), apps AS (
			SELECT a.id, a.image FROM applications a JOIN projects p ON p.id = a.project_id
			WHERE a.server_id = ANY($1) OR p.team_id IN (SELECT team_id FROM teams_here)
		), services AS (
			SELECT s.image FROM stack_services s JOIN stacks k ON k.id = s.stack_id
			JOIN projects p ON p.id = k.project_id
			WHERE k.server_id = ANY($1) OR p.team_id IN (SELECT team_id FROM teams_here)
		)
		SELECT d.image_tag::text FROM deployments d JOIN apps ON apps.id = d.application_id
			WHERE d.image_tag IS NOT NULL
		UNION SELECT image FROM apps WHERE image IS NOT NULL
		UNION SELECT image FROM services WHERE image <> ''",
	)
	.bind(&hosts)
	.fetch_all(db)
	.await
}

/// What a prune of the server would remove now.
///
/// # Errors
/// See [`access`].
pub async fn reclaimable(
	s: &AppState,
	caller: &Caller,
	team: TeamId,
	id: ServerId,
) -> AppResult<Reclaimable> {
	let server = access(&s.db, caller, team, id, Action::Read).await?;
	let request = ReclaimableRequest {
		keep_images: kept_images(&s.db, server.id).await?,
	};
	Ok(client(s, &server).await?.reclaimable(&request).await?)
}

/// Removes those of `images` and `volumes`, as [`reclaimable`] listed them, that are still
/// unused. It runs to the end and is recorded even when the caller goes away.
///
/// # Errors
/// See [`access`].
pub async fn prune(
	s: &AppState,
	caller: &Caller,
	team: TeamId,
	id: ServerId,
	images: Vec<String>,
	volumes: Vec<String>,
) -> AppResult<Pruned> {
	let server = access(&s.db, caller, team, id, Action::Delete).await?;
	let images: HashSet<String> = images.into_iter().collect();
	let volumes: HashSet<String> = volumes.into_iter().collect();
	let request = PruneRequest {
		keep_images: kept_images(&s.db, server.id).await?,
		images: images.into_iter().collect(),
		volumes: volumes.into_iter().collect(),
	};
	let client = client(s, &server).await?;
	let actor = audit::by(caller.user, team);
	let db = s.db.clone();
	tokio::spawn(async move {
		let pruned = client.prune_host(&request).await?;
		let images: Vec<String> = pruned
			.images
			.iter()
			.map(|i| i.refs.first().unwrap_or(&i.id).clone())
			.collect();
		let volumes: Vec<String> = pruned.volumes.iter().map(|v| v.name.clone()).collect();
		audit::record(
			&db,
			&actor,
			"server.prune",
			Target::new("server", server.id).named(&server.name),
			Diff::new().set("images", images).set("volumes", volumes),
		)
		.await;
		Ok::<_, ServerError>(pruned)
	})
	.await
	.map_err(|e| {
		tracing::error!("prune task failed: {e}");
		ServerError::Internal
	})?
}

#[cfg(test)]
mod tests {
	use proto::ContainerState;
	use proto::host::Managed;

	use super::*;

	fn container(name: &str, managed: bool) -> HostContainer {
		HostContainer {
			id: "a".repeat(64),
			name: name.to_owned(),
			image: "ghcr.io/acme/secret-product:1".to_owned(),
			state: ContainerState::Running,
			ports: Vec::new(),
			created: 0,
			cpu_percent: None,
			mem_used: None,
			managed: managed.then_some(Managed { resource: None }),
		}
	}

	fn owner(team: i64) -> Owner {
		Owner {
			kind: "stack".to_owned(),
			id: 5,
			name: "Secret stack".to_owned(),
			project_id: 1,
			project_name: "Secret project".to_owned(),
			team_id: team,
			team_name: "Acme".to_owned(),
		}
	}

	#[sqlx::test(migrator = "crate::db::MIGRATOR")]
	async fn a_bucket_container_is_owned_by_its_team(db: PgPool) {
		let sql = include_str!("../tests/rich.sql").replace(":password", "x");
		sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
			.execute(&db)
			.await
			.unwrap();
		let mut bucket = container("podkit-bucket-1-1", true);
		bucket.managed = Some(Managed {
			resource: Some(proto::ResourceRef {
				kind: "bucket".to_owned(),
				id: 1,
				service: None,
			}),
		});
		let found = owners(&db, &[bucket]).await.unwrap();
		let owner = &found[&("bucket".to_owned(), 1)];
		assert_eq!((owner.name.as_str(), owner.team_id), ("assets", 1));
	}

	#[test]
	fn another_teams_podkit_container_loses_every_name() {
		let name = "podkit-stack-5-billing-api-1";
		let hidden = view(container(name, true), Some(owner(2)), TeamId(1), false);
		assert_eq!(hidden.name, "podkit container");
		assert_eq!(hidden.image, "");
		assert_eq!(hidden.owner, None);
		let json = serde_json::to_string(&hidden).unwrap();
		assert!(!json.to_lowercase().contains("secret"), "{json}");
		assert!(!json.contains("billing"), "{json}");
		// Nothing says whose it is: not the viewer's.
		assert_eq!(
			view(container(name, true), None, TeamId(1), false).name,
			"podkit container"
		);

		for shown in [
			view(container(name, true), Some(owner(1)), TeamId(1), false),
			view(container(name, true), Some(owner(2)), TeamId(1), true),
		] {
			assert_eq!(shown.name, name);
			assert_eq!(shown.owner.unwrap().name, "Secret stack");
		}
		assert_eq!(
			view(container("podkit-traefik", true), None, TeamId(1), false).name,
			"podkit-traefik"
		);
		assert_eq!(
			view(container("blog", false), None, TeamId(1), false).name,
			"blog"
		);
	}
}
