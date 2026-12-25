//! `/api/v1/instance/users`, `/instance/teams` and `/instance/admin`. Administrator only
//! and session only: the token gate refuses these paths for every API token, and
//! [`admin`] refuses one that got past it.

use axum::extract::{FromRequestParts, Path, Query, State};
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::service::{
	self, Listing, Member, Membership, Query as Filter, TeamDetail, TeamRow, Transfer, Usage,
	UserDetail, UserRow,
};
use super::stop::Stopped;
use crate::auth::AuthUser;
use crate::error::{AppResult, ServerError};
use crate::ids::{TeamId, UserId};
use crate::openapi::api;
use crate::state::AppState;

pub fn users_router() -> Router<AppState> {
	Router::new()
		.route("/", get(api!(list_users)))
		.route(
			"/{user_id}",
			get(api!(get_user)).delete(api!(delete_user => .status(204))),
		)
		.route("/{user_id}/suspend", post(api!(suspend_user)))
		.route("/{user_id}/unsuspend", post(api!(unsuspend_user)))
		.route(
			"/{user_id}/reset-second-factor",
			post(api!(reset_second_factor)),
		)
}

pub fn teams_router() -> Router<AppState> {
	Router::new()
		.route("/", get(api!(list_teams)))
		.route(
			"/{team_id}",
			get(api!(get_team)).delete(api!(delete_team => .status(204))),
		)
		.route("/{team_id}/suspend", post(api!(suspend_team)))
		.route("/{team_id}/unsuspend", post(api!(unsuspend_team)))
}

pub fn admin_router() -> Router<AppState> {
	Router::new().route("/transfer", post(api!(transfer => .status(204))))
}

/// Whoever is calling, when they hold a session. A caller with no session, or one that is
/// not valid, is told 404 like everyone else who is not the administrator: the console does
/// not show that it is there. A token never gets in (the gate says 403 before this runs).
struct Administrator(UserId);

#[cfg(feature = "openapi")]
impl crate::openapi::describe::Input for Administrator {
	fn describe(
		op: &mut crate::openapi::describe::Operation,
		_g: &mut crate::openapi::describe::Gens,
	) {
		op.authenticated = true;
	}
}

impl FromRequestParts<AppState> for Administrator {
	type Rejection = ServerError;

	async fn from_request_parts(
		parts: &mut Parts,
		state: &AppState,
	) -> Result<Self, Self::Rejection> {
		match AuthUser::from_request_parts(parts, state).await {
			Ok(user) if user.grant.is_some() => Err(ServerError::Forbidden),
			Ok(user) => Ok(Self(user.id)),
			Err(ServerError::MissingToken | ServerError::InvalidToken) => {
				Err(ServerError::NotFound)
			}
			Err(e) => Err(e),
		}
	}
}

fn when(t: OffsetDateTime) -> String {
	t.format(&Rfc3339).unwrap_or_default()
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "AdminListParams"))]
struct ListParams {
	#[serde(rename = "q")]
	search: Option<String>,
	limit: Option<i64>,
	offset: Option<i64>,
}

impl From<ListParams> for Filter {
	fn from(p: ListParams) -> Self {
		Self {
			search: p.search,
			limit: p.limit,
			offset: p.offset,
		}
	}
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "AdminPageOf{T}"))]
struct Page<T> {
	items: Vec<T>,
	total: i64,
	limit: i64,
	offset: i64,
}

