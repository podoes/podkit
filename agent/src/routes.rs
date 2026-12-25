//! The agent's HTTP API. Errors are non-2xx with an [`ErrorBody`]; streams are
//! `application/x-ndjson` of [`Event`], ending with one terminal event.

use std::convert::Infallible;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path, Query, State, WebSocketUpgrade};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use bollard::container::LogOutput;
use bollard::models::ContainerSummaryStateEnum;
use bytes::Bytes;
use futures_util::{StreamExt, stream};
use proto::{
	ContainerInfo, ContainerState, DeploySpec, DumpRequest, ErrorBody, Event, Health,
	RestoreRequest, Stream, UploadPartsRequest, UploadRequest, VolumeDumpRequest,
	VolumeRestoreRequest,
};
use serde::Deserialize;
use tokio::sync::mpsc;
use tracing::warn;

use crate::host::{self, HostError};
use crate::podman::{Podman, PodmanError, summary_name};
use crate::sandbox::SandboxError;
use crate::{Ctx, backup, deploy};
use proto::host::{
	HostAction, HostContainers, HostInspect, PruneRequest, Pruned, Reclaimable, ReclaimableRequest,
};
use proto::sandbox::{
	SANDBOX_MAX_FILE, SANDBOX_PREFIX, SandboxAllow, SandboxBlocks, SandboxExec, SandboxExecResult,
	SandboxFiles, SandboxSpec, SandboxState,
};

/// Events buffered between a job and the response body.
const STREAM_CAPACITY: usize = 256;
const DEFAULT_PREFIX: &str = "podkit-";

/// The whole host, podkit's or not; see [`crate::host`].
fn host_router() -> Router<Arc<Ctx>> {
	Router::new()
		.route("/v1/host/containers", get(host_list))
		.route("/v1/host/containers/{id}", get(host_inspect))
		.route("/v1/host/containers/{id}/logs", get(host_logs))
		.route("/v1/host/containers/{id}/terminal", get(host_terminal))
		.route("/v1/host/containers/{id}/{action}", post(host_action))
		.route("/v1/host/reclaimable", post(host_reclaimable))
		.route("/v1/host/prune", post(host_prune))
}

/// The sandboxes; see [`crate::sandbox`].
fn sandbox_router() -> Router<Arc<Ctx>> {
	Router::new()
		.route("/v1/sandboxes", post(sandbox_create))
		.route("/v1/sandbox-owners/{owner}", get(sandbox_owned))
		.route(
			"/v1/sandboxes/{name}",
			get(sandbox_state).delete(sandbox_delete),
		)
		.route("/v1/sandboxes/{name}/exec", post(sandbox_exec))
		.route("/v1/sandboxes/{name}/exec/stream", get(sandbox_stream))
		.route(
			"/v1/sandboxes/{name}/file",
			get(sandbox_read)
				.put(sandbox_write)
				.layer(DefaultBodyLimit::max(SANDBOX_MAX_FILE)),
		)
		.route("/v1/sandboxes/{name}/files", get(sandbox_list))
		.route(
			"/v1/sandboxes/{name}/network",
			get(sandbox_blocks).put(sandbox_allow),
		)
}

/// Builds the router for all `/v1` routes.
pub fn router(ctx: Arc<Ctx>) -> Router {
	Router::new()
		.route("/v1/health", get(health))
		.route("/v1/hardware", get(hardware))
		.route("/v1/stats", get(stats))
		.route("/v1/events", get(events))
		.route("/v1/db-stats", post(db_stats))
		.route("/v1/firewall", post(firewall_route))
		.route("/v1/egress", put(put_egress).delete(delete_egress))
		.route("/v1/logs/search", post(logs_search))
		.route("/v1/logs/config", put(logs_config))
		.route("/v1/logs/status", get(logs_status))
		.route("/v1/requests/config", put(requests_config))
		.route("/v1/requests/search", post(requests_search))
		.route("/v1/deploy", post(deploy_route))
		.route("/v1/containers", get(list_containers))
		.merge(host_router())
		.route("/v1/podgate/events", get(podgate_events))
		.route("/v1/containers/{id}/start", post(start_container))
		.route("/v1/containers/{id}/stop", post(stop_container))
		.route("/v1/containers/{id}/logs", get(container_logs))
		.route("/v1/containers/{id}/exec", post(container_exec))
		.route("/v1/containers/{id}/health", get(container_health))
		.route("/v1/containers/{id}/pooler-auth", put(pooler_auth))
		.route("/v1/containers/{id}/bucket", put(bucket_setup))
		.route(
			"/v1/containers/{id}/bucket-request",
			post(bucket_request)
				// The object in base64, and the request around it.
				.layer(DefaultBodyLimit::max(
					proto::bucket::MAX_OBJECT_BYTES * 4 / 3 + 64 * 1024,
				)),
		)
		.route("/v1/database-upgrades", post(database_upgrade))
		.route("/v1/database-upgrades/probe", post(database_upgrade_probe))
		.route(
			"/v1/database-upgrades/{database}",
			get(database_upgrade_volumes).delete(database_upgrade_clear),
		)
		.route("/v1/containers/{id}/data", post(container_data))
		.route("/v1/containers/{id}/terminal", get(container_terminal))
		.merge(sandbox_router())
		.route("/v1/containers/{id}/command", get(container_command))
		.route("/v1/ingress/connections", get(ingress_connections))
		.route("/v1/networks", get(list_networks).post(create_network))
		.route(
			"/v1/networks/{name}",
			get(get_network).delete(delete_network),
		)
		.route("/v1/networks/{name}/connect", post(connect_network))
		.route("/v1/networks/{name}/disconnect", post(disconnect_network))
		.route("/v1/services/{service}", delete(delete_service))
		.route("/v1/volumes/{name}", delete(delete_volume))
		.route("/v1/volume-sources/probe", post(probe_source))
		.route("/v1/backups/dump", post(backup_dump))
		.route("/v1/backups/upload", post(backup_upload))
		.route("/v1/backups/restore", post(backup_restore))
		.route("/v1/backups/count", post(backup_count))
		.route("/v1/backups/drill", post(backup_drill))
		.route("/v1/pitr/{container}/wal", get(pitr_wal))
		.route("/v1/pitr/{container}/wal/ship", post(pitr_ship))
		.route("/v1/pitr/{container}/base", post(pitr_base))
		.route("/v1/pitr/{container}/finish", post(pitr_finish))
		.route("/v1/pitr/restore", post(pitr_restore))
		.route("/v1/pitr/relax", post(pitr_relax))
		.route(
			"/v1/dns-providers/{id}",
			put(put_dns_provider).delete(delete_dns_provider),
		)
		.route("/v1/dns-providers", get(list_dns_providers))
		.route("/v1/dns-providers/{id}/test", post(test_dns_provider))
		.route("/v1/cron/run", post(cron_run))
		.route("/v1/volume-backups/dump", post(volume_dump))
		.route("/v1/volume-backups/upload", post(volume_upload))
		.route("/v1/volume-backups/restore", post(volume_restore))
		.merge(bundle_router())
		.route("/v1/model-downloads", post(model_download_route))
		.route("/v1/probes", post(probe_route))
		.route("/v1/ingress/ensure", post(ensure_ingress))
		.route("/v1/ingress/remote-routes", put(put_remote_routes))
		.route(
			"/v1/tunnel",
			get(get_tunnel).put(put_tunnel).delete(delete_tunnel),
		)
		.route("/v1/lease", put(put_lease))
		.route("/v1/registry-login", post(registry_login_route))
		.route("/v1/image-digest", post(image_digest_route))
		.route("/v1/scan", post(scan_route))
		.route("/v1/scan/resolve", post(scan_resolve_route))
		.route("/v1/gateway/config", put(gateway_config))
		.route("/v1/gateway/usage/drain", post(gateway_drain))
		.route("/v1/gateway/chat", post(gateway_chat))
		.route("/v1/gateway/mcp/tools", post(gateway_mcp_tools))
		.route("/v1/build", post(build_route))
		.route("/v1/build-cache", get(build_cache_info))
		.route("/v1/build-cache/prune", post(build_cache_prune))
		.route("/v1/images/export", get(image_export))
		.route("/v1/images/import", post(image_import))
		.with_state(ctx)
}

fn bundle_router() -> Router<Arc<Ctx>> {
	Router::new()
		.route("/v1/bundle/measure", post(bundle_measure))
		.route(
			"/v1/bundle/file",
			get(bundle_read).put(bundle_write).delete(bundle_delete),
		)
		.route("/v1/bundle/restore-volume", post(bundle_restore_volume))
		.route("/v1/bundle/restore-database", post(bundle_restore_database))
}

async fn build_route(
	State(ctx): State<Arc<Ctx>>,
	Json(req): Json<proto::BuildRequest>,
) -> Response {
	ndjson(move |tx| crate::build::run(ctx, req, tx))
}

async fn build_cache_info(
	State(ctx): State<Arc<Ctx>>,
) -> Result<Json<proto::BuildCacheInfo>, ApiError> {
	crate::build_cache::info(&ctx.podman())
		.await
		.map(Json)
		.map_err(|e| ApiError::podman("could not measure the build cache", &e))
}

async fn build_cache_prune(
	State(ctx): State<Arc<Ctx>>,
	Json(req): Json<proto::BuildCachePrune>,
) -> Result<Json<proto::BuildCachePruned>, ApiError> {
	crate::build_cache::prune(&ctx.podman(), req.max_bytes)
		.await
		.map(Json)
		.map_err(|e| ApiError::podman("could not prune the build cache", &e))
}

#[derive(Deserialize)]
struct ImageQuery {
	reference: String,
}

fn check_image(reference: &str) -> Result<(), ApiError> {
	if crate::build::valid_image_reference(reference) {
		Ok(())
	} else {
		Err(ApiError::new(
			StatusCode::BAD_REQUEST,
			"only images podkit built can be moved",
		))
	}
}

/// The image as a tar archive, streamed; its content id is in the [`proto::IMAGE_ID_HEADER`]
/// header so the other end can check what arrived.
async fn image_export(
	State(ctx): State<Arc<Ctx>>,
	Query(q): Query<ImageQuery>,
) -> Result<Response, ApiError> {
	check_image(&q.reference)?;
	let podman = ctx.podman();
	let id = podman
		.inspect_image(&q.reference)
		.await
		.map_err(|e| ApiError::podman("could not look the image up", &e))?
		.and_then(|i| i.id)
		.ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "no such image on this server"))?;
	let body = Body::from_stream(podman.export_image_owned(q.reference));
	Ok((
		[
			(
				header::CONTENT_TYPE.as_str(),
				"application/x-tar".to_string(),
			),
			(proto::IMAGE_ID_HEADER, id),
		],
		body,
	)
		.into_response())
}

/// Loads an archive from the request body and answers with the content id of the image now
/// stored under `reference`. A body that stops halfway loads nothing.
async fn image_import(
	State(ctx): State<Arc<Ctx>>,
	Query(q): Query<ImageQuery>,
	body: Body,
) -> Result<Json<proto::ImageImported>, ApiError> {
	check_image(&q.reference)?;
	let podman = ctx.podman();
	podman
		.import_image(body.into_data_stream())
		.await
		.map_err(|e| ApiError::podman("loading the image failed", &e))?;
	let id = podman
		.inspect_image(&q.reference)
		.await
		.map_err(|e| ApiError::podman("could not look the image up", &e))?
		.and_then(|i| i.id)
		.ok_or_else(|| {
			ApiError::new(
				StatusCode::UNPROCESSABLE_ENTITY,
				"the archive did not hold that image",
			)
		})?;
	Ok(Json(proto::ImageImported { image_id: id }))
}

pub(crate) struct ApiError {
	pub(crate) status: StatusCode,
	pub(crate) message: String,
}

impl ApiError {
	fn new(status: StatusCode, message: impl Into<String>) -> Self {
		Self {
			status,
			message: message.into(),
		}
	}

	fn podman(context: &str, error: &PodmanError) -> Self {
		let status = match error.status() {
			Some(404) => StatusCode::NOT_FOUND,
			Some(409) => StatusCode::CONFLICT,
			_ => StatusCode::INTERNAL_SERVER_ERROR,
		};
		Self::new(status, format!("{context}: {error}"))
	}
}

