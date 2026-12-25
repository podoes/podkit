use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{delete, post, put};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use super::health::{self, Availability};
use super::service::{self, DEFAULT_PODMAN_SOCKET_PATH, DEFAULT_SSH_PORT, NewServer, ProxySwitch};
use super::{Server, ServerStatus, host_key_fingerprint};
use crate::auth::AuthUser;
use crate::error::{AppResult, ServerError};
use crate::ids::{ServerId, SshKeyId, TeamId};
use crate::openapi::api;
use crate::ssh_keys::service::KeyChoice;
use crate::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/", post(api!(create => .status(202))).get(api!(list)))
		.route("/{server_id}", delete(api!(remove)))
		.route(
			"/{server_id}/bootstrap",
			post(api!(bootstrap => .status(202))),
		)
		.route("/{server_id}/availability", put(api!(set_availability)))
		.route("/{server_id}/address", put(api!(set_address)))
		.route(
			"/{server_id}/proxy",
			put(api!(set_proxy => .status(202).also::<ProxyResponse>(200))),
		)
		.merge(crate::placement::routes::grants_router())
}

fn default_ssh_port() -> i32 {
	DEFAULT_SSH_PORT
}

fn default_podman_socket_path() -> String {
	DEFAULT_PODMAN_SOCKET_PATH.to_string()
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct CreateServerRequest {
	name: String,
	hostname: String,
	#[serde(default = "default_ssh_port")]
	ssh_port: i32,
	ssh_user: String,
	/// A key already in the vault.
	#[serde(default)]
	ssh_key_id: Option<SshKeyId>,
	/// A private key to import into the vault under the server's name; plaintext on the wire,
	/// encrypted at rest, never returned.
	#[serde(default)]
	ssh_private_key: Option<String>,
	/// Make a new Ed25519 key for this server; its public key is in the ssh-keys list.
	#[serde(default)]
	generate_key: bool,
	#[serde(default = "default_podman_socket_path")]
	podman_socket_path: String,
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct BootstrapQuery {
	/// Forget the pinned host key and scan it again (the host was reinstalled).
	#[serde(default)]
	reset_host_key: bool,
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "ServersServerResponse"))]
struct ServerResponse {
	id: ServerId,
	team_id: TeamId,
	name: String,
	hostname: String,
	ssh_port: i32,
	ssh_user: Option<String>,
	ssh_key_id: Option<SshKeyId>,
	podman_socket_path: String,
	is_local: bool,
	status: ServerStatus,
	status_message: Option<String>,
	agent_version: Option<String>,
	arch: Option<String>,
	host_key_fingerprint: Option<String>,
	/// Latest snapshot from the agent; `None` until the first fetch succeeds.
	hardware: Option<proto::Hardware>,
	/// RFC 3339 time of `hardware`.
	hardware_at: Option<String>,
	/// `healthy`, `suspect`, `down` or `recovering`; `None` until the server has answered once.
	health: Option<health::State>,
	/// RFC 3339 time the server entered `health`.
	health_since: Option<String>,
	/// RFC 3339 time of the last check that succeeded.
	last_seen_at: Option<String>,
	/// Set while most of the team is out of reach at once and this server is not marked down
	/// for that reason.
	health_held_since: Option<String>,
	/// Seconds without an answer before a suspect server is down.
	failover_grace_s: i32,
	/// The address other servers reach this one at, when one was given.
	private_address: Option<String>,
	/// A reverse-proxy switch that has not ended; listed by `GET /servers`, left out otherwise.
	#[serde(skip_serializing_if = "Option::is_none")]
	proxy_switch: Option<ProxySwitchBody>,
}

/// Why a proxy switch has not ended.
#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct ProxySwitchBody {
	/// What the agent or podkit said when the last attempt failed.
	error: Option<String>,
	/// RFC 3339 time of that attempt.
	failed_at: Option<String>,
	/// Failed attempts since the choice was made.
	failures: i32,
	/// podkit has stopped trying; saving the choice again starts over.
	gave_up: bool,
}

impl From<&super::ProxySwitchState> for ProxySwitchBody {
	fn from(state: &super::ProxySwitchState) -> Self {
		Self {
			error: state.error.clone(),
			failed_at: rfc3339(state.failed_at),
			failures: state.failures,
			gave_up: state.gave_up(),
		}
	}
}

