//! `/teams/{team_id}/projects/{project_id}/buckets`.

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::response::Response;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use proto::bucket::MAX_OBJECT_BYTES;
use serde::{Deserialize, Serialize};

use super::Bucket;
use super::console::{self, Page};
use super::service::{self, Detail, Exposure, NewBucket, Power, Removal};
use crate::auth::AuthUser;
use crate::environments::EnvironmentFilter;
use crate::error::AppResult;
use crate::ids::{BucketId, ProjectId, TeamId};
use crate::openapi::api;
use crate::state::AppState;

pub fn router() -> Router<AppState> {
	const ONE: &str = "/{bucket_id}";
	Router::new()
		.route("/", post(api!(create)).get(api!(list)))
		.route(ONE, get(api!(one)).delete(api!(remove)))
		.route(&format!("{ONE}/credentials"), get(api!(credentials)))
		.route(&format!("{ONE}/rotate"), post(api!(rotate)))
		.route(&format!("{ONE}/restart"), post(api!(restart)))
		.route(&format!("{ONE}/stop"), post(api!(stop)))
		.route(&format!("{ONE}/public"), put(api!(expose)))
		.route(&format!("{ONE}/backup-target"), post(api!(backup_target)))
		.route(
			&format!("{ONE}/objects"),
			get(api!(objects))
				.put(api!(upload))
				.delete(api!(delete_object))
				.layer(DefaultBodyLimit::max(MAX_OBJECT_BYTES)),
		)
		.route(
			&format!("{ONE}/objects/content"),
			get(api!(opaque download => .download("application/octet-stream"))),
		)
}

type One = Path<(TeamId, ProjectId, BucketId)>;

async fn create(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project)): Path<(TeamId, ProjectId)>,
	Json(body): Json<NewBucket>,
) -> AppResult<Json<Bucket>> {
	Ok(Json(
		service::create(&s, user.id, team, project, body).await?,
	))
}

async fn list(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project)): Path<(TeamId, ProjectId)>,
	Query(filter): Query<EnvironmentFilter>,
) -> AppResult<Json<Vec<Bucket>>> {
	Ok(Json(
		service::list_in_project(&s, user.id, team, project, filter.environment_id).await?,
	))
}

async fn one(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, id)): One,
) -> AppResult<Json<Detail>> {
	Ok(Json(service::get(&s, user.id, team, project, id).await?))
}

async fn remove(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, id)): One,
	body: Option<Json<Removal>>,
) -> AppResult<()> {
	let removal = body.map(|Json(b)| b).unwrap_or_default();
	service::remove(&s, user.id, team, project, id, removal).await
}

async fn credentials(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, id)): One,
) -> AppResult<Json<std::collections::BTreeMap<&'static str, String>>> {
	// A GET needs only the read scope at the gate: what it answers is a secret.
	Ok(Json(
		service::reveal(&s, user.id, team, project, id)
			.await?
			.into_iter()
			.collect(),
	))
}

async fn rotate(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, id)): One,
) -> AppResult<()> {
	service::rotate(&s, user.id, team, project, id).await
}

async fn restart(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, id)): One,
) -> AppResult<()> {
	service::power(&s, user.id, team, project, id, Power::Restart).await
}

async fn stop(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, id)): One,
) -> AppResult<()> {
	service::power(&s, user.id, team, project, id, Power::Stop).await
}

async fn expose(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, id)): One,
	Json(body): Json<Exposure>,
) -> AppResult<()> {
	service::expose(&s, user.id, team, project, id, body).await
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct NewTarget {
	name: String,
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct Created {
	id: crate::ids::BackupTargetId,
}

async fn backup_target(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, id)): One,
	Json(body): Json<NewTarget>,
) -> AppResult<Json<Created>> {
	let target = service::backup_target(&s, user.id, team, project, id, &body.name).await?;
	Ok(Json(Created { id: target.id }))
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "BucketsListing"))]
struct Listing {
	#[serde(default)]
	prefix: String,
	after: Option<String>,
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "BucketsAt"))]
struct At {
	key: String,
}

async fn objects(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, id)): One,
	Query(listing): Query<Listing>,
) -> AppResult<Json<Page>> {
	Ok(Json(
		console::list(
			&s,
			user.id,
			team,
			project,
			id,
			&listing.prefix,
			listing.after.as_deref(),
		)
		.await?,
	))
}

async fn download(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, id)): One,
	Query(at): Query<At>,
) -> AppResult<Response> {
	let content = console::download(&s, user.id, team, project, id, &at.key).await?;
	Ok(crate::sandboxes::routes::download(&at.key, content))
}

async fn upload(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, id)): One,
	Query(at): Query<At>,
	content: Bytes,
) -> AppResult<()> {
	console::upload(&s, user.id, team, project, id, &at.key, &content).await
}

async fn delete_object(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, id)): One,
	Query(at): Query<At>,
) -> AppResult<()> {
	console::delete(&s, user.id, team, project, id, &at.key).await
}
