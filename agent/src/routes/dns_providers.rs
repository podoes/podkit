use super::{ApiError, Arc, Ctx, Json, Path, State, StatusCode, check_ref};

/// Renews the lease that keeps the listed services running (see [`crate::lease`]).
pub(super) async fn put_lease(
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
pub(super) async fn put_dns_provider(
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
pub(super) async fn list_dns_providers(
	State(ctx): State<Arc<Ctx>>,
) -> Result<Json<Vec<proto::DnsHeld>>, ApiError> {
	let data_dir = ctx.data_dir.clone();
	tokio::task::spawn_blocking(move || crate::dns::held(&data_dir))
		.await
		.map(Json)
		.map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

pub(super) async fn test_dns_provider(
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

pub(super) async fn delete_dns_provider(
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