fn page<T, U>(listing: &Listing<T>, filter: &Filter, show: fn(&T) -> U) -> Page<U> {
	Page {
		items: listing.items.iter().map(show).collect(),
		total: listing.total,
		limit: filter.limit(),
		offset: filter.offset(),
	}
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct UserResponse {
	id: UserId,
	name: String,
	email: String,
	created_at: String,
	last_sign_in_at: Option<String>,
	suspended: bool,
	suspended_at: Option<String>,
	instance_admin: bool,
	two_factor: bool,
	teams: i64,
}

impl From<&UserRow> for UserResponse {
	fn from(u: &UserRow) -> Self {
		Self {
			id: u.id,
			name: u.name.clone(),
			email: u.email.clone(),
			created_at: when(u.created_at),
			last_sign_in_at: u.last_sign_in_at.map(when),
			suspended: u.suspended_at.is_some(),
			suspended_at: u.suspended_at.map(when),
			instance_admin: u.instance_admin,
			two_factor: u.two_factor,
			teams: u.teams,
		}
	}
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct MembershipResponse {
	team_id: TeamId,
	team_name: String,
	team_slug: String,
	role: String,
	owner: bool,
}

impl From<&Membership> for MembershipResponse {
	fn from(m: &Membership) -> Self {
		Self {
			team_id: m.team_id,
			team_name: m.team_name.clone(),
			team_slug: m.team_slug.clone(),
			role: m.role.clone(),
			owner: m.owner,
		}
	}
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct UserDetailResponse {
	#[serde(flatten)]
	user: UserResponse,
	memberships: Vec<MembershipResponse>,
}

impl From<&UserDetail> for UserDetailResponse {
	fn from(d: &UserDetail) -> Self {
		Self {
			user: UserResponse::from(&d.user),
			memberships: d.memberships.iter().map(MembershipResponse::from).collect(),
		}
	}
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "AdminUsageResponse"))]
struct UsageResponse {
	kind: &'static str,
	used: i64,
	limit: Option<i64>,
}

impl From<&Usage> for UsageResponse {
	fn from(u: &Usage) -> Self {
		Self {
			kind: u.kind.key(),
			used: u.used,
			limit: u.limit,
		}
	}
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "AdminTeamResponse"))]
struct TeamResponse {
	id: TeamId,
	name: String,
	slug: String,
	created_at: String,
	suspended: bool,
	suspended_at: Option<String>,
	owners: Vec<String>,
	members: i64,
	servers: i64,
	usage: Vec<UsageResponse>,
}

impl From<&TeamRow> for TeamResponse {
	fn from(t: &TeamRow) -> Self {
		Self {
			id: t.id,
			name: t.name.clone(),
			slug: t.slug.clone(),
			created_at: when(t.created_at),
			suspended: t.suspended_at.is_some(),
			suspended_at: t.suspended_at.map(when),
			owners: t.owners.clone(),
			members: t.members,
			servers: t.servers,
			usage: t.usage.iter().map(UsageResponse::from).collect(),
		}
	}
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "AdminMemberResponse"))]
struct MemberResponse {
	user_id: UserId,
	name: String,
	email: String,
	role: String,
	owner: bool,
}

impl From<&Member> for MemberResponse {
	fn from(m: &Member) -> Self {
		Self {
			user_id: m.user_id,
			name: m.name.clone(),
			email: m.email.clone(),
			role: m.role.clone(),
			owner: m.owner,
		}
	}
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct BorrowerResponse {
	/// A team that still has things on a server of this one.
	team: String,
	count: i64,
}

/// What the team still has, and so whether a delete is refused: the counts and the borrowers
/// are what `remove_team` checks, `blockers` its refusal sentences word for word.
#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct ResourcesResponse {
	applications: i64,
	databases: i64,
	models: i64,
	stacks: i64,
	buckets: i64,
	servers: i64,
	model_files: i64,
	tunnels: i64,
	dns_providers: i64,
	volume_sources: i64,
	control_plane_backup: bool,
	borrowers: Vec<BorrowerResponse>,
	deletable: bool,
	blockers: Vec<String>,
}