impl IntoResponse for ApiError {
	fn into_response(self) -> Response {
		(
			self.status,
			Json(ErrorBody {
				error: self.message,
			}),
		)
			.into_response()
	}
}

/// Container, service and volume names end up in Podman API paths.
fn check_ref(s: &str) -> Result<(), ApiError> {
	// Names become paths: `.` and `..` would be another directory.
	let ok = !matches!(s, "" | "." | "..")
		&& s.len() <= 255
		&& s.bytes()
			.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
	if ok {
		Ok(())
	} else {
		Err(ApiError::new(
			StatusCode::BAD_REQUEST,
			format!("invalid name {s:?}"),
		))
	}
}

/// Runs `work` with an event sender and streams what it sends as NDJSON.
/// Dropping the response body (client disconnect) cancels the work.
fn ndjson<F, Fut>(work: F) -> Response
where
	F: FnOnce(mpsc::Sender<Event>) -> Fut,
	Fut: Future<Output = ()> + Send + 'static,
{
	let (tx, rx) = mpsc::channel::<Event>(STREAM_CAPACITY);
	let job = work(tx.clone());
	tokio::spawn(async move {
		tokio::select! {
			() = tx.closed() => {}
			() = job => {}
		}
	});

	let body = stream::unfold(rx, |mut rx| async move {
		let event = rx.recv().await?;
		let mut line = serde_json::to_vec(&event).unwrap_or_default();
		line.push(b'\n');
		Some((Ok::<_, Infallible>(Bytes::from(line)), rx))
	});
	(
		[(header::CONTENT_TYPE, "application/x-ndjson")],
		Body::from_stream(body),
	)
		.into_response()
}

/// How long each probe behind `GET /v1/health` may take. The control plane waits 5 s for the
/// whole answer, and the probes run side by side, so one that hangs costs at most this.
const HEALTH_PROBE: std::time::Duration = std::time::Duration::from_secs(3);

async fn health(State(ctx): State<Arc<Ctx>>) -> Result<Json<Health>, ApiError> {
	let podman = ctx.podman();
	let (version, host, egress, unfiltered) = tokio::join!(
		tokio::time::timeout(HEALTH_PROBE, podman.version()),
		tokio::time::timeout(HEALTH_PROBE, podman.host_facts()),
		crate::egress::status(&podman),
		tokio::time::timeout(HEALTH_PROBE, crate::ingress::unfiltered_routes(&podman)),
	);
	let podman_version = match version {
		Ok(version) => version.map_err(|e| ApiError::podman("podman unreachable", &e))?,
		Err(_) => {
			return Err(ApiError::new(
				StatusCode::SERVICE_UNAVAILABLE,
				"podman did not answer in time",
			));
		}
	};
	// Best effort: a host where `/info` fails still answers healthy.
	let (rootless, default_runtime) = match host {
		Ok(Ok((rootless, default_runtime))) => (Some(rootless), default_runtime),
		_ => (None, None),
	};
	Ok(Json(Health {
		version: env!("CARGO_PKG_VERSION").to_string(),
		podman_version,
		features: vec![
			proto::FEATURE_COMMIT_PIN.to_owned(),
			proto::FEATURE_DUMP_AGE.to_owned(),
			proto::FEATURE_DNS_PROVIDERS.to_owned(),
			proto::FEATURE_DNS_TEST.to_owned(),
			proto::FEATURE_BUILD_MODES.to_owned(),
			proto::FEATURE_LEASE.to_owned(),
			proto::FEATURE_TUNNEL.to_owned(),
			proto::FEATURE_PODGATE_EVENTS.to_owned(),
			proto::FEATURE_CANARY.to_owned(),
			proto::FEATURE_EGRESS.to_owned(),
			proto::FEATURE_DETACHED_PROXY_SWITCH.to_owned(),
			proto::FEATURE_VOLUME_SOURCES.to_owned(),
			proto::FEATURE_POOLER.to_owned(),
			proto::data::FEATURE_DATA_VIEW.to_owned(),
			proto::FEATURE_PREDEPLOY.to_owned(),
			proto::FEATURE_SANDBOXES.to_owned(),
			proto::FEATURE_SANDBOX_ALLOWLIST.to_owned(),
			proto::FEATURE_DATABASE_UPGRADE.to_owned(),
			proto::FEATURE_REQUEST_LOG.to_owned(),
			proto::FEATURE_LOG_TEAMS.to_owned(),
			proto::bundle::FEATURE_BUNDLE.to_owned(),
			proto::upload::FEATURE_UPLOAD.to_owned(),
			proto::host::FEATURE_HOST_CONTAINERS.to_owned(),
			proto::FEATURE_TERMINAL_EXEC.to_owned(),
			proto::bucket::FEATURE_BUCKETS.to_owned(),
		],
		rootless,
		egress: Some(egress),
		runtimes: crate::runtimes::started(),
		default_runtime,
		// Best effort, like the facts above.
		unfiltered_routes: unfiltered.ok().and_then(Result::ok).unwrap_or_default(),
	}))
}

async fn probe_source(Json(req): Json<proto::ProbeSourceRequest>) -> Result<StatusCode, ApiError> {
	crate::sources::probe(&req.root).map_err(|m| ApiError::new(StatusCode::BAD_REQUEST, m))?;
	Ok(StatusCode::NO_CONTENT)
}

impl From<SandboxError> for ApiError {
	fn from(e: SandboxError) -> Self {
		let status = match &e {
			SandboxError::Invalid(_) => StatusCode::BAD_REQUEST,
			SandboxError::NotFound(_) => StatusCode::NOT_FOUND,
			SandboxError::NotRunning | SandboxError::Busy => StatusCode::CONFLICT,
			SandboxError::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
			SandboxError::Failed(_) | SandboxError::Podman(_) => StatusCode::INTERNAL_SERVER_ERROR,
		};
		Self::new(status, e.to_string())
	}
}

/// Creates and starts a sandbox. The work runs on even when the caller goes away, so a sandbox
/// is never left half made.
async fn sandbox_create(
	State(ctx): State<Arc<Ctx>>,
	Json(spec): Json<SandboxSpec>,
) -> Result<StatusCode, ApiError> {
	let podman = ctx.podman();
	let data_dir = ctx.data_dir.clone();
	tokio::spawn(async move { crate::sandbox::create(&podman, &data_dir, &spec).await })
		.await
		.map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
		.map_err(ApiError::from)?;
	Ok(StatusCode::NO_CONTENT)
}

async fn sandbox_owned(
	State(ctx): State<Arc<Ctx>>,
	Path(owner): Path<String>,
) -> Result<Json<Vec<String>>, ApiError> {
	crate::sandbox::owned(&ctx.podman(), &owner)
		.await
		.map(Json)
		.map_err(ApiError::from)
}

async fn sandbox_state(
	State(ctx): State<Arc<Ctx>>,
	Path(name): Path<String>,
) -> Result<Json<SandboxState>, ApiError> {
	crate::sandbox::state(&ctx.podman(), &name)
		.await
		.map(Json)
		.map_err(ApiError::from)
}

async fn sandbox_delete(
	State(ctx): State<Arc<Ctx>>,
	Path(name): Path<String>,
) -> Result<StatusCode, ApiError> {
	crate::sandbox::delete(&ctx.podman(), &ctx.data_dir, &name)
		.await
		.map_err(ApiError::from)?;
	Ok(StatusCode::NO_CONTENT)
}

async fn sandbox_exec(
	State(ctx): State<Arc<Ctx>>,
	Path(name): Path<String>,
	Json(request): Json<SandboxExec>,
) -> Result<Json<SandboxExecResult>, ApiError> {
	let podman = ctx.podman();
	// Spawned so that the time limit is kept when the caller goes away.
	tokio::spawn(async move { crate::sandbox::exec(&podman, &name, &request).await })
		.await
		.map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
		.map(Json)
		.map_err(ApiError::from)
}

/// A command whose output comes as it is written; see [`crate::sandbox_stream`].
async fn sandbox_stream(
	State(ctx): State<Arc<Ctx>>,
	Path(name): Path<String>,
	ws: WebSocketUpgrade,
) -> Response {
	let podman = ctx.podman();
	ws.max_message_size(4 * proto::sandbox::SANDBOX_MAX_CMD)
		.on_upgrade(move |socket| crate::sandbox_stream::serve(podman, name, socket))
}

#[derive(Debug, Deserialize)]
struct PathQuery {
	path: String,
}

async fn sandbox_read(
	State(ctx): State<Arc<Ctx>>,
	Path(name): Path<String>,
	Query(q): Query<PathQuery>,
) -> Result<Vec<u8>, ApiError> {
	crate::sandbox::read_file(&ctx.podman(), &name, &q.path)
		.await
		.map_err(ApiError::from)
}

async fn sandbox_write(
	State(ctx): State<Arc<Ctx>>,
	Path(name): Path<String>,
	Query(q): Query<PathQuery>,
	content: Bytes,
) -> Result<StatusCode, ApiError> {
	crate::sandbox::write_file(&ctx.podman(), &name, &q.path, &content)
		.await
		.map_err(ApiError::from)?;
	Ok(StatusCode::NO_CONTENT)
}

async fn sandbox_list(
	State(ctx): State<Arc<Ctx>>,
	Path(name): Path<String>,
	Query(q): Query<PathQuery>,
) -> Result<Json<SandboxFiles>, ApiError> {
	crate::sandbox::list_files(&ctx.podman(), &name, &q.path)
		.await
		.map(Json)
		.map_err(ApiError::from)
}

async fn sandbox_blocks(
	State(ctx): State<Arc<Ctx>>,
	Path(name): Path<String>,
) -> Result<Json<SandboxBlocks>, ApiError> {
	crate::sandbox::blocks(&ctx.podman(), &name)
		.await
		.map(Json)
		.map_err(ApiError::from)
}

async fn sandbox_allow(
	State(ctx): State<Arc<Ctx>>,
	Path(name): Path<String>,
	Json(body): Json<SandboxAllow>,
) -> Result<StatusCode, ApiError> {
	crate::sandbox::set_allow(&ctx.data_dir, &name, &body.allow)
		.await
		.map_err(ApiError::from)?;
	Ok(StatusCode::NO_CONTENT)
}

/// Changes the outbound rules in force for the limited networks of this server.
async fn put_egress(
	State(ctx): State<Arc<Ctx>>,
	Json(egress): Json<proto::Egress>,
) -> Result<StatusCode, ApiError> {
	crate::egress::set_rules(&ctx.podman(), &egress)
		.await
		.map_err(|m| ApiError::new(StatusCode::BAD_REQUEST, m))?;
	Ok(StatusCode::NO_CONTENT)
}

/// Removes the outbound limits: the policy is off.
async fn delete_egress(State(ctx): State<Arc<Ctx>>) -> StatusCode {
	crate::egress::clear(&ctx.podman()).await;
	StatusCode::NO_CONTENT
}

/// Renews the lease that keeps the listed services running (see [`crate::lease`]).
async fn put_lease(
	State(ctx): State<Arc<Ctx>>,
	Json(lease): Json<proto::Lease>,
) -> Result<StatusCode, ApiError> {
	for service in lease.services.iter().chain(&lease.resident) {
		check_ref(service)?;
	}
	crate::lease::validate(&lease).map_err(|m| ApiError::new(StatusCode::BAD_REQUEST, m))?;
	crate::lease::put(&ctx.supervisor, &lease)
		.await
		.map_err(|e| {
			ApiError::new(
				StatusCode::INTERNAL_SERVER_ERROR,
				format!("persisting the lease failed: {e}"),
			)
		})?;
	Ok(StatusCode::NO_CONTENT)
}

