use super::{
	ApiError, Arc, Body, Ctx, Deserialize, DumpRequest, IntoResponse, Json, Path, Podman, Query,
	Response, RestoreRequest, Router, State, StatusCode, UploadPartsRequest, UploadRequest,
	VolumeDumpRequest, VolumeQuery, VolumeRestoreRequest, backup, check_ref, get, ndjson, post,
	record_failed,
};
use proto::names;

pub(super) fn bundle_router() -> Router<Arc<Ctx>> {
	Router::new()
		.route("/v1/bundle/measure", post(bundle_measure))
		.route(
			"/v1/bundle/file",
			get(bundle_read).put(bundle_write).delete(bundle_delete),
		)
		.route("/v1/bundle/restore-volume", post(bundle_restore_volume))
		.route("/v1/bundle/restore-database", post(bundle_restore_database))
}

pub(super) async fn database_upgrade_volumes(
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

pub(super) async fn backup_dump(
	State(ctx): State<Arc<Ctx>>,
	Json(req): Json<DumpRequest>,
) -> Response {
	ndjson(move |tx| backup::dump(ctx, req, tx))
}

pub(super) async fn backup_upload(
	State(ctx): State<Arc<Ctx>>,
	Json(req): Json<UploadRequest>,
) -> Response {
	ndjson(move |tx| backup::upload(ctx, req, tx))
}

pub(super) async fn backup_restore(
	State(ctx): State<Arc<Ctx>>,
	Json(req): Json<RestoreRequest>,
) -> Response {
	ndjson(move |tx| backup::restore(ctx, req, tx))
}

pub(super) async fn backup_count(
	State(ctx): State<Arc<Ctx>>,
	Json(req): Json<proto::CountRequest>,
) -> Response {
	ndjson(move |tx| crate::drill::count(ctx, req, tx))
}

pub(super) async fn pitr_wal(
	State(ctx): State<Arc<Ctx>>,
	Path(container): Path<String>,
) -> Result<Json<proto::WalList>, ApiError> {
	check_ref(&container)?;
	crate::pitr::wal_list(&ctx, &container)
		.await
		.map(Json)
		.map_err(|e| ApiError::new(StatusCode::BAD_GATEWAY, e))
}

pub(super) async fn pitr_ship(
	State(ctx): State<Arc<Ctx>>,
	Path(container): Path<String>,
	Json(req): Json<proto::WalShipRequest>,
) -> Result<Json<proto::WalShipped>, ApiError> {
	check_ref(&container)?;
	Ok(Json(crate::pitr::wal_ship(&ctx, &container, req).await))
}

pub(super) async fn pitr_base(
	State(ctx): State<Arc<Ctx>>,
	Path(container): Path<String>,
	Json(req): Json<proto::PitrBaseRequest>,
) -> Result<Response, ApiError> {
	check_ref(&container)?;
	Ok(ndjson(move |tx| crate::pitr::base(ctx, container, req, tx)))
}

pub(super) async fn pitr_finish(
	State(ctx): State<Arc<Ctx>>,
	Path(container): Path<String>,
	Json(req): Json<proto::PitrFinishRequest>,
) -> Result<Response, ApiError> {
	check_ref(&container)?;
	Ok(ndjson(move |tx| {
		crate::pitr::finish(ctx, container, req, tx)
	}))
}

pub(super) async fn pitr_restore(
	State(ctx): State<Arc<Ctx>>,
	Json(req): Json<proto::PitrRestoreRequest>,
) -> Response {
	ndjson(move |tx| crate::pitr::restore(ctx, req, tx))
}

pub(super) async fn pitr_relax(
	State(ctx): State<Arc<Ctx>>,
	Json(req): Json<proto::PitrRelaxRequest>,
) -> Response {
	ndjson(move |tx| crate::pitr::relax(ctx, req, tx))
}

pub(super) async fn database_upgrade(
	State(ctx): State<Arc<Ctx>>,
	Json(req): Json<proto::UpgradeRunRequest>,
) -> Response {
	ndjson(move |tx| crate::upgrade::run(ctx, req, tx))
}

pub(super) async fn database_upgrade_probe(
	State(ctx): State<Arc<Ctx>>,
	Json(req): Json<proto::UpgradeProbeRequest>,
) -> Result<Json<proto::UpgradeProbe>, ApiError> {
	check_ref(&req.container)?;
	crate::upgrade::probe(&ctx, &req)
		.await
		.map(Json)
		.map_err(|m| ApiError::new(StatusCode::CONFLICT, m))
}

pub(super) async fn database_upgrade_clear(
	State(ctx): State<Arc<Ctx>>,
	Path(database): Path<i64>,
) -> Result<StatusCode, ApiError> {
	crate::upgrade::clear(&ctx.podman(), database)
		.await
		.map_err(|m| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, m))?;
	Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn backup_drill(
	State(ctx): State<Arc<Ctx>>,
	Json(req): Json<proto::DrillRequest>,
) -> Response {
	ndjson(move |tx| crate::drill::drill(ctx, req, tx))
}

pub(super) async fn cron_run(
	State(ctx): State<Arc<Ctx>>,
	Json(req): Json<proto::CronRunRequest>,
) -> Response {
	ndjson(move |tx| crate::cron::run(ctx, req, tx))
}

pub(super) async fn volume_dump(
	State(ctx): State<Arc<Ctx>>,
	Json(req): Json<VolumeDumpRequest>,
) -> Response {
	ndjson(move |tx| crate::volume_backup::dump(ctx, req, tx))
}

pub(super) async fn volume_upload(
	State(ctx): State<Arc<Ctx>>,
	Json(req): Json<UploadPartsRequest>,
) -> Response {
	ndjson(move |tx| crate::volume_backup::upload_parts(ctx, req, tx))
}

pub(super) async fn volume_restore(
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

pub(super) async fn pooler_auth(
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
		l.get(names::SERVICE_LABEL)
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
			l.get(names::SERVICE_LABEL)?
				.strip_prefix("bucket-")?
				.parse()
				.ok()
		})
		.ok_or_else(|| {
			ApiError::new(StatusCode::FORBIDDEN, "not a bucket's container".to_owned())
		})?;
	Ok((podman, bucket, info))
}

pub(super) async fn bucket_setup(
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

pub(super) async fn bucket_request(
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

pub(super) async fn container_data(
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