impl From<&TeamDetail> for ResourcesResponse {
	fn from(d: &TeamDetail) -> Self {
		let r = &d.resources;
		Self {
			applications: r.applications,
			databases: r.databases,
			models: r.models,
			stacks: r.stacks,
			buckets: r.buckets,
			servers: r.servers,
			model_files: r.model_files,
			tunnels: r.tunnels,
			dns_providers: r.dns_providers,
			volume_sources: r.volume_sources,
			control_plane_backup: r.control_plane_backup,
			borrowers: d
				.borrowers
				.iter()
				.map(|b| BorrowerResponse {
					team: b.name.clone(),
					count: b.count,
				})
				.collect(),
			deletable: d.blockers.is_empty(),
			blockers: d.blockers.clone(),
		}
	}
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct TeamDetailResponse {
	#[serde(flatten)]
	team: TeamResponse,
	member_list: Vec<MemberResponse>,
	resources: ResourcesResponse,
}

impl From<&TeamDetail> for TeamDetailResponse {
	fn from(d: &TeamDetail) -> Self {
		Self {
			team: TeamResponse::from(&d.team),
			member_list: d.members.iter().map(MemberResponse::from).collect(),
			resources: d.into(),
		}
	}
}

async fn list_users(
	State(s): State<AppState>,
	Administrator(admin): Administrator,
	Query(params): Query<ListParams>,
) -> AppResult<Json<Page<UserResponse>>> {
	let filter = Filter::from(params);
	let listing = service::users(&s.db, admin, &filter).await?;
	Ok(Json(page(&listing, &filter, |u| UserResponse::from(u))))
}

async fn get_user(
	State(s): State<AppState>,
	Administrator(admin): Administrator,
	Path(id): Path<UserId>,
) -> AppResult<Json<UserDetailResponse>> {
	let detail = service::user(&s.db, admin, id).await?;
	Ok(Json(UserDetailResponse::from(&detail)))
}

async fn suspend_user(
	State(s): State<AppState>,
	Administrator(admin): Administrator,
	Path(id): Path<UserId>,
) -> AppResult<Json<UserResponse>> {
	let row = service::suspend_user(&s.db, admin, id).await?;
	Ok(Json(UserResponse::from(&row)))
}

async fn unsuspend_user(
	State(s): State<AppState>,
	Administrator(admin): Administrator,
	Path(id): Path<UserId>,
) -> AppResult<Json<UserResponse>> {
	let row = service::unsuspend_user(&s.db, admin, id).await?;
	Ok(Json(UserResponse::from(&row)))
}

async fn reset_second_factor(
	State(s): State<AppState>,
	Administrator(admin): Administrator,
	Path(id): Path<UserId>,
) -> AppResult<Json<UserResponse>> {
	let row = service::reset_second_factors(&s.db, admin, id).await?;
	Ok(Json(UserResponse::from(&row)))
}

async fn delete_user(
	State(s): State<AppState>,
	Administrator(admin): Administrator,
	Path(id): Path<UserId>,
) -> AppResult<StatusCode> {
	service::delete_user(&s.db, admin, id).await?;
	Ok(StatusCode::NO_CONTENT)
}

async fn list_teams(
	State(s): State<AppState>,
	Administrator(admin): Administrator,
	Query(params): Query<ListParams>,
) -> AppResult<Json<Page<TeamResponse>>> {
	let filter = Filter::from(params);
	let listing = service::teams(&s.db, admin, &filter).await?;
	Ok(Json(page(&listing, &filter, |t| TeamResponse::from(t))))
}

async fn get_team(
	State(s): State<AppState>,
	Administrator(admin): Administrator,
	Path(id): Path<TeamId>,
) -> AppResult<Json<TeamDetailResponse>> {
	let detail = service::team(&s.db, admin, id).await?;
	Ok(Json(TeamDetailResponse::from(&detail)))
}

#[derive(Default, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct SuspendBody {
	/// Also stop everything that runs in the team.
	#[serde(default)]
	stop: bool,
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct StoppedResponse {
	applications: u32,
	databases: u32,
	models: u32,
	stacks: u32,
	buckets: u32,
	sandboxes: u32,
	failed: Vec<String>,
}

impl From<Stopped> for StoppedResponse {
	fn from(s: Stopped) -> Self {
		Self {
			applications: s.applications,
			databases: s.databases,
			models: s.models,
			stacks: s.stacks,
			buckets: s.buckets,
			sandboxes: s.sandboxes,
			failed: s.failed,
		}
	}
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct SuspendedResponse {
	#[serde(flatten)]
	team: TeamResponse,
	stopped: Option<StoppedResponse>,
}

async fn suspend_team(
	State(s): State<AppState>,
	Administrator(admin): Administrator,
	Path(id): Path<TeamId>,
	body: Option<Json<SuspendBody>>,
) -> AppResult<Json<SuspendedResponse>> {
	let stop = body.is_some_and(|Json(b)| b.stop);
	let done = service::suspend_team(&s, admin, id, stop).await?;
	Ok(Json(SuspendedResponse {
		team: TeamResponse::from(&done.team),
		stopped: done.stopped.map(Into::into),
	}))
}

async fn unsuspend_team(
	State(s): State<AppState>,
	Administrator(admin): Administrator,
	Path(id): Path<TeamId>,
) -> AppResult<Json<TeamResponse>> {
	let row = service::unsuspend_team(&s.db, admin, id).await?;
	Ok(Json(TeamResponse::from(&row)))
}

async fn delete_team(
	State(s): State<AppState>,
	Administrator(admin): Administrator,
	Path(id): Path<TeamId>,
) -> AppResult<StatusCode> {
	service::delete_team(&s, admin, id).await?;
	Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct TransferBody {
	user_id: UserId,
	password: String,
	code: Option<String>,
}

async fn transfer(
	State(s): State<AppState>,
	Administrator(admin): Administrator,
	Json(body): Json<TransferBody>,
) -> AppResult<StatusCode> {
	service::transfer(
		&s,
		admin,
		&Transfer {
			to: body.user_id,
			password: &body.password,
			code: body.code.as_deref(),
		},
	)
	.await?;
	Ok(StatusCode::NO_CONTENT)
}