/// Stores a DNS provider's credentials. The body's id must be the path's, and a change of
/// `version` is how the control plane tells a rotation from a resend.
async fn put_dns_provider(
	State(ctx): State<Arc<Ctx>>,
	Path(id): Path<i64>,
	Json(creds): Json<proto::DnsCredentials>,
) -> Result<StatusCode, ApiError> {
	if creds.id != id {
		return Err(ApiError::new(
			StatusCode::BAD_REQUEST,
			"the id in the body is not the one in the path",
		));
	}
	let data_dir = ctx.data_dir.clone();
	tokio::task::spawn_blocking(move || crate::dns::put(&data_dir, &creds))
		.await
		.map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
		.map(|()| StatusCode::NO_CONTENT)
		.map_err(|e| {
			let status = if e.kind() == std::io::ErrorKind::InvalidInput {
				StatusCode::BAD_REQUEST
			} else {
				StatusCode::INTERNAL_SERVER_ERROR
			};
			ApiError::new(status, format!("dns provider {id}: {e}"))
		})
}

/// The providers this server holds and their versions, for the control plane to compare with
/// what it should hold.
async fn list_dns_providers(
	State(ctx): State<Arc<Ctx>>,
) -> Result<Json<Vec<proto::DnsHeld>>, ApiError> {
	let data_dir = ctx.data_dir.clone();
	tokio::task::spawn_blocking(move || crate::dns::held(&data_dir))
		.await
		.map(Json)
		.map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

async fn test_dns_provider(
	State(ctx): State<Arc<Ctx>>,
	Path(id): Path<i64>,
	Json(req): Json<proto::DnsTestRequest>,
) -> Result<Json<proto::DnsTestReport>, ApiError> {
	let rootless = ctx.podman().rootless().await.unwrap_or(false);
	crate::dns_test::run(&ctx.data_dir, &ctx.http, id, &req, rootless)
		.await
		.map(Json)
		.map_err(|refused| match refused {
			crate::dns_test::Refused::NotHeld => ApiError::new(
				StatusCode::NOT_FOUND,
				format!("dns provider {id} has no credentials on this server"),
			),
			crate::dns_test::Refused::Invalid(why) => ApiError::new(StatusCode::BAD_REQUEST, why),
		})
}

async fn delete_dns_provider(
	State(ctx): State<Arc<Ctx>>,
	Path(id): Path<i64>,
) -> Result<StatusCode, ApiError> {
	let data_dir = ctx.data_dir.clone();
	tokio::task::spawn_blocking(move || crate::dns::remove(&data_dir, id))
		.await
		.map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
		.map(|()| StatusCode::NO_CONTENT)
		.map_err(|e| {
			ApiError::new(
				StatusCode::INTERNAL_SERVER_ERROR,
				format!("dns provider {id}: {e}"),
			)
		})
}

/// Never fails: parts the host cannot report are empty.
async fn hardware(State(ctx): State<Arc<Ctx>>) -> Json<proto::Hardware> {
	let graph_root = ctx.podman().graph_root().await.ok().flatten();
	Json(crate::hardware::collect(graph_root.as_deref(), &ctx.data_dir).await)
}

async fn stats(State(ctx): State<Arc<Ctx>>) -> Json<proto::Stats> {
	let podman = ctx.podman();
	let graph_root = podman.graph_root().await.ok().flatten();
	Json(crate::stats::collect(graph_root.as_deref(), &ctx.data_dir, &podman).await)
}

#[derive(Deserialize)]
struct EventsQuery {
	/// Unix seconds, inclusive.
	since: i64,
	/// Unix seconds; a window longer than a day is cut to the last day.
	until: i64,
}

/// Longest window one question covers; the control plane asks every few seconds.
const MAX_EVENT_WINDOW_SECS: i64 = 86_400;

/// Restarts, OOM kills and crashes of podkit containers in a window.
async fn events(
	State(ctx): State<Arc<Ctx>>,
	Query(q): Query<EventsQuery>,
) -> Result<Json<Vec<proto::ContainerEvent>>, ApiError> {
	let since = q.since.max(q.until - MAX_EVENT_WINDOW_SECS);
	crate::events::between(&ctx.podman(), since, q.until)
		.await
		.map(Json)
		.map_err(|e| ApiError::podman("could not read container events", &e))
}

/// Connections, size and activity of database containers. A database that does not answer is
/// left out of the reply.
async fn db_stats(
	State(ctx): State<Arc<Ctx>>,
	Json(req): Json<proto::DbStatsRequest>,
) -> Json<Vec<proto::DbStat>> {
	Json(crate::dbstats::collect(&ctx.podman(), &req.targets).await)
}

/// One request line for the firewall helper and its answer line, carried unread. A server
/// without the helper is answered as `not_installed`.
async fn firewall_route(body: Bytes) -> Result<Response, ApiError> {
	let answer = crate::firewall::relay(&body)
		.await
		.map_err(|e| ApiError::new(StatusCode::BAD_GATEWAY, e))?;
	Ok(([(header::CONTENT_TYPE, "application/json")], answer).into_response())
}

/// Searches the stored container logs; see [`crate::logstore`].
async fn logs_search(
	State(ctx): State<Arc<Ctx>>,
	Json(req): Json<proto::LogSearchRequest>,
) -> Result<Json<proto::LogSearchResult>, ApiError> {
	crate::logstore::for_dir(&ctx.data_dir)
		.search(req)
		.await
		.map(Json)
		.map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e.to_string()))
}

/// How long the logs are kept and where they are forwarded.
async fn logs_config(
	State(ctx): State<Arc<Ctx>>,
	Json(config): Json<proto::LogConfig>,
) -> Result<StatusCode, ApiError> {
	crate::logstore::for_dir(&ctx.data_dir)
		.set_config(config)
		.map(|()| StatusCode::NO_CONTENT)
		.map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e.to_string()))
}

async fn logs_status(State(ctx): State<Arc<Ctx>>) -> Json<proto::LogStatus> {
	Json(crate::logstore::for_dir(&ctx.data_dir).status())
}

/// Which applications have a request log; see [`crate::requestlog`].
async fn requests_config(
	State(ctx): State<Arc<Ctx>>,
	Json(config): Json<proto::requests::RequestLogConfig>,
) -> Result<Json<proto::requests::RequestLogStatus>, ApiError> {
	let store = crate::requestlog::for_dir(&ctx.data_dir);
	tokio::task::spawn_blocking(move || store.set_config(config))
		.await
		.map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
		.map(Json)
		.map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e.to_string()))
}

async fn requests_search(
	State(ctx): State<Arc<Ctx>>,
	Json(req): Json<proto::requests::RequestSearchRequest>,
) -> Result<Json<proto::requests::RequestSearchResult>, ApiError> {
	let store = crate::requestlog::for_dir(&ctx.data_dir);
	tokio::task::spawn_blocking(move || store.search(&req))
		.await
		.map(Json)
		.map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

async fn deploy_route(State(ctx): State<Arc<Ctx>>, Json(spec): Json<DeploySpec>) -> Response {
	ndjson(move |tx| deploy::run(ctx, spec, tx))
}

#[derive(Deserialize)]
struct ListQuery {
	prefix: Option<String>,
}

fn container_state(state: Option<ContainerSummaryStateEnum>) -> ContainerState {
	match state {
		Some(ContainerSummaryStateEnum::CREATED) => ContainerState::Created,
		Some(ContainerSummaryStateEnum::RUNNING) => ContainerState::Running,
		Some(ContainerSummaryStateEnum::PAUSED) => ContainerState::Paused,
		Some(ContainerSummaryStateEnum::RESTARTING) => ContainerState::Restarting,
		Some(ContainerSummaryStateEnum::EXITED) => ContainerState::Exited,
		Some(ContainerSummaryStateEnum::DEAD) => ContainerState::Dead,
		_ => ContainerState::Unknown,
	}
}

async fn list_containers(
	State(ctx): State<Arc<Ctx>>,
	Query(query): Query<ListQuery>,
) -> Result<Json<Vec<ContainerInfo>>, ApiError> {
	let prefix = query.prefix.unwrap_or_else(|| DEFAULT_PREFIX.to_string());
	let podman = ctx.podman();
	let summaries = podman
		.list(&prefix)
		.await
		.map_err(|e| ApiError::podman("listing containers failed", &e))?;

	let asleep = crate::podgate_events::sleeping(&ctx.data_dir).await;
	let mut containers = Vec::with_capacity(summaries.len());
	for summary in &summaries {
		let (Some(id), Some(name)) = (&summary.id, summary_name(summary)) else {
			continue;
		};
		let state = container_state(summary.state);
		let exit_code = if matches!(state, ContainerState::Exited | ContainerState::Dead) {
			podman
				.inspect(id)
				.await
				.ok()
				.flatten()
				.and_then(|info| info.state)
				.and_then(|s| s.exit_code)
		} else {
			None
		};
		containers.push(ContainerInfo {
			id: id.clone(),
			name: name.to_string(),
			state,
			exit_code,
			gave_up: ctx.supervisor.is_gave_up(name).await,
			sleeping: state != ContainerState::Running && asleep.contains(name),
		});
	}
	Ok(Json(containers))
}

#[derive(Deserialize)]
struct PodgateEventsQuery {
	#[serde(default)]
	after: u64,
}

/// What podgate's event feed made this agent do, after `after` (`docs/sleep.md`). `410` when
/// `after` is older than the log keeps: read from the newest event instead.
async fn podgate_events(Query(query): Query<PodgateEventsQuery>) -> Response {
	match crate::podgate_events::log().after(query.after) {
		Ok(events) => Json(events).into_response(),
		Err(gone) => (StatusCode::GONE, Json(gone)).into_response(),
	}
}

/// The container's name for a name-or-id; `None` when it does not exist.
async fn resolve_name(podman: &Podman, id: &str) -> Result<Option<String>, ApiError> {
	let info = podman
		.inspect(id)
		.await
		.map_err(|e| ApiError::podman("inspect failed", &e))?;
	Ok(info.map(|i| {
		i.name
			.map_or_else(|| id.to_string(), |n| n.trim_start_matches('/').to_string())
	}))
}

async fn start_container(
	State(ctx): State<Arc<Ctx>>,
	Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
	check_ref(&id)?;
	let podman = ctx.podman();
	let name = resolve_name(&podman, &id)
		.await?
		.ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, format!("container {id} not found")))?;
	ctx.supervisor.add(&name).await;
	podman
		.start(&name)
		.await
		.map_err(|e| ApiError::podman("container start failed", &e))?;
	crate::podgate_events::forget(&ctx.data_dir, &name).await;
	Ok(StatusCode::NO_CONTENT)
}

async fn stop_container(
	State(ctx): State<Arc<Ctx>>,
	Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
	check_ref(&id)?;
	let podman = ctx.podman();
	let Some(name) = resolve_name(&podman, &id).await? else {
		ctx.supervisor.remove(&id).await;
		return Ok(StatusCode::NO_CONTENT);
	};
	// Out of the desired set first, or the supervisor would restart it.
	ctx.supervisor.remove(&name).await;
	// Stopped on purpose, even when it already sleeps: a request must not wake it.
	crate::podgate_events::forget(&ctx.data_dir, &name).await;
	podman
		.stop(&name)
		.await
		.map_err(|e| ApiError::podman("container stop failed", &e))?;
	Ok(StatusCode::NO_CONTENT)
}

/// Health and state of one container, for stacks that wait on a dependency's
/// health check.
async fn container_health(
	State(ctx): State<Arc<Ctx>>,
	Path(id): Path<String>,
) -> Result<Json<proto::ContainerHealth>, ApiError> {
	check_ref(&id)?;
	let info = ctx
		.podman()
		.inspect(&id)
		.await
		.map_err(|e| ApiError::podman("inspect failed", &e))?
		.ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, format!("container {id} not found")))?;
	Ok(Json(health_response(&ctx, &id, &info).await))
}

