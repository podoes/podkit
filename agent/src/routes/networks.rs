use super::{
	ApiError, Arc, Ctx, DEFAULT_PREFIX, Json, Path, Podman, PodmanError, State, StatusCode,
	check_ref, deploy,
};

/// Removes a network podkit created. Podman refuses (409) while containers
/// other than the proxy are on it; an imported network is never removed by the agent.
pub(super) async fn delete_network(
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
pub(super) async fn ingress_connections(
	State(ctx): State<Arc<Ctx>>,
) -> Json<proto::IngressConnections> {
	Json(proto::IngressConnections {
		open: crate::ingress::open_connections(&ctx.podman()).await,
	})
}

pub(super) async fn list_networks(
	State(ctx): State<Arc<Ctx>>,
) -> Result<Json<Vec<proto::NetworkInfo>>, ApiError> {
	ctx.podman()
		.list_networks()
		.await
		.map(Json)
		.map_err(|e| ApiError::podman("listing networks failed", &e))
}

pub(super) async fn get_network(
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

pub(super) async fn create_network(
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

pub(super) async fn connect_network(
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

pub(super) async fn disconnect_network(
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
