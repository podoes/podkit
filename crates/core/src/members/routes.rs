use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{delete, get, patch, post, put};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use super::invites::{self, Invite, Issued};
use super::roles::{self, Grant, Grantable, RoleDetail, RoleInput};
use super::{MemberDetail, service};
use crate::auth::AuthUser;
use crate::auth::tokens::TokenResponse;
use crate::auth::tokens::service as tokens;
use crate::error::AppResult;
use crate::ids::{ApiTokenId, RoleId, TeamId, TeamInviteId, UserId};
use crate::openapi::api;
use crate::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/members", get(api!(list)).post(api!(add)))
		.route(
			"/members/{user_id}",
			patch(api!(update_role => .status(204))).delete(api!(remove => .status(204))),
		)
		.route(
			"/members/{user_id}/api-tokens",
			get(api!(list_member_tokens)),
		)
		.route(
			"/members/{user_id}/api-tokens/{token_id}",
			delete(api!(revoke_member_token)),
		)
		.route(
			"/members/{user_id}/unlock",
			post(api!(unlock => .status(204))),
		)
		.route(
			"/roles",
			get(api!(list_roles)).post(api!(create_role => .status(201))),
		)
		.route(
			"/roles/{role_id}",
			put(api!(edit_role)).delete(api!(delete_role => .status(204))),
		)
		.route(
			"/invites",
			get(api!(list_invites)).post(api!(invite => .status(201))),
		)
		.route(
			"/invites/{invite_id}",
			delete(api!(revoke_invite => .status(204))),
		)
		.route("/invites/{invite_id}/resend", post(api!(resend_invite)))
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct AddMemberRequest {
	email: String,
	role_id: RoleId,
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct AddedMemberResponse {
	user_id: UserId,
	role_id: RoleId,
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "MembersMemberResponse"))]
struct MemberResponse {
	user_id: UserId,
	email: String,
	display_name: String,
	role_id: RoleId,
	role_name: String,
	joined_at: String,
	/// Where the member's picture is served, if they have one.
	avatar_url: Option<String>,
}

impl From<&MemberDetail> for MemberResponse {
	fn from(m: &MemberDetail) -> Self {
		Self {
			user_id: m.user_id,
			email: m.email.clone(),
			display_name: m.display_name.clone(),
			role_id: m.role_id,
			role_name: m.role_name.clone(),
			joined_at: m.joined_at.to_string(),
			avatar_url: m
				.avatar
				.as_deref()
				.map(|h| crate::avatars::user_url(m.user_id, h)),
		}
	}
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "MembersRevokedResponse"))]
struct RevokedResponse {
	id: ApiTokenId,
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct UpdateRoleRequest {
	role_id: RoleId,
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct RoleResponse {
	id: RoleId,
	name: String,
	/// `true` for the built-in roles every team gets, shared across all teams rather than
	/// owned by this one. They can't be changed or deleted.
	built_in: bool,
	/// How many of this team's members hold the role.
	members: i64,
	permissions: Vec<Grant>,
}

impl From<&RoleDetail> for RoleResponse {
	fn from(r: &RoleDetail) -> Self {
		Self {
			id: r.id,
			name: r.name.clone(),
			built_in: r.is_builtin(),
			members: r.members,
			permissions: r.permissions.clone(),
		}
	}
}

async fn add(
	State(s): State<AppState>,
	user: AuthUser,
	Path(team): Path<TeamId>,
	Json(body): Json<AddMemberRequest>,
) -> AppResult<Json<AddedMemberResponse>> {
	let member = service::add(&s.db, user.id, team, &body.email, body.role_id).await?;

	Ok(Json(AddedMemberResponse {
		user_id: member.user_id,
		role_id: member.role_id,
	}))
}

async fn list(
	State(s): State<AppState>,
	user: AuthUser,
	Path(team): Path<TeamId>,
) -> AppResult<Json<Vec<MemberResponse>>> {
	let members = service::list(&s.db, user.id, team).await?;
	Ok(Json(members.iter().map(MemberResponse::from).collect()))
}

async fn update_role(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, member_user)): Path<(TeamId, UserId)>,
	Json(body): Json<UpdateRoleRequest>,
) -> AppResult<StatusCode> {
	service::update_role(&s.db, user.id, team, member_user, body.role_id).await?;
	Ok(StatusCode::NO_CONTENT)
}

/// Removes a member from the team, with their API tokens in it. Caller must hold `delete
/// membership`; the team's only Owner stays (`409`).
async fn remove(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, member_user)): Path<(TeamId, UserId)>,
) -> AppResult<StatusCode> {
	service::remove(&s.db, user.id, team, member_user).await?;
	Ok(StatusCode::NO_CONTENT)
}

/// A member's API tokens in this team, without secrets. Caller must hold `read api_token`.
async fn list_member_tokens(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, member_user)): Path<(TeamId, UserId)>,
) -> AppResult<Json<Vec<TokenResponse>>> {
	let found = tokens::list_of_members(&s.db, user.id, team, Some(member_user)).await?;
	Ok(Json(
		found
			.iter()
			.map(|t| TokenResponse::from(&t.token))
			.collect(),
	))
}