async fn health_response(
	ctx: &Ctx,
	id: &str,
	info: &bollard::models::ContainerInspectResponse,
) -> proto::ContainerHealth {
	use bollard::models::ContainerStateStatusEnum as Status;
	let name = info
		.name
		.as_deref()
		.map_or_else(|| id.to_string(), |n| n.trim_start_matches('/').to_string());
	let state = info.state.as_ref();
	let container_state = match state.and_then(|s| s.status) {
		Some(Status::CREATED) => ContainerState::Created,
		Some(Status::RUNNING) => ContainerState::Running,
		Some(Status::PAUSED) => ContainerState::Paused,
		Some(Status::RESTARTING) => ContainerState::Restarting,
		Some(Status::EXITED) => ContainerState::Exited,
		Some(Status::DEAD) => ContainerState::Dead,
		_ => ContainerState::Unknown,
	};
	proto::ContainerHealth {
		id: info.id.clone().unwrap_or_else(|| id.to_string()),
		state: container_state,
		exit_code: matches!(
			container_state,
			ContainerState::Exited | ContainerState::Dead
		)
		.then(|| state.and_then(|s| s.exit_code))
		.flatten(),
		health: crate::podman::health_of(info),
		gave_up: ctx.supervisor.is_gave_up(&name).await,
		restarts: ctx.supervisor.recent_failures(&name).await,
		name,
	}
}

/// Removes a network podkit created. Podman refuses (409) while containers
/// other than the proxy are on it; an imported network is never removed by the agent.
async fn delete_network(
	State(ctx): State<Arc<Ctx>>,
	Path(name): Path<String>,
) -> Result<StatusCode, ApiError> {
	check_ref(&name)?;
	if !crate::networks::is_managed(&name) {
		return Err(ApiError::new(
			StatusCode::BAD_REQUEST,
			format!("{name:?} is not a podkit network"),
		));
	}
	let podman = ctx.podman();
	// The proxy joins networks and never leaves one on its own; it goes only now, and only when
	// nothing else is on the network.
	crate::ingress::release_network(&podman, &name)
		.await
		.map_err(|e| ApiError::podman(&format!("removing network {name} failed"), &e))?;
	if let Err(e) = podman.remove_network(&name).await {
		if network_in_use(&e) {
			return Err(ApiError::new(
				StatusCode::CONFLICT,
				network_in_use_message(&podman, &name).await,
			));
		}
		return Err(ApiError::podman(
			&format!("removing network {name} failed"),
			&e,
		));
	}
	Ok(StatusCode::NO_CONTENT)
}

/// Podman refuses to remove a network a container is on, with a 500 ("has associated
/// containers", "network is being used") and not a 409; it does so for a stopped or created
/// container too.
fn network_in_use(e: &PodmanError) -> bool {
	let message = e.to_string();
	e.status() == Some(409)
		|| message.contains("associated containers")
		|| message.contains("is being used")
}

/// Says which containers hold `name`, stopped ones too, when Podman will tell.
async fn network_in_use_message(podman: &Podman, name: &str) -> String {
	let containers = podman.network_members(name).await.unwrap_or_default();
	if containers.is_empty() {
		format!("network {name} still has containers on it")
	} else {
		format!(
			"network {name} still has containers on it: {}",
			containers.join(", ")
		)
	}
}

/// How many connections are open to the proxy; the control plane waits for none before it
/// removes a network, which resets them.
async fn ingress_connections(State(ctx): State<Arc<Ctx>>) -> Json<proto::IngressConnections> {
	Json(proto::IngressConnections {
		open: crate::ingress::open_connections(&ctx.podman()).await,
	})
}

async fn list_networks(
	State(ctx): State<Arc<Ctx>>,
) -> Result<Json<Vec<proto::NetworkInfo>>, ApiError> {
	ctx.podman()
		.list_networks()
		.await
		.map(Json)
		.map_err(|e| ApiError::podman("listing networks failed", &e))
}

async fn get_network(
	State(ctx): State<Arc<Ctx>>,
	Path(name): Path<String>,
) -> Result<Json<proto::NetworkInfo>, ApiError> {
	check_ref(&name)?;
	ctx.podman()
		.inspect_network(&name)
		.await
		.map_err(|e| ApiError::podman("inspecting the network failed", &e))?
		.map(Json)
		.ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, format!("network {name} not found")))
}

async fn create_network(
	State(ctx): State<Arc<Ctx>>,
	Json(req): Json<proto::NetworkCreate>,
) -> Result<(StatusCode, Json<proto::NetworkInfo>), ApiError> {
	if !crate::networks::is_managed(&req.name) {
		return Err(ApiError::new(
			StatusCode::BAD_REQUEST,
			format!("invalid network name {:?}", req.name),
		));
	}
	let podman = ctx.podman();
	podman
		.create_network(&req.name, req.internal)
		.await
		.map_err(|e| ApiError::podman("creating the network failed", &e))?;
	let info = podman
		.inspect_network(&req.name)
		.await
		.map_err(|e| ApiError::podman("inspecting the network failed", &e))?
		.ok_or_else(|| {
			ApiError::new(
				StatusCode::INTERNAL_SERVER_ERROR,
				"the network did not appear",
			)
		})?;
	Ok((StatusCode::CREATED, Json(info)))
}

/// A podkit container: only those may be moved between networks.
fn check_member(req: &proto::NetworkMember) -> Result<(), ApiError> {
	check_ref(&req.container)?;
	if !req.container.starts_with(DEFAULT_PREFIX) {
		return Err(ApiError::new(
			StatusCode::BAD_REQUEST,
			format!("{:?} is not a podkit container", req.container),
		));
	}
	Ok(())
}

async fn connect_network(
	State(ctx): State<Arc<Ctx>>,
	Path(name): Path<String>,
	Json(req): Json<proto::NetworkMember>,
) -> Result<StatusCode, ApiError> {
	check_ref(&name)?;
	check_member(&req)?;
	if !crate::networks::valid_member_network(&name)
		|| req.aliases.iter().any(|a| !deploy_valid_alias(a))
	{
		return Err(ApiError::new(
			StatusCode::BAD_REQUEST,
			format!("cannot connect to network {name:?}"),
		));
	}
	ctx.podman()
		.connect_network(&name, &req.container, &req.aliases)
		.await
		.map_err(|e| ApiError::podman(&format!("joining network {name} failed"), &e))?;
	deploy::sync_ingress_networks(&ctx.podman()).await;
	// Traefik does not notice a container changing networks.
	if let Err(e) = crate::ingress::refresh(&ctx.podman()).await {
		tracing::warn!(error = %e, "refreshing Traefik's routes failed");
	}
	Ok(StatusCode::NO_CONTENT)
}

async fn disconnect_network(
	State(ctx): State<Arc<Ctx>>,
	Path(name): Path<String>,
	Json(req): Json<proto::NetworkMember>,
) -> Result<StatusCode, ApiError> {
	check_ref(&name)?;
	check_member(&req)?;
	// The system network is left too, by `migrate`; the host's own never.
	if !crate::networks::valid_member_network(&name) && name != proto::SYSTEM_NETWORK {
		return Err(ApiError::new(
			StatusCode::BAD_REQUEST,
			format!("cannot leave network {name:?}"),
		));
	}
	if name == proto::SYSTEM_NETWORK {
		crate::ingress::route_off_system_network(&ctx.podman(), &req.container).await;
	}
	ctx.podman()
		.disconnect_network(&name, &req.container)
		.await
		.map_err(|e| ApiError::podman(&format!("leaving network {name} failed"), &e))?;
	deploy::sync_ingress_networks(&ctx.podman()).await;
	// Traefik does not notice a container changing networks.
	if let Err(e) = crate::ingress::refresh(&ctx.podman()).await {
		tracing::warn!(error = %e, "refreshing Traefik's routes failed");
	}
	Ok(StatusCode::NO_CONTENT)
}

fn deploy_valid_alias(alias: &str) -> bool {
	!alias.is_empty()
		&& alias
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

#[derive(Deserialize)]
struct LogsQuery {
	tail: Option<u32>,
	follow: Option<bool>,
}

#[derive(Deserialize)]
struct TerminalQuery {
	cols: Option<u16>,
	rows: Option<u16>,
}

impl From<HostError> for ApiError {
	fn from(e: HostError) -> Self {
		let status = match &e {
			HostError::NotAnId => StatusCode::BAD_REQUEST,
			HostError::NotFound => StatusCode::NOT_FOUND,
			HostError::Managed => StatusCode::CONFLICT,
			HostError::Podman(e) => return Self::podman("podman failed", e),
		};
		Self::new(status, e.to_string())
	}
}

async fn host_list(State(ctx): State<Arc<Ctx>>) -> Result<Json<HostContainers>, ApiError> {
	Ok(Json(host::list(&ctx.podman(), &host::host_of(&ctx)).await?))
}

#[derive(Deserialize)]
struct RevealQuery {
	#[serde(default)]
	reveal: bool,
}

async fn host_inspect(
	State(ctx): State<Arc<Ctx>>,
	Path(id): Path<String>,
	Query(query): Query<RevealQuery>,
) -> Result<Json<HostInspect>, ApiError> {
	Ok(Json(
		host::inspect(&ctx.podman(), &host::host_of(&ctx), &id, query.reveal).await?,
	))
}

async fn host_action(
	State(ctx): State<Arc<Ctx>>,
	Path((id, action)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
	let action = HostAction::parse(&action)
		.ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "no such action"))?;
	host::act(&ctx.podman(), &host::host_of(&ctx), &id, action).await?;
	Ok(StatusCode::NO_CONTENT)
}

async fn host_logs(
	State(ctx): State<Arc<Ctx>>,
	Path(id): Path<String>,
	Query(query): Query<LogsQuery>,
) -> Result<Response, ApiError> {
	let podman = ctx.podman();
	host::unmanaged(&podman, &host::host_of(&ctx), &id).await?;
	let follow = query.follow.unwrap_or(false);
	Ok(ndjson(move |tx| {
		stream_logs(podman, id, query.tail, follow, tx)
	}))
}

async fn host_terminal(
	State(ctx): State<Arc<Ctx>>,
	Path(id): Path<String>,
	Query(query): Query<TerminalQuery>,
	ws: WebSocketUpgrade,
) -> Result<Response, ApiError> {
	let podman = ctx.podman();
	host::unmanaged(&podman, &host::host_of(&ctx), &id).await?;
	open_terminal(podman, &id, &query, ws).await
}

async fn host_reclaimable(
	State(ctx): State<Arc<Ctx>>,
	Json(req): Json<ReclaimableRequest>,
) -> Result<Json<Reclaimable>, ApiError> {
	Ok(Json(
		host::reclaimable(&ctx.podman(), &req.keep_images).await?,
	))
}

async fn host_prune(
	State(ctx): State<Arc<Ctx>>,
	Json(req): Json<PruneRequest>,
) -> Result<Json<Pruned>, ApiError> {
	Ok(Json(host::prune(&ctx.podman(), &req).await?))
}

async fn open_terminal(
	podman: Podman,
	id: &str,
	query: &TerminalQuery,
	ws: WebSocketUpgrade,
) -> Result<Response, ApiError> {
	let exec = crate::terminal::prepare(&podman, id)
		.await
		.map_err(|e| ApiError::podman("terminal failed", &e))?;
	let size = crate::terminal::clamp_size(query.cols, query.rows);
	Ok(ws.on_upgrade(move |socket| crate::terminal::serve(podman, exec, size, socket)))
}

/// An interactive shell in the container over a WebSocket (see [`crate::terminal`]). The
/// exec is created before the upgrade, so a missing or stopped container is an ordinary
/// 404 or 409 answer.
async fn container_terminal(
	State(ctx): State<Arc<Ctx>>,
	Path(id): Path<String>,
	Query(query): Query<TerminalQuery>,
	ws: WebSocketUpgrade,
) -> Result<Response, ApiError> {
	check_ref(&id)?;
	let podman = ctx.podman();
	// A sandbox's shell, as its commands, needs the sandbox's network limits in force.
	if id.starts_with(SANDBOX_PREFIX) {
		crate::sandbox::ready(&podman, &id)
			.await
			.map_err(ApiError::from)?;
	}
	open_terminal(podman, &id, &query, ws).await
}

/// A command in the container over a WebSocket (see [`crate::terminal::serve_exec`]).
async fn container_command(
	State(ctx): State<Arc<Ctx>>,
	Path(id): Path<String>,
	Query(query): Query<TerminalQuery>,
	ws: WebSocketUpgrade,
) -> Result<Response, ApiError> {
	check_ref(&id)?;
	let podman = ctx.podman();
	let size = crate::terminal::clamp_size(query.cols, query.rows);
	Ok(ws.on_upgrade(move |socket| crate::terminal::serve_exec(podman, id, size, socket)))
}