fn rfc3339(t: Option<time::OffsetDateTime>) -> Option<String> {
	t.and_then(|t| {
		t.format(&time::format_description::well_known::Rfc3339)
			.ok()
	})
}

impl ServerResponse {
	fn new(server: &Server, availability: Option<&Availability>) -> Self {
		Self {
			health: availability.and_then(|a| a.state),
			health_since: rfc3339(availability.and_then(|a| a.since)),
			last_seen_at: rfc3339(availability.and_then(|a| a.last_seen_at)),
			health_held_since: rfc3339(availability.and_then(|a| a.held_since)),
			failover_grace_s: availability.map_or(health::DEFAULT_GRACE_S, |a| a.grace_s),
			private_address: availability
				.and_then(|a| a.private_address)
				.map(|a| a.to_string()),
			..Self::from(server)
		}
	}
}

impl From<&Server> for ServerResponse {
	fn from(server: &Server) -> Self {
		Self {
			health: None,
			health_since: None,
			last_seen_at: None,
			health_held_since: None,
			failover_grace_s: health::DEFAULT_GRACE_S,
			private_address: None,
			proxy_switch: None,
			id: server.id,
			team_id: server.team_id,
			name: server.name.clone(),
			hostname: server.hostname.clone(),
			ssh_port: server.ssh_port,
			ssh_user: server.ssh_user.clone(),
			ssh_key_id: server.ssh_key_id,
			podman_socket_path: server.podman_socket_path.clone(),
			is_local: server.is_local,
			status: server.status,
			status_message: server.status_message.clone(),
			agent_version: server.agent_version.clone(),
			arch: server.arch.clone(),
			host_key_fingerprint: server.host_key.as_deref().and_then(host_key_fingerprint),
			hardware: server.hardware.as_ref().map(|h| h.0.clone()),
			hardware_at: rfc3339(server.hardware_at),
		}
	}
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct DeleteServerResponse {
	id: ServerId,
}

/// Registers a remote server for a team. The team's local server is
/// provisioned automatically on team creation and cannot be created here.
///
/// The server is stored `pending` and a bootstrap job installs the agent in
/// the background; poll the server list for the outcome.
async fn create(
	State(s): State<AppState>,
	user: AuthUser,
	Path(team): Path<TeamId>,
	Json(body): Json<CreateServerRequest>,
) -> AppResult<(StatusCode, Json<ServerResponse>)> {
	let key = KeyChoice::from_request(body.ssh_key_id, body.ssh_private_key, body.generate_key)?
		.ok_or_else(|| {
			ServerError::Validation(
				"An SSH key is required: ssh_key_id, ssh_private_key or generate_key.".to_owned(),
			)
		})?;
	let server = service::create(
		&s,
		user.id,
		team,
		NewServer {
			name: body.name,
			hostname: body.hostname,
			ssh_port: body.ssh_port,
			ssh_user: body.ssh_user,
			key,
			podman_socket_path: body.podman_socket_path,
		},
	)
	.await?;
	let availability = health::get(&s.db, server.id).await?;
	Ok((
		StatusCode::ACCEPTED,
		Json(ServerResponse::new(&server, availability.as_ref())),
	))
}

/// Lists servers under a team; caller must hold `read server` on that team.
async fn list(
	State(s): State<AppState>,
	user: AuthUser,
	Path(team): Path<TeamId>,
) -> AppResult<Json<Vec<ServerResponse>>> {
	let servers = service::list(&s.db, user.id, team).await?;
	let availability = health::for_team(&s.db, team).await?;
	let switches = super::proxy_switches(&s.db, team).await?;
	Ok(Json(
		servers
			.iter()
			.map(|server| ServerResponse {
				proxy_switch: switches.get(&server.id).map(ProxySwitchBody::from),
				..ServerResponse::new(server, availability.get(&server.id))
			})
			.collect(),
	))
}

/// Re-runs the bootstrap job: reinstalls the agent and refreshes the unit
/// file. The local server's agent is run by the operator, never by podkit.
async fn bootstrap(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, id)): Path<(TeamId, ServerId)>,
	Query(query): Query<BootstrapQuery>,
) -> AppResult<(StatusCode, Json<ServerResponse>)> {
	let server = service::bootstrap(&s, user.id, team, id, query.reset_host_key).await?;
	let availability = health::get(&s.db, server.id).await?;
	Ok((
		StatusCode::ACCEPTED,
		Json(ServerResponse::new(&server, availability.as_ref())),
	))
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct AvailabilityRequest {
	/// The address other servers reach this one at; `""` clears it, leaving it out keeps it.
	#[serde(default)]
	private_address: Option<String>,
	/// Seconds, 60 to 1800; leaving it out keeps it.
	#[serde(default)]
	failover_grace_s: Option<i32>,
}

/// Sets a server's private address and its grace window.
async fn set_availability(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, id)): Path<(TeamId, ServerId)>,
	Json(body): Json<AvailabilityRequest>,
) -> AppResult<Json<ServerResponse>> {
	service::set_availability(
		&s,
		user.id,
		team,
		id,
		body.private_address.as_deref(),
		body.failover_grace_s,
	)
	.await?;
	let found = service::get(&s.db, user.id, team, id).await?;
	let availability = health::get(&s.db, id).await?;
	Ok(Json(ServerResponse::new(
		&found.server,
		availability.as_ref(),
	)))
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct AddressRequest {
	/// The IPv4 address the local server is reached at from outside; `""` puts back `localhost`.
	address: String,
}

/// Sets the address the local server is reached at from outside, which its generated
/// `sslip.io` names use. Refused for a remote server, whose address is its hostname.
async fn set_address(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, id)): Path<(TeamId, ServerId)>,
	Json(body): Json<AddressRequest>,
) -> AppResult<Json<ServerResponse>> {
	let server = service::set_local_address(&s, user.id, team, id, &body.address).await?;
	let availability = health::get(&s.db, id).await?;
	Ok(Json(ServerResponse::new(&server, availability.as_ref())))
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct ProxyRequest {
	/// `traefik` or `podgate`; `null` or `""` follows the instance default.
	proxy: Option<String>,
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct ProxyResponse {
	proxy: Option<proto::Proxy>,
	/// Whether the running proxy was replaced now; otherwise the server picks the choice up at
	/// its next routed deploy, or, with `switching`, when the status sync has finished the switch.
	switched: bool,
	/// The choice is stored and the switch has not ended: the answer is `202`.
	switching: bool,
	/// Why the last attempt to end the switch failed, once one has. Left out otherwise.
	#[serde(skip_serializing_if = "Option::is_none")]
	error: Option<String>,
	/// When that attempt failed.
	#[serde(skip_serializing_if = "Option::is_none")]
	failed_at: Option<String>,
}

/// Chooses the reverse proxy the server runs.
async fn set_proxy(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, id)): Path<(TeamId, ServerId)>,
	Json(body): Json<ProxyRequest>,
) -> AppResult<(StatusCode, Json<ProxyResponse>)> {
	let proxy =
		match body.proxy.as_deref() {
			None | Some("") => None,
			Some(other) => Some(other.parse::<proto::Proxy>().map_err(|message| {
				ServerError::Unprocessable {
					message,
					issues: serde_json::json!([]),
				}
			})?),
		};
	let outcome = service::set_ingress_proxy(&s, user.id, team, id, proxy).await?;
	let switching = outcome == ProxySwitch::Switching;
	let state = if switching {
		crate::servers::proxy_switch(&s.db, id).await?
	} else {
		None
	};
	Ok((
		if switching {
			StatusCode::ACCEPTED
		} else {
			StatusCode::OK
		},
		Json(ProxyResponse {
			proxy,
			switched: outcome == ProxySwitch::Switched,
			switching,
			failed_at: rfc3339(state.as_ref().and_then(|st| st.failed_at)),
			error: state.and_then(|st| st.error),
		}),
	))
}

/// Deletes a remote server. The team's local server (`is_local`) cannot be
/// deleted, since that's the podkit host itself.
async fn remove(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, id)): Path<(TeamId, ServerId)>,
) -> AppResult<Json<DeleteServerResponse>> {
	let server = service::remove(&s, user.id, team, id).await?;
	Ok(Json(DeleteServerResponse { id: server.id }))
}