/// Revokes one of a member's tokens in this team; it stops working at once. Caller must hold
/// `delete api_token`.
async fn revoke_member_token(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, member_user, id)): Path<(TeamId, UserId, ApiTokenId)>,
) -> AppResult<Json<RevokedResponse>> {
	let id = tokens::revoke_of_member(&s.db, user.id, team, member_user, id).await?;
	Ok(Json(RevokedResponse { id }))
}

/// Lists the roles assignable within a team: the built-in roles plus any
/// this team has defined, with what each allows. Lets the dashboard populate a role picker
/// for `POST/PATCH .../members`. Caller must hold `read role` on the team.
async fn list_roles(
	State(s): State<AppState>,
	user: AuthUser,
	Path(team): Path<TeamId>,
) -> AppResult<Json<Vec<RoleResponse>>> {
	let roles = roles::list(&s.db, user.id, team).await?;
	Ok(Json(roles.iter().map(RoleResponse::from).collect()))
}

/// Makes a role for the team. Caller must hold `create role` and every permission they give.
async fn create_role(
	State(s): State<AppState>,
	user: AuthUser,
	Path(team): Path<TeamId>,
	Json(body): Json<RoleInput>,
) -> AppResult<(StatusCode, Json<RoleResponse>)> {
	let role = roles::create(&s.db, user.id, team, body).await?;
	Ok((StatusCode::CREATED, Json(RoleResponse::from(&role))))
}

/// Renames a team role and replaces its permissions. Caller must hold `update role`.
async fn edit_role(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, role)): Path<(TeamId, RoleId)>,
	Json(body): Json<RoleInput>,
) -> AppResult<Json<RoleResponse>> {
	let role = roles::update(&s.db, user.id, team, role, body).await?;
	Ok(Json(RoleResponse::from(&role)))
}

/// Deletes a team role nobody holds. Caller must hold `delete role`.
async fn delete_role(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, role)): Path<(TeamId, RoleId)>,
) -> AppResult<StatusCode> {
	roles::delete(&s.db, user.id, team, role).await?;
	Ok(StatusCode::NO_CONTENT)
}

/// The permissions a role can hold, for any signed-in user building one.
pub fn permissions_router() -> Router<AppState> {
	Router::new().route("/permissions", get(api!(list_permissions)))
}

async fn list_permissions(
	State(s): State<AppState>,
	_user: AuthUser,
) -> AppResult<Json<Vec<Grantable>>> {
	Ok(Json(roles::grantable(&s.db).await?))
}

/// Clears a member's sign-in lockout. Caller must hold `update membership`.
async fn unlock(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, member_user)): Path<(TeamId, UserId)>,
) -> AppResult<StatusCode> {
	service::unlock(&s.db, user.id, team, member_user).await?;
	Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct InviteRequest {
	email: String,
	role_id: RoleId,
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct InviteResponse {
	id: TeamInviteId,
	email: String,
	role_id: RoleId,
	role_name: String,
	invited_by: Option<String>,
	created_at: String,
	expires_at: String,
	expired: bool,
}

impl From<&Invite> for InviteResponse {
	fn from(i: &Invite) -> Self {
		Self {
			id: i.id,
			email: i.email.clone(),
			role_id: i.role_id,
			role_name: i.role_name.clone(),
			invited_by: i.invited_by.clone(),
			created_at: i.created_at.to_string(),
			expires_at: i.expires_at.to_string(),
			expired: i.expired(time::OffsetDateTime::now_utc()),
		}
	}
}

/// A new or resent invite. `link` is there only when the email was not sent: the caller
/// passes it on, and it is never shown again.
#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct IssuedResponse {
	#[serde(flatten)]
	invite: InviteResponse,
	emailed: bool,
	link: Option<String>,
	note: Option<String>,
}

impl From<Issued> for IssuedResponse {
	fn from(i: Issued) -> Self {
		Self {
			invite: InviteResponse::from(&i.invite),
			emailed: i.emailed,
			link: i.link,
			note: i.note,
		}
	}
}

/// Open invites; caller must hold `read membership`.
async fn list_invites(
	State(s): State<AppState>,
	user: AuthUser,
	Path(team): Path<TeamId>,
) -> AppResult<Json<Vec<InviteResponse>>> {
	let invites = invites::list(&s.db, user.id, team).await?;
	Ok(Json(invites.iter().map(InviteResponse::from).collect()))
}

/// Invites an email address with a role; caller must hold `create membership`.
async fn invite(
	State(s): State<AppState>,
	user: AuthUser,
	Path(team): Path<TeamId>,
	Json(body): Json<InviteRequest>,
) -> AppResult<(StatusCode, Json<IssuedResponse>)> {
	let issued = invites::create(&s, user.id, team, &body.email, body.role_id).await?;
	Ok((StatusCode::CREATED, Json(issued.into())))
}

/// A new link for an invite, sent again; caller must hold `create membership`.
async fn resend_invite(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, id)): Path<(TeamId, TeamInviteId)>,
) -> AppResult<Json<IssuedResponse>> {
	let issued = invites::resend(&s, user.id, team, id).await?;
	Ok(Json(issued.into()))
}

/// Withdraws an invite; caller must hold `delete membership`.
async fn revoke_invite(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, id)): Path<(TeamId, TeamInviteId)>,
) -> AppResult<StatusCode> {
	invites::revoke(&s.db, user.id, team, id).await?;
	Ok(StatusCode::NO_CONTENT)
}