async fn container_logs(
	State(ctx): State<Arc<Ctx>>,
	Path(id): Path<String>,
	Query(query): Query<LogsQuery>,
) -> Result<Response, ApiError> {
	check_ref(&id)?;
	let podman = ctx.podman();
	if resolve_name(&podman, &id).await?.is_none() {
		return Err(ApiError::new(
			StatusCode::NOT_FOUND,
			format!("container {id} not found"),
		));
	}
	let follow = query.follow.unwrap_or(false);
	Ok(ndjson(move |tx| {
		stream_logs(podman, id, query.tail, follow, tx)
	}))
}

async fn stream_logs(
	podman: Podman,
	id: String,
	tail: Option<u32>,
	follow: bool,
	tx: mpsc::Sender<Event>,
) {
	let mut logs = std::pin::pin!(podman.logs(&id, tail, follow));
	while let Some(item) = logs.next().await {
		let output = match item {
			Ok(output) => output,
			Err(e) => {
				let _ = tx
					.send(Event::Failed {
						message: e.to_string(),
					})
					.await;
				return;
			}
		};
		let stream = match output {
			LogOutput::StdErr { .. } => Stream::Stderr,
			_ => Stream::Stdout,
		};
		for line in String::from_utf8_lossy(output.as_ref()).lines() {
			let event = Event::Log {
				stream,
				line: line.to_string(),
			};
			if tx.send(event).await.is_err() {
				return;
			}
		}
	}
	let _ = tx.send(Event::Done).await;
}

async fn delete_service(
	State(ctx): State<Arc<Ctx>>,
	Path(service): Path<String>,
) -> Result<StatusCode, ApiError> {
	check_ref(&service)?;
	let podman = ctx.podman();

	let containers = podman
		.service_containers(&service)
		.await
		.map_err(|e| ApiError::podman("listing containers failed", &e))?;
	for name in containers.iter().filter_map(summary_name) {
		ctx.supervisor.remove(name).await;
		crate::podgate_events::forget(&ctx.data_dir, name).await;
		podman
			.remove(name)
			.await
			.map_err(|e| ApiError::podman(&format!("removing {name} failed"), &e))?;
	}
	deploy::sync_ingress_networks(&podman).await;
	// The files mounted into the service may hold passwords; they go with its containers.
	if let Err(e) = tokio::fs::remove_dir_all(ctx.data_dir.join("stack-files").join(&service)).await
		&& e.kind() != std::io::ErrorKind::NotFound
	{
		warn!(service, error = %e, "removing mounted files failed");
	}

	match podman.service_images(&service).await {
		Ok(images) => {
			for tag in images.iter().flat_map(|i| &i.repo_tags) {
				if tag.starts_with(&format!("podkit-{service}:"))
					&& let Err(e) = podman.remove_image(tag).await
				{
					warn!(image = %tag, error = %e, "image removal failed");
				}
			}
		}
		Err(e) => warn!(service, error = %e, "listing images failed"),
	}
	Ok(StatusCode::NO_CONTENT)
}

#[derive(serde::Deserialize)]
pub(crate) struct DeleteVolumeQuery {
	/// Answer `409` with [`proto::VOLUME_KEPT`] for a volume a database has served from.
	pub(crate) unless: Option<crate::upgrade::Unless>,
}

fn record_failed(e: &std::io::Error) -> ApiError {
	ApiError::new(
		StatusCode::INTERNAL_SERVER_ERROR,
		format!("the record of served volumes: {e}"),
	)
}

pub(crate) async fn delete_volume(
	State(ctx): State<Arc<Ctx>>,
	Path(name): Path<String>,
	Query(query): Query<DeleteVolumeQuery>,
) -> Result<StatusCode, ApiError> {
	check_ref(&name)?;
	if let Some(unless) = query.unless
		&& crate::upgrade::keeps(&ctx.data_dir, &name, unless)
			.await
			.map_err(|e| record_failed(&e))?
	{
		return Err(ApiError::new(StatusCode::CONFLICT, proto::VOLUME_KEPT));
	}
	match ctx.podman().remove_volume(&name).await {
		Ok(()) => {}
		Err(e) if e.is_not_found() => {}
		Err(e) => {
			return Err(ApiError::podman(
				&format!("removing volume {name} failed"),
				&e,
			));
		}
	}
	crate::upgrade::forget_served(&ctx.data_dir, &name)
		.await
		.map_err(|e| record_failed(&e))?;
	Ok(StatusCode::NO_CONTENT)
}

#[derive(serde::Deserialize)]
struct VolumeQuery {
	volume: String,
}

async fn database_upgrade_volumes(
	State(ctx): State<Arc<Ctx>>,
	Path(database): Path<i64>,
	Query(query): Query<VolumeQuery>,
) -> Result<Json<proto::DatabaseVolumes>, ApiError> {
	check_ref(&query.volume)?;
	Ok(Json(proto::DatabaseVolumes {
		served: crate::upgrade::served(&ctx.data_dir, database)
			.await
			.map_err(|e| record_failed(&e))?,
		exists: ctx
			.podman()
			.volume_exists(&query.volume)
			.await
			.map_err(|e| ApiError::podman("cannot look up the volume", &e))?,
	}))
}

/// Runs [`crate::ingress::ensure`] on its own task: a caller that gives up (a dashboard served by
/// the proxy being replaced loses its connection with it) must not stop a switch halfway.
async fn set_up_ingress(ctx: Arc<Ctx>, ingress: proto::Ingress) -> Result<(), ApiError> {
	tokio::spawn(async move {
		crate::ingress::ensure(
			&ctx.podman(),
			&ctx.supervisor,
			&ingress,
			&ctx.podman_socket,
			&ctx.data_dir,
		)
		.await
	})
	.await
	.map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
	.map(drop)
	.map_err(|e| ApiError::podman("ingress setup failed", &e))
}

#[derive(serde::Deserialize)]
struct EnsureQuery {
	/// Answer `409` instead of waiting when another setup runs: the caller repeats the call
	/// on a timer and has no use for a queue of them.
	#[serde(default)]
	if_idle: bool,
}

/// Makes sure the chosen proxy runs with the current configuration (one of an
/// older agent is replaced, the other proxy removed) and sits on the networks of the routed containers.
async fn ensure_ingress(
	State(ctx): State<Arc<Ctx>>,
	Query(query): Query<EnsureQuery>,
	Json(ingress): Json<proto::Ingress>,
) -> Result<StatusCode, ApiError> {
	if query.if_idle && crate::ingress::setup_running() {
		return Err(ApiError::new(
			StatusCode::CONFLICT,
			proto::INGRESS_SETUP_BUSY,
		));
	}
	set_up_ingress(ctx, ingress).await?;
	Ok(StatusCode::NO_CONTENT)
}

/// Replaces the routes this server's Traefik serves for applications that run elsewhere. The
/// whole table every time: a push that changes nothing leaves Traefik alone.
async fn put_remote_routes(
	State(ctx): State<Arc<Ctx>>,
	Json(table): Json<proto::RemoteRoutes>,
) -> Result<StatusCode, ApiError> {
	let rendered = crate::remote_routes::render(&table)
		.map_err(|m| ApiError::new(StatusCode::BAD_REQUEST, m))?;
	crate::remote_routes::write(&ctx.data_dir, &rendered.text)
		.await
		.map_err(|e| {
			ApiError::new(
				StatusCode::INTERNAL_SERVER_ERROR,
				format!("writing the remote routes failed: {e}"),
			)
		})?;
	set_up_ingress(ctx, table.ingress).await?;
	Ok(StatusCode::NO_CONTENT)
}

/// Keeps the tunnel token and runs `cloudflared` with it. Traefik gets its `tunnel` entrypoint
/// with the next deploy that routes a tunnel host.
async fn put_tunnel(
	State(ctx): State<Arc<Ctx>>,
	Json(creds): Json<proto::TunnelCredentials>,
) -> Result<StatusCode, ApiError> {
	let data_dir = ctx.data_dir.clone();
	tokio::task::spawn_blocking(move || crate::tunnel::put(&data_dir, &creds))
		.await
		.map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
		.map_err(|e| {
			let status = if e.kind() == std::io::ErrorKind::InvalidInput {
				StatusCode::BAD_REQUEST
			} else {
				StatusCode::INTERNAL_SERVER_ERROR
			};
			ApiError::new(status, format!("tunnel: {e}"))
		})?;
	crate::tunnel::ensure_running(&ctx.podman(), &ctx.supervisor, &ctx.data_dir)
		.await
		.map_err(|m| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, m))?;
	Ok(StatusCode::NO_CONTENT)
}

/// Whether this server holds a tunnel token, for the control plane to send it again when not.
async fn get_tunnel(State(ctx): State<Arc<Ctx>>) -> Result<Json<proto::TunnelHeld>, ApiError> {
	crate::tunnel::present(&ctx.data_dir)
		.await
		.map(|held| Json(proto::TunnelHeld { held }))
		.map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

async fn delete_tunnel(State(ctx): State<Arc<Ctx>>) -> Result<StatusCode, ApiError> {
	crate::tunnel::stop(&ctx.podman(), &ctx.supervisor, &ctx.data_dir)
		.await
		.map(|()| StatusCode::NO_CONTENT)
		.map_err(|m| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, m))
}

async fn probe_route(
	State(ctx): State<Arc<Ctx>>,
	Json(req): Json<proto::ProbeRequest>,
) -> Result<Json<proto::ProbeResponse>, ApiError> {
	check_ref(&req.container_id)?;
	crate::probe::validate(&req).map_err(|m| ApiError::new(StatusCode::BAD_REQUEST, m))?;
	let _permit = crate::busy::take(&crate::busy::PROBES)
		.ok_or_else(|| ApiError::new(StatusCode::TOO_MANY_REQUESTS, crate::busy::MESSAGE))?;
	crate::probe::run(&ctx.podman(), &req)
		.await
		.map(Json)
		.map_err(|m| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, m))
}

async fn registry_login_route(
	State(ctx): State<Arc<Ctx>>,
	Json(req): Json<proto::RegistryLogin>,
) -> Result<Json<proto::RegistryLoginResult>, ApiError> {
	if req.server.is_empty()
		|| req.server.len() > 255
		|| !req
			.server
			.chars()
			.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'))
	{
		return Err(ApiError::new(
			StatusCode::BAD_REQUEST,
			"invalid registry host",
		));
	}
	Ok(Json(crate::registry::check(&ctx.http, &req).await))
}

/// Which manifest an image tag names at its registry now, and the digests of the image the
/// application runs, for image auto-update. Nothing is pulled.
async fn image_digest_route(
	State(ctx): State<Arc<Ctx>>,
	Json(req): Json<proto::ImageDigestRequest>,
) -> Result<Json<proto::ImageDigestResult>, ApiError> {
	if req.reference.len() > 512 || req.local.as_ref().is_some_and(|l| l.len() > 512) {
		return Err(ApiError::new(
			StatusCode::BAD_REQUEST,
			"image reference too long",
		));
	}
	let digest = crate::registry::remote_digest(&ctx.http, &req)
		.await
		.map_err(|m| ApiError::new(StatusCode::BAD_GATEWAY, m))?;
	let mut local_digests = Vec::new();
	if let Some(local) = req.local.as_deref() {
		// The running image may be gone from the store; that only means nothing is known.
		if let Ok(Some(image)) = ctx.podman().inspect_image(local).await {
			local_digests = crate::registry::digests_of(&image.repo_digests.unwrap_or_default());
		}
		for d in crate::registry::digests_of(std::slice::from_ref(&local.to_owned())) {
			if !local_digests.contains(&d) {
				local_digests.push(d);
			}
		}
	}
	Ok(Json(proto::ImageDigestResult {
		digest,
		local_digests,
	}))
}

async fn scan_resolve_route(
	State(ctx): State<Arc<Ctx>>,
	Json(req): Json<proto::ScanResolveRequest>,
) -> Result<Json<proto::ScanResolveResponse>, ApiError> {
	crate::scan::resolve(&ctx.podman(), &req.image)
		.await
		.map(|image_id| Json(proto::ScanResolveResponse { image_id }))
		.map_err(|e| scan_error(&e))
}

