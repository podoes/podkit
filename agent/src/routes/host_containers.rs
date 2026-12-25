use super::{
	ApiError, Arc, Ctx, Deserialize, HostAction, HostContainers, HostError, HostInspect, Json,
	LogsQuery, Path, PruneRequest, Pruned, Query, Reclaimable, ReclaimableRequest, Response,
	Router, State, StatusCode, TerminalQuery, WebSocketUpgrade, get, host, ndjson, open_terminal,
	post, stream_logs,
};

/// The whole host, podkit's or not; see [`crate::host`].
pub(super) fn host_router() -> Router<Arc<Ctx>> {
	Router::new()
		.route("/v1/host/containers", get(host_list))
		.route("/v1/host/containers/{id}", get(host_inspect))
		.route("/v1/host/containers/{id}/logs", get(host_logs))
		.route("/v1/host/containers/{id}/terminal", get(host_terminal))
		.route("/v1/host/containers/{id}/{action}", post(host_action))
		.route("/v1/host/reclaimable", post(host_reclaimable))
		.route("/v1/host/prune", post(host_prune))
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
