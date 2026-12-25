use axum::{
	Json, Router,
	extract::State,
	http::{HeaderMap, StatusCode},
	routing::{get, post},
};
use serde::{Deserialize, Serialize};
use tower_cookies::Cookies;
use zeroize::Zeroizing;

use super::{AuthUser, SessionToken, cookie, password, service, session, users};
use crate::audit::{Diff, Target};
use crate::openapi::api;
use crate::throttle::{self, Who};
use crate::{error::ServerError, state::AppState};

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/register", post(api!(register => .status(201))))
		.route("/login", post(api!(login)))
		.route("/logout", post(api!(logout => .status(204))))
		.route("/password", post(api!(change_password)))
		.route(
			"/password/forgot",
			post(api!(forgot_password => .status(202))),
		)
		.route(
			"/password/reset",
			post(api!(reset_password => .status(204))),
		)
		.route("/invites/accept", post(api!(accept_invite)))
}

/// `GET /me`: who the caller is. Outside `/auth` because tokens may not reach that.
pub fn me_router() -> Router<AppState> {
	Router::new().route("/me", get(api!(me)))
}

/// The caller, and for an API token what it may do. Never carries the secret.
#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct MeResponse {
	id: crate::ids::UserId,
	name: String,
	email: String,
	/// `None` for a session.
	token: Option<MeToken>,
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct MeToken {
	id: crate::ids::ApiTokenId,
	team_id: crate::ids::TeamId,
	scopes: Vec<&'static str>,
	/// Empty means every project of the team.
	project_ids: Vec<crate::ids::ProjectId>,
}

/// Says who the caller is: the account, and the scopes and limits of the token used, so a
/// command line can show them and tell what it may do before it tries. Any signed-in
/// caller may ask about themselves; a token needs only `read`.
async fn me(State(s): State<AppState>, user: AuthUser) -> Result<Json<MeResponse>, ServerError> {
	let name = users::name_of(&s.db, user.id).await?;
	let email = users::email_of(&s.db, user.id).await?;
	let (Some(name), Some(email)) = (name, email) else {
		return Err(ServerError::InvalidToken);
	};
	Ok(Json(MeResponse {
		id: user.id,
		name,
		email,
		token: user.grant.map(|g| MeToken {
			id: g.token,
			team_id: g.team,
			scopes: g.scopes.iter().map(|s| s.as_str()).collect(),
			project_ids: g.projects,
		}),
	}))
}