async fn scan_route(
	State(ctx): State<Arc<Ctx>>,
	Json(req): Json<proto::ScanRequest>,
) -> Result<Json<proto::ScanResult>, ApiError> {
	let config = crate::scan::ScanConfig::new(&ctx.data_dir);
	crate::scan::run(&ctx.podman(), &config, &req)
		.await
		.map(Json)
		.map_err(|e| scan_error(&e))
}

fn scan_error(e: &crate::scan::ScanError) -> ApiError {
	use crate::scan::ScanError;
	let status = match *e {
		ScanError::ImageMissing(_) => StatusCode::NOT_FOUND,
		ScanError::Invalid(_) => StatusCode::BAD_REQUEST,
		ScanError::Failed(_) => StatusCode::INTERNAL_SERVER_ERROR,
	};
	ApiError::new(status, e.to_string())
}

async fn model_download_route(
	State(ctx): State<Arc<Ctx>>,
	Json(req): Json<proto::ModelDownloadRequest>,
) -> Response {
	ndjson(move |tx| crate::model_download::run(ctx, req, tx))
}

async fn backup_dump(State(ctx): State<Arc<Ctx>>, Json(req): Json<DumpRequest>) -> Response {
	ndjson(move |tx| backup::dump(ctx, req, tx))
}

async fn backup_upload(State(ctx): State<Arc<Ctx>>, Json(req): Json<UploadRequest>) -> Response {
	ndjson(move |tx| backup::upload(ctx, req, tx))
}

async fn backup_restore(State(ctx): State<Arc<Ctx>>, Json(req): Json<RestoreRequest>) -> Response {
	ndjson(move |tx| backup::restore(ctx, req, tx))
}

async fn backup_count(
	State(ctx): State<Arc<Ctx>>,
	Json(req): Json<proto::CountRequest>,
) -> Response {
	ndjson(move |tx| crate::drill::count(ctx, req, tx))
}

async fn pitr_wal(
	State(ctx): State<Arc<Ctx>>,
	Path(container): Path<String>,
) -> Result<Json<proto::WalList>, ApiError> {
	check_ref(&container)?;
	crate::pitr::wal_list(&ctx, &container)
		.await
		.map(Json)
		.map_err(|e| ApiError::new(StatusCode::BAD_GATEWAY, e))
}

async fn pitr_ship(
	State(ctx): State<Arc<Ctx>>,
	Path(container): Path<String>,
	Json(req): Json<proto::WalShipRequest>,
) -> Result<Json<proto::WalShipped>, ApiError> {
	check_ref(&container)?;
	Ok(Json(crate::pitr::wal_ship(&ctx, &container, req).await))
}

async fn pitr_base(
	State(ctx): State<Arc<Ctx>>,
	Path(container): Path<String>,
	Json(req): Json<proto::PitrBaseRequest>,
) -> Result<Response, ApiError> {
	check_ref(&container)?;
	Ok(ndjson(move |tx| crate::pitr::base(ctx, container, req, tx)))
}

async fn pitr_finish(
	State(ctx): State<Arc<Ctx>>,
	Path(container): Path<String>,
	Json(req): Json<proto::PitrFinishRequest>,
) -> Result<Response, ApiError> {
	check_ref(&container)?;
	Ok(ndjson(move |tx| {
		crate::pitr::finish(ctx, container, req, tx)
	}))
}

async fn pitr_restore(
	State(ctx): State<Arc<Ctx>>,
	Json(req): Json<proto::PitrRestoreRequest>,
) -> Response {
	ndjson(move |tx| crate::pitr::restore(ctx, req, tx))
}

async fn pitr_relax(
	State(ctx): State<Arc<Ctx>>,
	Json(req): Json<proto::PitrRelaxRequest>,
) -> Response {
	ndjson(move |tx| crate::pitr::relax(ctx, req, tx))
}

async fn database_upgrade(
	State(ctx): State<Arc<Ctx>>,
	Json(req): Json<proto::UpgradeRunRequest>,
) -> Response {
	ndjson(move |tx| crate::upgrade::run(ctx, req, tx))
}

async fn database_upgrade_probe(
	State(ctx): State<Arc<Ctx>>,
	Json(req): Json<proto::UpgradeProbeRequest>,
) -> Result<Json<proto::UpgradeProbe>, ApiError> {
	check_ref(&req.container)?;
	crate::upgrade::probe(&ctx, &req)
		.await
		.map(Json)
		.map_err(|m| ApiError::new(StatusCode::CONFLICT, m))
}

async fn database_upgrade_clear(
	State(ctx): State<Arc<Ctx>>,
	Path(database): Path<i64>,
) -> Result<StatusCode, ApiError> {
	crate::upgrade::clear(&ctx.podman(), database)
		.await
		.map_err(|m| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, m))?;
	Ok(StatusCode::NO_CONTENT)
}

async fn backup_drill(
	State(ctx): State<Arc<Ctx>>,
	Json(req): Json<proto::DrillRequest>,
) -> Response {
	ndjson(move |tx| crate::drill::drill(ctx, req, tx))
}

async fn cron_run(State(ctx): State<Arc<Ctx>>, Json(req): Json<proto::CronRunRequest>) -> Response {
	ndjson(move |tx| crate::cron::run(ctx, req, tx))
}

async fn volume_dump(State(ctx): State<Arc<Ctx>>, Json(req): Json<VolumeDumpRequest>) -> Response {
	ndjson(move |tx| crate::volume_backup::dump(ctx, req, tx))
}

async fn volume_upload(
	State(ctx): State<Arc<Ctx>>,
	Json(req): Json<UploadPartsRequest>,
) -> Response {
	ndjson(move |tx| crate::volume_backup::upload_parts(ctx, req, tx))
}

async fn volume_restore(
	State(ctx): State<Arc<Ctx>>,
	Json(req): Json<VolumeRestoreRequest>,
) -> Response {
	ndjson(move |tx| crate::volume_backup::restore(ctx, req, tx))
}

fn bundle_path(ctx: &Ctx, path: &str) -> Result<std::path::PathBuf, ApiError> {
	crate::bundle::staged(ctx, path).map_err(|m| ApiError::new(StatusCode::BAD_REQUEST, m))
}

async fn bundle_measure(
	State(ctx): State<Arc<Ctx>>,
	Json(req): Json<proto::bundle::StagedPath>,
) -> Result<Json<proto::bundle::StagedFile>, ApiError> {
	let path = bundle_path(&ctx, &req.path)?;
	crate::bundle::touch(&path);
	// Made by this agent from its own volume or database: nothing to bound.
	tokio::task::spawn_blocking(move || crate::bundle::measure(&path, u64::MAX))
		.await
		.map_err(std::io::Error::other)
		.and_then(|r| r)
		.map(Json)
		.map_err(|e| {
			ApiError::new(
				StatusCode::INTERNAL_SERVER_ERROR,
				format!("could not measure the file: {e}"),
			)
		})
}

async fn bundle_read(
	State(ctx): State<Arc<Ctx>>,
	Query(q): Query<proto::bundle::StagedPath>,
) -> Result<Response, ApiError> {
	let path = bundle_path(&ctx, &q.path)?;
	crate::bundle::touch(&path);
	let file = tokio::fs::File::open(path)
		.await
		.map_err(|_| ApiError::new(StatusCode::NOT_FOUND, "no such file"))?;
	Ok(Body::from_stream(tokio_util::io::ReaderStream::new(file)).into_response())
}

#[derive(Deserialize)]
struct BundleWrite {
	name: String,
	size: u64,
	raw_bytes: u64,
}

async fn bundle_write(
	State(ctx): State<Arc<Ctx>>,
	Query(q): Query<BundleWrite>,
	body: Body,
) -> Result<Json<proto::bundle::StagedFile>, ApiError> {
	crate::bundle::receive(&ctx, &q.name, q.size, q.raw_bytes, body.into_data_stream())
		.await
		.map(Json)
		.map_err(|m| ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, m))
}

async fn bundle_delete(
	State(ctx): State<Arc<Ctx>>,
	Query(q): Query<proto::bundle::StagedPath>,
) -> Result<Json<serde_json::Value>, ApiError> {
	let path = bundle_path(&ctx, &q.path)?;
	match tokio::fs::remove_file(path).await {
		Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(ApiError::new(
			StatusCode::INTERNAL_SERVER_ERROR,
			format!("could not remove the file: {e}"),
		)),
		_ => Ok(Json(serde_json::json!({}))),
	}
}

async fn bundle_restore_volume(
	State(ctx): State<Arc<Ctx>>,
	Json(req): Json<proto::bundle::RestoreStagedVolume>,
) -> Response {
	ndjson(move |tx| crate::bundle::restore_volume(ctx, req, tx))
}

async fn bundle_restore_database(
	State(ctx): State<Arc<Ctx>>,
	Json(req): Json<proto::bundle::RestoreStagedDatabase>,
) -> Response {
	ndjson(move |tx| crate::bundle::restore_database(ctx, req, tx))
}

async fn gateway_config(
	State(ctx): State<Arc<Ctx>>,
	Json(config): Json<proto::GatewayConfig>,
) -> Result<Json<serde_json::Value>, ApiError> {
	crate::gateway::sidecar::apply(&ctx.podman(), &ctx.supervisor, &ctx.data_dir, &config)
		.await
		.map(|()| Json(serde_json::json!({})))
		.map_err(|m| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, m))
}

async fn gateway_drain(State(ctx): State<Arc<Ctx>>) -> Json<Vec<proto::GatewayUsage>> {
	Json(crate::gateway::sidecar::drain_usage(&crate::gateway::sidecar::dir(&ctx.data_dir)).await)
}

/// The answer when a kind of helper request is at its bound.
fn busy() -> Response {
	ApiError::new(StatusCode::TOO_MANY_REQUESTS, crate::busy::MESSAGE).into_response()
}

async fn gateway_chat(
	State(ctx): State<Arc<Ctx>>,
	Json(req): Json<proto::GatewayChatRequest>,
) -> Response {
	if let Err(message) = crate::gateway::chat::validate(&req) {
		return ApiError::new(StatusCode::BAD_REQUEST, message).into_response();
	}
	let Some(permit) = crate::busy::take(&crate::busy::CHAT) else {
		return busy();
	};
	let podman = ctx.podman();
	ndjson(move |tx| async move {
		let _permit = permit;
		crate::gateway::chat::run(podman, req, tx).await;
	})
}

async fn gateway_mcp_tools(
	State(ctx): State<Arc<Ctx>>,
	Json(req): Json<proto::GatewayMcpToolsRequest>,
) -> Response {
	if let Err(message) = crate::gateway::mcp::validate(&req) {
		return ApiError::new(StatusCode::BAD_REQUEST, message).into_response();
	}
	let Some(permit) = crate::busy::take(&crate::busy::TOOLS) else {
		return busy();
	};
	let podman = ctx.podman();
	ndjson(move |tx| async move {
		let _permit = permit;
		crate::gateway::mcp::tools(podman, req, tx).await;
	})
}

/// How long an exec may take when the request names no limit.
const EXEC_DEFAULT_TIMEOUT_S: u32 = 20;
/// The longest an exec may take.
const EXEC_MAX_TIMEOUT_S: u32 = 60;

/// Whether `service` (a `podkit.service` label) is a tailnet sidecar, the only containers
/// the agent runs commands in on the server's behalf.
fn is_exec_service(service: Option<&str>) -> bool {
	service.is_some_and(|s| s.starts_with(proto::TAILSCALE_SERVICE_PREFIX))
}

