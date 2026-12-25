use super::{
	ApiError, Arc, Bytes, Ctx, DefaultBodyLimit, Deserialize, Json, Path, Query, Response, Router,
	SANDBOX_MAX_FILE, SandboxAllow, SandboxBlocks, SandboxError, SandboxExec, SandboxExecResult,
	SandboxFiles, SandboxSpec, SandboxState, State, StatusCode, WebSocketUpgrade, get, post,
};

/// The sandboxes; see [`crate::sandbox`].
pub(super) fn sandbox_router() -> Router<Arc<Ctx>> {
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