fn hashing_failed(e: &anyhow::Error) -> ServerError {
	tracing::error!(error = %format!("{e:#}"), "password hashing failed");
	ServerError::Internal
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct RegisterRequest {
	name: String,
	email: String,
	password: String,
	/// The first-run setup token from podkit's log; needed only while no account exists.
	#[serde(default)]
	setup_token: Option<String>,
	/// The token of an invite link: signs up the invited address whatever the registration
	/// policy says, and joins its team.
	#[serde(default)]
	invite: Option<String>,
}

async fn register(
	State(s): State<AppState>,
	Json(body): Json<RegisterRequest>,
) -> Result<StatusCode, ServerError> {
	if let Some(invite) = body.invite.as_deref() {
		crate::members::invites::sign_up(
			&s.db,
			invite,
			&body.name,
			Some(&body.email),
			&body.password,
		)
		.await?;
		return Ok(StatusCode::CREATED);
	}
	service::register(
		&s.db,
		s.config.registration,
		&s.setup,
		service::SignUp {
			name: &body.name,
			email: &body.email,
			password: &body.password,
			setup_token: body.setup_token.as_deref(),
		},
	)
	.await?;

	Ok(StatusCode::CREATED)
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct AcceptInviteRequest {
	token: String,
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct AcceptedInvite {
	team_id: crate::ids::TeamId,
}

/// Joins the team of an invite for the signed-in person's own address. A session only: the
/// token gate keeps API tokens out of `/auth`.
async fn accept_invite(
	State(s): State<AppState>,
	user: AuthUser,
	Json(body): Json<AcceptInviteRequest>,
) -> Result<Json<AcceptedInvite>, ServerError> {
	let team_id = crate::members::invites::accept(&s.db, user.id, &body.token).await?;
	Ok(Json(AcceptedInvite { team_id }))
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Credentials {
	pub email: String,
	pub password: String,
	/// A code from the authenticator app, or a recovery code, for an account with two-step
	/// verification. Without one such an account is told to send it.
	#[serde(default)]
	pub code: Option<String>,
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "AuthLoginResponse"))]
struct LoginResponse {
	token: String,
}

async fn login(
	State(s): State<AppState>,
	cookies: Cookies,
	headers: HeaderMap,
	Json(body): Json<Credentials>,
) -> Result<Json<LoginResponse>, ServerError> {
	let token = log_in(&s, &cookies, &headers, body).await?;
	Ok(Json(LoginResponse { token }))
}

/// podkit serves plain HTTP; HTTPS ends at a reverse proxy, which reports the
/// original scheme in `X-Forwarded-Proto`. A client forging the header only
/// makes its own cookie stricter.
pub fn reached_over_https(headers: &HeaderMap) -> bool {
	headers
		.get("x-forwarded-proto")
		.and_then(|v| v.to_str().ok())
		.and_then(|v| v.split(',').next())
		.is_some_and(|proto| proto.trim().eq_ignore_ascii_case("https"))
}

/// Somebody whose password was checked: who they are, and the version of the password that
/// was right ([`users`] `password_version`). A session or second step opened for them is
/// refused when the password was changed or reset in between, so a sign-in that was already
/// hashing the old password when a reset landed does not outlive it.
#[derive(Debug, Clone, Copy)]
pub struct Verified {
	pub user: crate::ids::UserId,
	pub(crate) version: i64,
}

impl Verified {
	pub(crate) const fn version(&self) -> i64 {
		self.version
	}

	pub(crate) const fn new(user: crate::ids::UserId, version: i64) -> Self {
		Self { user, version }
	}
}

/// Checks an email and password and says whose they are; no session is opened.
pub async fn verify_password(
	db: &sqlx::PgPool,
	email: &str,
	password: String,
) -> Result<Verified, ServerError> {
	// The hash and its version come from one row, so the version is the one the hash belongs to.
	let found = sqlx::query_as::<_, (crate::ids::UserId, String, i64)>(
		"SELECT id, password_hash, password_version FROM users WHERE email = $1",
	)
	.bind(email)
	.fetch_optional(db)
	.await?;
	// An email nobody has is counted and locked like one somebody has, so neither the
	// answer nor the timing says which exist (SEC-01).
	let attempt = throttle::begin(db, Who::of_email(found.as_ref().map(|u| u.0), email)).await?;
	let Some((id, hash, version)) = found else {
		// Run verify anyway to prevent timing-based user enumeration
		crypto::verify_unknown(Zeroizing::new(password)).await.ok();
		attempt.fail().await;
		return Err(ServerError::InvalidCredentials);
	};

	// An account made by an identity provider has a random password nobody knows: this
	// cannot succeed for it, and says the same as a wrong one.
	let valid = crypto::verify(Zeroizing::new(password), hash)
		.await
		.map_err(|e| hashing_failed(&e))?;
	attempt.finish(valid).await;
	if !valid {
		return Err(ServerError::InvalidCredentials);
	}
	Ok(Verified::new(id, version))
}

/// Opens a session for `user`, sets the cookie and records the sign-in in the audit log
/// of the person's teams. Returns the session token. Whatever proves who the person is
/// (an identity provider, a passkey, a second factor) has happened before.
pub async fn open_session(
	s: &AppState,
	cookies: &Cookies,
	headers: &HeaderMap,
	user: crate::ids::UserId,
	method: session::Method,
) -> Result<String, ServerError> {
	open(s, cookies, headers, user, method, None).await
}

/// [`open_session`] for somebody whose password was just checked: refused (as wrong
/// credentials) when the password was changed or reset since.
pub async fn open_session_verified(
	s: &AppState,
	cookies: &Cookies,
	headers: &HeaderMap,
	who: &Verified,
	method: session::Method,
) -> Result<String, ServerError> {
	open(s, cookies, headers, who.user, method, Some(who.version)).await
}

async fn open(
	s: &AppState,
	cookies: &Cookies,
	headers: &HeaderMap,
	user: crate::ids::UserId,
	method: session::Method,
	version: Option<i64>,
) -> Result<String, ServerError> {
	let token = session::create_checked(&s.db, user, method, version).await?;
	cookie::start(cookies, headers, &token);
	// A full sign-in: the account's wrong guesses so far no longer count.
	throttle::clear_account(&s.db, user).await;
	super::record_everywhere(
		&s.db,
		user,
		"session.login",
		Target::none("session").named(format!("({})", method.as_str())),
		Diff::new().set("method", method.as_str()),
	)
	.await;
	Ok(token)
}

/// Verifies credentials, opens a session and sets the `session` cookie.
/// Returns the session token. An account with two-step verification must send `code`
/// (the JSON API has no second page to ask on); a person who has only a passkey signs in
/// on the web or with an API token.
pub async fn log_in(
	s: &AppState,
	cookies: &Cookies,
	headers: &HeaderMap,
	body: Credentials,
) -> Result<String, ServerError> {
	let code = body.code.clone();
	let who = verify_password(&s.db, &body.email, body.password).await?;
	let user = who.user;
	if crate::two_factor::service::enrolled(&s.db, user).await? {
		let Some(code) = code.filter(|c| !c.trim().is_empty()) else {
			return Err(ServerError::TwoFactorCodeRequired);
		};
		let attempt = throttle::begin(&s.db, Who::User(user)).await?;
		let right = crate::two_factor::service::check_code(s, user, &code).await?;
		attempt.finish(right).await;
		if !right {
			super::record_everywhere(
				&s.db,
				user,
				"session.login_failed",
				Target::none("session").named("(second factor)"),
				Diff::new().set("method", "password"),
			)
			.await;
			return Err(ServerError::InvalidCredentials);
		}
	}
	open_session_verified(s, cookies, headers, &who, session::Method::Password).await
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct ChangePasswordRequest {
	current_password: String,
	new_password: String,
	/// A code from the authenticator app, or a recovery code; needed for an account with
	/// two-step verification.
	#[serde(default)]
	code: Option<String>,
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct PasswordChanged {
	/// How many other sessions were signed out.
	sessions_ended: u64,
}

/// Changes the signed-in person's password and signs out their other sessions. A session
/// only: the token gate keeps API tokens out of `/auth`.
async fn change_password(
	State(s): State<AppState>,
	user: AuthUser,
	SessionToken(token): SessionToken,
	Json(body): Json<ChangePasswordRequest>,
) -> Result<Json<PasswordChanged>, ServerError> {
	let sessions_ended = password::change(
		&s,
		user.id,
		&token,
		password::Change {
			current: &body.current_password,
			new: &body.new_password,
			code: body.code.as_deref(),
		},
	)
	.await?;
	Ok(Json(PasswordChanged { sessions_ended }))
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct ForgotPasswordRequest {
	email: String,
}

/// Asks for a reset link by email. `202` whether or not the address has an account.
async fn forgot_password(
	State(s): State<AppState>,
	Json(body): Json<ForgotPasswordRequest>,
) -> Result<StatusCode, ServerError> {
	password::request_reset(&s, &body.email).await?;
	Ok(StatusCode::ACCEPTED)
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct ResetPasswordRequest {
	token: String,
	password: String,
}

/// Sets a new password with the token from a reset link.
async fn reset_password(
	State(s): State<AppState>,
	Json(body): Json<ResetPasswordRequest>,
) -> Result<StatusCode, ServerError> {
	password::reset(&s, &body.token, &body.password).await?;
	Ok(StatusCode::NO_CONTENT)
}

async fn logout(
	State(s): State<AppState>,
	cookies: Cookies,
	_user: AuthUser,
	SessionToken(token): SessionToken,
) -> Result<StatusCode, ServerError> {
	log_out(&s, &cookies, &token).await?;
	Ok(StatusCode::NO_CONTENT)
}

/// Revokes the session and clears the `session` cookie.
pub async fn log_out(s: &AppState, cookies: &Cookies, token: &str) -> Result<(), ServerError> {
	session::revoke(&s.db, token).await?;

	cookie::clear(cookies);
	Ok(())
}
