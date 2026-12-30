//! Where each piece of a bundle's data lives, and the files staged on agents for it.

use std::time::Duration;

use axum::http::Method;
use futures_util::StreamExt;
use proto::{Engine, Event};
use serde::Serialize;

use super::format::DataRef;
use crate::agents::{AgentClient, EventStream, FleetError};
use crate::databases::{self, DatabaseStatus};
use crate::error::{AppResult, ServerError};
use crate::iac::objects::{Key, Kind};
use crate::iac::snapshot::Ids;
use crate::ids::{ApplicationId, DatabaseId, ServerId, StackId, TeamId, VolumeId};
use crate::stacks;
use crate::state::AppState;
use crate::{scope, volumes};

/// What on a server holds a piece of data.
pub(super) enum Place {
	Volume(String),
	Database {
		container: Option<String>,
		engine: Engine,
		status: DatabaseStatus,
	},
}

pub(super) struct Target {
	pub server: ServerId,
	pub place: Place,
}

fn gone(what: &DataRef) -> ServerError {
	ServerError::Validation(format!("{} is not in the project", what.describe()))
}

/// Finds `what` among the resources `ids` names.
pub(super) async fn resolve(state: &AppState, ids: &Ids, what: &DataRef) -> AppResult<Target> {
	let db = &state.db;
	let id = |kind, environment: &str, name: &str| {
		ids.objects
			.get(&Key::of(kind, Some(environment), name))
			.copied()
			.ok_or_else(|| gone(what))
	};
	match what {
		DataRef::Volume { environment, name } => {
			let volume = volumes::find(db, VolumeId(id(Kind::Volume, environment, name)?))
				.await?
				.ok_or_else(|| gone(what))?;
			Ok(Target {
				server: volume.server_id.ok_or_else(|| gone(what))?,
				place: Place::Volume(volume.name),
			})
		}
		DataRef::AppVolume {
			environment,
			app,
			path,
		} => {
			let app = ApplicationId(id(Kind::App, environment, app)?);
			let mount = volumes::mounts_of_app(db, app)
				.await?
				.into_iter()
				.find(|m| &m.mount_path == path)
				.ok_or_else(|| gone(what))?;
			let volume = volumes::find(db, mount.id)
				.await?
				.ok_or_else(|| gone(what))?;
			Ok(Target {
				server: volume.server_id.ok_or_else(|| gone(what))?,
				place: Place::Volume(volume.name),
			})
		}
		DataRef::Database { environment, name } => {
			let database =
				databases::find_by_id(db, DatabaseId(id(Kind::Database, environment, name)?))
					.await?
					.ok_or_else(|| gone(what))?;
			Ok(Target {
				server: database.server_id,
				place: Place::Database {
					container: database.container_id.clone(),
					engine: database.engine(),
					status: database.status,
				},
			})
		}
		DataRef::StackVolume {
			environment,
			stack,
			volume,
		} => {
			let stack = stacks::find_by_id(db, StackId(id(Kind::Stack, environment, stack)?))
				.await?
				.ok_or_else(|| gone(what))?;
			Ok(Target {
				server: stack.server_id,
				place: Place::Volume(stacks::translate::volume_name(stack.id.0, volume)),
			})
		}
	}
}

/// The agent of a server the team may run on, refused when it cannot move bundle data.
pub(super) async fn agent(
	state: &AppState,
	team: TeamId,
	server: ServerId,
) -> AppResult<AgentClient> {
	let server = scope::resource_server(&state.db, team, server).await?;
	let client = state.agents.client(state, &server).await?;
	client.require_bundle(&server.name).await?;
	Ok(client)
}

/// Runs one streaming agent call to its terminal event.
pub(super) async fn finish(
	client: &AgentClient,
	path: &str,
	body: &(impl Serialize + Sync),
) -> Result<Event, String> {
	outcome(client.stream(Method::POST, path, Some(body)).await).await
}

/// The terminal event of the agent's work.
pub(super) async fn outcome(opened: Result<EventStream, FleetError>) -> Result<Event, String> {
	let lost = || "lost the connection to the server agent".to_owned();
	let mut events = opened.map_err(|e| e.to_string())?;
	while let Some(event) = events.next().await {
		match event {
			Ok(
				Event::Log { .. } | Event::Phase { .. } | Event::Progress { .. } | Event::Unknown,
			) => {}
			Ok(Event::Failed { message }) => return Err(message),
			Ok(terminal) => return Ok(terminal),
			Err(_) => return Err(lost()),
		}
	}
	Err(lost())
}

/// Files staged on agents, removed when this is dropped: after the download or the import,
/// and when either fails or its caller goes away.
#[derive(Default)]
pub(crate) struct Staged(pub Vec<(AgentClient, String)>);

impl Drop for Staged {
	fn drop(&mut self) {
		let files = std::mem::take(&mut self.0);
		if files.is_empty() {
			return;
		}
		if let Ok(runtime) = tokio::runtime::Handle::try_current() {
			runtime.spawn(async move {
				for (client, path) in files {
					if let Err(e) = client.bundle_delete(&path).await {
						tracing::warn!("cannot remove a staged bundle file: {e}");
					}
				}
			});
		}
	}
}

/// A stop lasts as long as the container's grace period; the agent gives up on Podman after
/// 15 minutes, so its answer comes before this does.
const STOP_TIMEOUT: Duration = Duration::from_mins(16);

/// Stops or starts a container.
pub(super) async fn container(
	client: &AgentClient,
	id: &str,
	verb: &str,
) -> Result<(), ServerError> {
	let path = format!("/v1/containers/{id}/{verb}");
	if verb == "stop" {
		client
			.send_within(STOP_TIMEOUT, Method::POST, &path)
			.await?;
	} else {
		client.send(Method::POST, &path).await?;
	}
	Ok(())
}