/// Runs a command in a tailnet sidecar: `tailscale status` to learn the node's name, and
/// `tailscale logout` before the sidecar is removed.
async fn container_exec(
	State(ctx): State<Arc<Ctx>>,
	Path(id): Path<String>,
	Json(req): Json<proto::ExecRequest>,
) -> Result<Json<proto::ExecResult>, ApiError> {
	check_ref(&id)?;
	if req.cmd.is_empty() || req.cmd.iter().any(|a| a.len() > 1024 || a.contains('\0')) {
		return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid command"));
	}
	let podman = ctx.podman();
	let info = podman
		.inspect(&id)
		.await
		.map_err(|e| ApiError::podman("inspect failed", &e))?
		.ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, format!("container {id} not found")))?;
	let service = info
		.config
		.as_ref()
		.and_then(|c| c.labels.as_ref())
		.and_then(|l| l.get("podkit.service"))
		.map(String::as_str);
	if !is_exec_service(service) {
		return Err(ApiError::new(
			StatusCode::FORBIDDEN,
			"commands only run in tailnet sidecars",
		));
	}
	let limit = req
		.timeout_s
		.unwrap_or(EXEC_DEFAULT_TIMEOUT_S)
		.min(EXEC_MAX_TIMEOUT_S);
	let cmd: Vec<&str> = req.cmd.iter().map(String::as_str).collect();
	let run = podman.exec_output(&id, &cmd);
	let (exit_code, output) =
		tokio::time::timeout(std::time::Duration::from_secs(u64::from(limit)), run)
			.await
			.map_err(|_| ApiError::new(StatusCode::GATEWAY_TIMEOUT, "the command timed out"))?
			.map_err(|e| ApiError::podman("exec failed", &e))?;
	Ok(Json(proto::ExecResult { exit_code, output }))
}

async fn pooler_auth(
	State(ctx): State<Arc<Ctx>>,
	Path(id): Path<String>,
	Json(req): Json<proto::PoolerAuth>,
) -> Result<Json<proto::PoolerAuthResult>, ApiError> {
	let podman = database_container(&ctx, &id, "a pooler role is only made").await?;
	crate::pooler::apply(podman.docker(), &id, &req)
		.await
		.map(Json)
		.map_err(|message| ApiError::new(StatusCode::CONFLICT, message))
}

/// Podman, once `id` is known to be a database's container. `refusal` starts the answer to any
/// other.
async fn database_container(ctx: &Ctx, id: &str, refusal: &str) -> Result<Podman, ApiError> {
	check_ref(id)?;
	let podman = ctx.podman();
	let info = podman
		.inspect(id)
		.await
		.map_err(|e| ApiError::podman("inspect failed", &e))?
		.ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, format!("container {id} not found")))?;
	let is_database = info.config.and_then(|c| c.labels).is_some_and(|l| {
		l.get("podkit.service")
			.is_some_and(|s| s.starts_with("db-"))
	});
	if !is_database {
		return Err(ApiError::new(
			StatusCode::FORBIDDEN,
			format!("{refusal} in a database container"),
		));
	}
	Ok(podman)
}

/// The bucket number of the bucket container `id`; anything else is refused.
async fn bucket_container(
	ctx: &Ctx,
	id: &str,
) -> Result<(Podman, i64, bollard::models::ContainerInspectResponse), ApiError> {
	check_ref(id)?;
	let podman = ctx.podman();
	let info = podman
		.inspect(id)
		.await
		.map_err(|e| ApiError::podman("inspect failed", &e))?
		.ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, format!("container {id} not found")))?;
	let bucket = info
		.config
		.as_ref()
		.and_then(|c| c.labels.as_ref())
		.and_then(|l| {
			l.get("podkit.service")?
				.strip_prefix("bucket-")?
				.parse()
				.ok()
		})
		.ok_or_else(|| {
			ApiError::new(StatusCode::FORBIDDEN, "not a bucket's container".to_owned())
		})?;
	Ok((podman, bucket, info))
}

async fn bucket_setup(
	State(ctx): State<Arc<Ctx>>,
	Path(id): Path<String>,
	Json(req): Json<proto::bucket::BucketSetup>,
) -> Result<Json<proto::bucket::BucketState>, ApiError> {
	let (podman, ..) = bucket_container(&ctx, &id).await?;
	crate::bucket::apply(podman.docker(), &id, &req)
		.await
		.map(Json)
		.map_err(|message| ApiError::new(StatusCode::CONFLICT, message))
}

async fn bucket_request(
	State(ctx): State<Arc<Ctx>>,
	Path(id): Path<String>,
	Json(req): Json<proto::bucket::BucketRequest>,
) -> Result<Json<proto::bucket::BucketResponse>, ApiError> {
	let (podman, bucket, info) = bucket_container(&ctx, &id).await?;
	crate::bucket::validate(&proto::bucket::host(bucket), &req)
		.map_err(|message| ApiError::new(StatusCode::BAD_REQUEST, message))?;
	let network = crate::networks::probe_network(
		info.network_settings
			.as_ref()
			.and_then(|n| n.networks.as_ref())
			.map(|n| n.keys().map(String::as_str).collect())
			.unwrap_or_default(),
	);
	crate::bucket::request(&podman, &ctx.data_dir, &network, &req)
		.await
		.map(Json)
		.map_err(|message| ApiError::new(StatusCode::CONFLICT, message))
}

async fn container_data(
	State(ctx): State<Arc<Ctx>>,
	Path(id): Path<String>,
	Json(req): Json<proto::data::DataRequest>,
) -> Result<Json<proto::data::DataResult>, ApiError> {
	let podman = database_container(&ctx, &id, "statements are only run").await?;
	crate::data::run(podman.docker(), &id, &req)
		.await
		.map(Json)
		.map_err(|message| ApiError::new(StatusCode::CONFLICT, message))
}

#[cfg(test)]
mod ref_tests {
	use super::check_ref;

	#[test]
	fn a_name_that_is_another_directory_is_refused() {
		for bad in ["", ".", "..", "a/b", "../x"] {
			assert!(check_ref(bad).is_err(), "{bad:?} was accepted");
		}
		for good in ["app-7", "stack-7-db", "podkit-db-1.old"] {
			assert!(check_ref(good).is_ok(), "{good:?} was refused");
		}
	}
}

#[cfg(test)]
mod exec_tests {
	use super::is_exec_service;

	#[test]
	fn exec_is_for_tailnet_sidecars_only() {
		assert!(is_exec_service(Some("ts-app-7")));
		assert!(!is_exec_service(Some("app-7")));
		assert!(!is_exec_service(Some("db-3")));
		assert!(!is_exec_service(None));
	}
}

#[cfg(test)]
mod connections_tests {
	use std::sync::Arc;

	use axum::http::StatusCode;

	use crate::podman::Podman;
	use crate::supervisor::Supervisor;
	use crate::{Ctx, routes};

	/// A Podman socket where `podkit-traefik` runs and publishes `port`, or nothing runs.
	fn fake_podman(dir: &std::path::Path, port: Option<u16>) -> Podman {
		let app = axum::Router::new().fallback(move |uri: axum::http::Uri| async move {
			match (uri.path().ends_with("/podkit-traefik/json"), port) {
				(true, Some(port)) => (
					StatusCode::OK,
					serde_json::json!({
						"Id": "t", "Name": "/podkit-traefik",
						"State": { "Running": true },
						"NetworkSettings": { "Ports": {
							"80/tcp": [{ "HostIp": "0.0.0.0", "HostPort": port.to_string() }]
						}},
					})
					.to_string(),
				),
				_ => (StatusCode::NOT_FOUND, "{}".to_owned()),
			}
		});
		let socket = dir.join("podman.sock");
		let listener = tokio::net::UnixListener::bind(&socket).unwrap();
		tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
		Podman::connect(&socket.display().to_string()).unwrap()
	}

	async fn open(podman: Podman, dir: &std::path::Path) -> serde_json::Value {
		outbound::install_ring_provider();
		let supervisor = Supervisor::start(podman.clone(), dir).await;
		let ctx = Arc::new(Ctx {
			docker: podman.docker().clone(),
			data_dir: dir.to_path_buf(),
			podman_socket: String::new(),
			supervisor,
			http: reqwest::Client::new(),
		});
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let addr = listener.local_addr().unwrap();
		tokio::spawn(async move { axum::serve(listener, routes::router(ctx)).await });
		reqwest::get(format!("http://{addr}/v1/ingress/connections"))
			.await
			.unwrap()
			.json()
			.await
			.unwrap()
	}

	#[tokio::test]
	async fn connections_route_reports_open_and_unknown() {
		let dir = tempfile::tempdir().unwrap();
		let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let port = proxy.local_addr().unwrap().port();
		let mut clients = Vec::new();
		let mut served = Vec::new();
		for _ in 0..3 {
			clients.push(
				tokio::net::TcpStream::connect(("127.0.0.1", port))
					.await
					.unwrap(),
			);
			served.push(proxy.accept().await.unwrap());
		}
		assert_eq!(
			open(fake_podman(dir.path(), Some(port)), dir.path()).await,
			serde_json::json!({ "open": 3 })
		);
		drop(served);
		drop(clients);

		let none = tempfile::tempdir().unwrap();
		assert_eq!(
			open(fake_podman(none.path(), None), none.path()).await,
			serde_json::json!({ "open": null }),
			"no proxy runs"
		);
	}
}

#[cfg(test)]
mod network_delete_tests {
	use std::sync::Arc;

	use axum::http::{Method, StatusCode, Uri};

	use crate::podman::Podman;
	use crate::supervisor::Supervisor;
	use crate::{Ctx, routes};

	const REFUSAL: &str = "network podkit-env-7 has associated containers with it. Use -f to forcibly delete containers and pods: network is being used";

	/// What the fake Podman did to `podkit-env-7`: every disconnect, as `"<container>"`.
	type Disconnects = Arc<std::sync::Mutex<Vec<String>>>;

	/// A Podman socket where `podkit-env-7` has the `running` containers on it, which its
	/// network inspect lists, and the `stopped` ones, which only its container list shows.
	/// Removing the network with any container on it is answered with `refusal`, as Podman 4.9
	/// to 6.2 answer: a 500 with a message and not a 409.
	fn podman_with(
		dir: &std::path::Path,
		running: &[&str],
		stopped: &[&str],
		refusal: &'static str,
	) -> (Podman, Disconnects) {
		let owned = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
		let state = Arc::new(std::sync::Mutex::new((owned(running), owned(stopped))));
		let disconnects = Disconnects::default();
		let log = disconnects.clone();
		let app = axum::Router::new().fallback(
			move |method: Method, uri: Uri, body: axum::body::Bytes| {
				let (state, log) = (state.clone(), log.clone());
				async move {
					let mut state = state.lock().unwrap();
					let path = uri.path().to_owned();
					match (
						method,
						path.rsplit('/').take(2).collect::<Vec<_>>().as_slice(),
					) {
						(Method::GET, ["podkit-env-7", "networks"]) => {
							let on: serde_json::Map<String, serde_json::Value> = state
								.0
								.iter()
								.map(|c| (c.clone(), serde_json::json!({ "Name": c })))
								.collect();
							(
								StatusCode::OK,
								serde_json::json!({ "Name": "podkit-env-7", "Containers": on })
									.to_string(),
							)
						}
						(Method::GET, ["json", "containers"]) => {
							let all = uri.query().is_some_and(|q| q.contains("all=true"));
							let list: Vec<_> = state
								.0
								.iter()
								.chain(state.1.iter().filter(|_| all))
								.map(|c| serde_json::json!({ "Id": c, "Names": [format!("/{c}")] }))
								.collect();
							(StatusCode::OK, serde_json::json!(list).to_string())
						}
						(Method::POST, ["disconnect", _]) => {
							let who = serde_json::from_slice::<serde_json::Value>(&body)
								.ok()
								.and_then(|b| b["Container"].as_str().map(str::to_owned))
								.unwrap_or_default();
							state.0.retain(|c| *c != who);
							log.lock().unwrap().push(who);
							(StatusCode::OK, "{}".to_owned())
						}
						(Method::DELETE, ["podkit-env-7", "networks"]) => {
							if state.0.is_empty() && state.1.is_empty() {
								(StatusCode::NO_CONTENT, String::new())
							} else {
								(
									StatusCode::INTERNAL_SERVER_ERROR,
									serde_json::json!({ "message": refusal }).to_string(),
								)
							}
						}
						_ => (StatusCode::NOT_FOUND, "{}".to_owned()),
					}
				}
			},
		);
		let socket = dir.join("podman.sock");
		let listener = tokio::net::UnixListener::bind(&socket).unwrap();
		tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
		(
			Podman::connect(&socket.display().to_string()).unwrap(),
			disconnects,
		)
	}

	async fn delete_with(
		running: &[&str],
		stopped: &[&str],
		refusal: &'static str,
	) -> (u16, String, Vec<String>) {
		outbound::install_ring_provider();
		let dir = tempfile::tempdir().unwrap();
		let (podman, disconnects) = podman_with(dir.path(), running, stopped, refusal);
		let supervisor = Supervisor::start(podman.clone(), dir.path()).await;
		let ctx = Arc::new(Ctx {
			docker: podman.docker().clone(),
			data_dir: dir.path().to_path_buf(),
			podman_socket: String::new(),
			supervisor,
			http: reqwest::Client::new(),
		});
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let addr = listener.local_addr().unwrap();
		tokio::spawn(async move { axum::serve(listener, routes::router(ctx)).await });
		let response = reqwest::Client::new()
			.delete(format!("http://{addr}/v1/networks/podkit-env-7"))
			.send()
			.await
			.unwrap();
		let status = response.status().as_u16();
		let body = response.text().await.unwrap();
		let disconnects = disconnects.lock().unwrap().clone();
		(status, body, disconnects)
	}

	async fn delete(refusal: &'static str) -> (u16, String) {
		let (status, body, _) = delete_with(&["podkit-app-1-2"], &[], refusal).await;
		(status, body)
	}

	#[tokio::test]
	async fn a_network_with_containers_is_a_conflict_that_names_them() {
		for refusal in [REFUSAL, "cannot remove network: network is being used"] {
			let (status, body) = delete(refusal).await;
			assert_eq!(status, 409, "{refusal}: {body}");
			assert!(body.contains("podkit-app-1-2"), "{body}");
		}
	}

	#[tokio::test]
	async fn a_stopped_leftover_keeps_the_proxy_attached_and_is_named_in_the_conflict() {
		let (status, body, disconnects) =
			delete_with(&["podkit-traefik"], &["podkit-app-7-1"], REFUSAL).await;
		assert_eq!(status, 409, "{body}");
		assert!(body.contains("podkit-app-7-1"), "{body}");
		assert_eq!(
			disconnects,
			Vec::<String>::new(),
			"the proxy was detached for a delete that could not succeed"
		);
	}

	#[tokio::test]
	async fn the_proxy_alone_is_released_and_the_network_removed() {
		let (status, body, disconnects) = delete_with(&["podkit-traefik"], &[], REFUSAL).await;
		assert_eq!(status, 204, "{body}");
		assert_eq!(disconnects, ["podkit-traefik"]);
	}

	#[tokio::test]
	async fn another_refusal_stays_an_error() {
		let (status, body) = delete("netavark: permission denied").await;
		assert_eq!(status, 500, "{body}");
	}
}

#[cfg(test)]
mod ingress_setup_tests {
	use std::sync::Arc;
	use std::time::Duration;

	use axum::http::{Method, StatusCode, Uri};
	use tokio::sync::Notify;

	use crate::podman::Podman;
	use crate::supervisor::Supervisor;
	use crate::{Ctx, routes};

	/// Tells when the proxy setup reached Podman after its first container removal: the removal
	/// of the podgate provider waits for `release`, and `dropped` fires if the request that
	/// asked for it is given up while it waits.
	struct Gate {
		removing: Notify,
		release: Notify,
		dropped: Notify,
		created: Notify,
	}

	struct Dropped(Arc<Gate>);

	impl Drop for Dropped {
		fn drop(&mut self) {
			self.0.dropped.notify_one();
		}
	}

	/// The agent's router, served on a TCP port, over a Podman socket that `podman` answers.
	async fn agent_over(podman: axum::Router) -> (std::net::SocketAddr, tempfile::TempDir) {
		let dir = tempfile::tempdir().unwrap();
		let socket = dir.path().join("podman.sock");
		let listener = tokio::net::UnixListener::bind(&socket).unwrap();
		tokio::spawn(async move { axum::serve(listener, podman).await.unwrap() });
		let podman = Podman::connect(&socket.display().to_string()).unwrap();
		let supervisor = Supervisor::start(podman.clone(), dir.path()).await;
		let ctx = Arc::new(Ctx {
			docker: podman.docker().clone(),
			data_dir: dir.path().to_path_buf(),
			podman_socket: String::new(),
			supervisor,
			http: reqwest::Client::new(),
		});
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let addr = listener.local_addr().unwrap();
		tokio::spawn(async move { axum::serve(listener, routes::router(ctx)).await });
		(addr, dir)
	}

	#[tokio::test]
	async fn two_proxy_setups_at_once_run_one_after_the_other() {
		outbound::install_ring_provider();
		let now = Arc::new(std::sync::atomic::AtomicUsize::new(0));
		let most = Arc::new(std::sync::atomic::AtomicUsize::new(0));
		let (seen_now, seen_most) = (now.clone(), most.clone());
		let app = axum::Router::new().fallback(move |method: Method, uri: Uri| {
			let (now, most) = (seen_now.clone(), seen_most.clone());
			async move {
				let path = uri.path();
				if path.ends_with("/containers/json") {
					return (StatusCode::OK, "[]".to_owned());
				}
				if method == Method::DELETE && path.ends_with("/podkit-podgate-provider") {
					let at_once = now.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
					most.fetch_max(at_once, std::sync::atomic::Ordering::SeqCst);
					tokio::time::sleep(Duration::from_millis(150)).await;
					now.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
					return (StatusCode::NO_CONTENT, String::new());
				}
				if method == Method::POST && path.ends_with("/networks/create") {
					return (StatusCode::OK, r#"{"Id":"n","Warning":""}"#.to_owned());
				}
				if path.contains("/images/") && path.ends_with("/json") {
					return (StatusCode::OK, r#"{"Id":"sha256:0"}"#.to_owned());
				}
				(StatusCode::NOT_FOUND, "{}".to_owned())
			}
		});
		let (addr, _dir) = agent_over(app).await;
		let ingress = serde_json::json!({ "http_port": 80, "https_port": 443, "acme_email": null });
		let post = || {
			let ingress = ingress.clone();
			async move {
				reqwest::Client::new()
					.post(format!("http://{addr}/v1/ingress/ensure"))
					.json(&ingress)
					.send()
					.await
			}
		};
		let _ = tokio::join!(post(), post());
		assert_eq!(most.load(std::sync::atomic::Ordering::SeqCst), 1);
	}

	#[tokio::test]
	async fn a_proxy_image_that_cannot_be_pulled_leaves_the_running_proxy_alone() {
		outbound::install_ring_provider();
		let removed = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
		let seen = removed.clone();
		let app = axum::Router::new().fallback(move |method: Method, uri: Uri| {
			let seen = seen.clone();
			async move {
				let path = uri.path().to_owned();
				if method == Method::DELETE {
					seen.lock().unwrap().push(path);
					return (StatusCode::NO_CONTENT, String::new());
				}
				if path.contains("/images/create") {
					return (
						StatusCode::INTERNAL_SERVER_ERROR,
						"registry down".to_owned(),
					);
				}
				(StatusCode::NOT_FOUND, "{}".to_owned())
			}
		});
		let (addr, _dir) = agent_over(app).await;
		let ingress = serde_json::json!({ "http_port": 80, "https_port": 443, "acme_email": null });
		let status = reqwest::Client::new()
			.post(format!("http://{addr}/v1/ingress/ensure"))
			.json(&ingress)
			.send()
			.await
			.unwrap()
			.status();
		assert_eq!(status, 500);
		assert_eq!(*removed.lock().unwrap(), Vec::<String>::new());
	}

	#[tokio::test]
	async fn a_proxy_setup_the_caller_gave_up_on_still_reaches_the_new_proxy() {
		outbound::install_ring_provider();
		let gate = Arc::new(Gate {
			removing: Notify::new(),
			release: Notify::new(),
			dropped: Notify::new(),
			created: Notify::new(),
		});
		let seen = gate.clone();
		let app = axum::Router::new().fallback(move |method: Method, uri: Uri| {
			let gate = seen.clone();
			async move {
				let path = uri.path();
				if method == Method::DELETE && path.ends_with("/podkit-podgate-provider") {
					let _guard = Dropped(gate.clone());
					gate.removing.notify_one();
					gate.release.notified().await;
					return (StatusCode::NO_CONTENT, String::new());
				}
				if path.ends_with("/containers/create") {
					gate.created.notify_one();
				}
				if method == Method::POST && path.ends_with("/networks/create") {
					return (StatusCode::OK, r#"{"Id":"n","Warning":""}"#.to_owned());
				}
				if path.ends_with("/containers/json") {
					return (StatusCode::OK, "[]".to_owned());
				}
				if path.contains("/images/") && path.ends_with("/json") {
					return (StatusCode::OK, r#"{"Id":"sha256:0"}"#.to_owned());
				}
				(StatusCode::NOT_FOUND, "{}".to_owned())
			}
		});
		let (addr, _dir) = agent_over(app).await;
		let ingress = serde_json::json!({ "http_port": 80, "https_port": 443, "acme_email": null });
		let request = tokio::spawn(async move {
			reqwest::Client::new()
				.post(format!("http://{addr}/v1/ingress/ensure"))
				.json(&ingress)
				.send()
				.await
		});
		gate.removing.notified().await;
		request.abort();
		let _ = request.await;
		// A handler that is going to be dropped is dropped within this time.
		let given_up = tokio::time::timeout(Duration::from_millis(300), gate.dropped.notified())
			.await
			.is_ok();
		gate.release.notify_one();
		assert!(!given_up, "the setup stopped when the caller went away");
		tokio::time::timeout(Duration::from_secs(10), gate.created.notified())
			.await
			.expect("the setup went on to create the new proxy after the removal");
	}

	#[tokio::test]
	async fn the_status_sync_does_not_queue_behind_a_setup_that_is_running() {
		outbound::install_ring_provider();
		let gate = Arc::new(Gate {
			removing: Notify::new(),
			release: Notify::new(),
			dropped: Notify::new(),
			created: Notify::new(),
		});
		let seen = gate.clone();
		let app = axum::Router::new().fallback(move |method: Method, uri: Uri| {
			let gate = seen.clone();
			async move {
				let path = uri.path();
				if path.ends_with("/containers/json") {
					return (StatusCode::OK, "[]".to_owned());
				}
				if method == Method::DELETE && path.ends_with("/podkit-podgate-provider") {
					gate.removing.notify_one();
					gate.release.notified().await;
					return (StatusCode::NO_CONTENT, String::new());
				}
				if method == Method::POST && path.ends_with("/networks/create") {
					return (StatusCode::OK, r#"{"Id":"n","Warning":""}"#.to_owned());
				}
				if path.contains("/images/") && path.ends_with("/json") {
					return (StatusCode::OK, r#"{"Id":"sha256:0"}"#.to_owned());
				}
				(StatusCode::NOT_FOUND, "{}".to_owned())
			}
		});
		let (addr, _dir) = agent_over(app).await;
		let ingress = serde_json::json!({ "http_port": 80, "https_port": 443, "acme_email": null });
		let first = {
			let ingress = ingress.clone();
			tokio::spawn(async move {
				reqwest::Client::new()
					.post(format!("http://{addr}/v1/ingress/ensure"))
					.json(&ingress)
					.send()
					.await
			})
		};
		gate.removing.notified().await;
		let sweep = reqwest::Client::new()
			.post(format!("http://{addr}/v1/ingress/ensure?if_idle=true"))
			.timeout(Duration::from_secs(5))
			.json(&ingress)
			.send()
			.await;
		// Whatever the sweep got, let the setups go (a sweep that queued would be a second one):
		// the lock is process wide, and a setup left holding it stops the other tests.
		gate.release.notify_one();
		let _ = first.await;
		gate.release.notify_one();
		let sweep = sweep.expect("the sweep was answered at once, not queued behind the setup");
		assert_eq!(sweep.status(), 409);
		assert_eq!(
			sweep.json::<proto::ErrorBody>().await.unwrap().error,
			proto::INGRESS_SETUP_BUSY
		);
	}
}
