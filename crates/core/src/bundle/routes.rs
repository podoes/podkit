//! The JSON API of bundles. An export answers with the bundle; an import takes it as the
//! request body, with the key and the choices in the `x-podkit-bundle` header (base64 of
//! a JSON object), so that neither is ever in a URL or a log.

use std::convert::Infallible;

use age::secrecy::SecretString;
use axum::Router;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use base64::Engine as _;
use serde::Deserialize;
use serde_json::json;

use super::export::{self, Options};
use super::format::{Key, Seal};
use super::import::{self, Applying};
use crate::auth::AuthUser;
use crate::auth::tokens::Scope;
use crate::error::{AppResult, ServerError};
use crate::ids::{ProjectId, TeamId, UserId};
use crate::openapi::api;
use crate::state::AppState;

/// The header an import's key and choices are in.
const HEADER: &str = "x-podkit-bundle";

#[cfg(feature = "openapi")]
#[derive(serde::Serialize, schemars::JsonSchema)]
/// An import refused: nothing was changed.
struct BundleRefused {
	error: String,
	plan: super::import::Plan,
}

/// Under `/teams/{team_id}/projects/{project_id}`.
pub fn export_router() -> Router<AppState> {
	Router::new().route(
		"/bundle-export",
		post(api!(opaque export_bundle => .download("application/octet-stream"))),
	)
}

/// Under `/teams/{team_id}/bundles`.
pub fn import_router() -> Router<AppState> {
	Router::new()
		.route("/plan", post(api!(opaque plan => .header("x-podkit-bundle", true, "The key and the choices: base64 of a JSON object.").json::<super::import::Plan>())))
		.route("/apply", post(api!(opaque apply => .header("x-podkit-bundle", true, "The key and the choices: base64 of a JSON object.").ndjson::<proto::Event>().also::<BundleRefused>(422))))
}

#[derive(Deserialize, Default)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(default, deny_unknown_fields)]
struct ExportBody {
	passphrase: Option<String>,
	recipient: Option<String>,
	stop: bool,
}

fn need(user: &AuthUser, scope: Scope, name: &'static str) -> AppResult<()> {
	match &user.grant {
		Some(grant) if !grant.allows(scope) => Err(ServerError::MissingScope(name)),
		_ => Ok(()),
	}
}

/// The shortest passphrase a bundle is sealed with. An import takes any.
pub const MIN_PASSPHRASE: usize = 12;

/// What the bundle is sealed to, from exactly one of the two.
///
/// # Errors
/// Neither, both, or a passphrase shorter than [`MIN_PASSPHRASE`].
pub fn seal_of(passphrase: Option<String>, recipient: Option<String>) -> AppResult<Seal> {
	match (
		passphrase.filter(|p| !p.is_empty()),
		recipient.filter(|r| !r.trim().is_empty()),
	) {
		(Some(passphrase), None) if passphrase.chars().count() < MIN_PASSPHRASE => {
			Err(ServerError::Validation(format!(
				"the passphrase needs at least {MIN_PASSPHRASE} characters: it is all that protects the secrets and data"
			)))
		}
		(Some(passphrase), None) => Ok(Seal::Passphrase(SecretString::from(passphrase))),
		(None, Some(recipient)) => Ok(Seal::Recipient(recipient)),
		_ => Err(ServerError::Validation(
			"give a passphrase or an age public key, one of the two".to_owned(),
		)),
	}
}

/// The download of a bundle of `project`.
///
/// # Errors
/// As [`export::export`].
pub async fn download(
	state: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	options: Options,
) -> AppResult<Response> {
	let (slug, rx) = export::export(state, user, team, project, options).await?;
	let body = Body::from_stream(futures_util::stream::unfold(rx, |mut rx| async move {
		rx.recv().await.map(|item| (item, rx))
	}));
	Ok((
		[
			(header::CONTENT_TYPE, "application/octet-stream".to_owned()),
			(
				header::CONTENT_DISPOSITION,
				format!("attachment; filename=\"{slug}.podkit\""),
			),
		],
		body,
	)
		.into_response())
}

async fn export_bundle(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project)): Path<(TeamId, ProjectId)>,
	axum::Json(body): axum::Json<ExportBody>,
) -> AppResult<Response> {
	if body.stop {
		need(&user, Scope::Deploy, "deploy")?;
	}
	let options = Options {
		seal: seal_of(body.passphrase, body.recipient)?,
		stop: body.stop,
	};
	download(&s, user.id, team, project, options).await
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct ImportHeader {
	passphrase: Option<String>,
	identity: Option<String>,
	servers: std::collections::BTreeMap<String, String>,
	deploy: bool,
}

fn choices(headers: &HeaderMap) -> AppResult<(Key, import::Options)> {
	let bad = || ServerError::Validation(format!("the {HEADER} header is missing or not valid"));
	let raw = headers.get(HEADER).ok_or_else(bad)?;
	let json = base64::engine::general_purpose::STANDARD
		.decode(raw.as_bytes())
		.map_err(|_| bad())?;
	let h: ImportHeader = serde_json::from_slice(&json).map_err(|_| bad())?;
	let key = match (h.passphrase, h.identity) {
		(Some(passphrase), None) => Key::Passphrase(SecretString::from(passphrase)),
		(None, Some(identity)) => Key::Identity(SecretString::from(identity)),
		_ => {
			return Err(ServerError::Validation(
				"give the passphrase or the age identity of the bundle, one of the two".to_owned(),
			));
		}
	};
	Ok((
		key,
		import::Options {
			servers: h.servers,
			deploy: h.deploy,
		},
	))
}

async fn plan(
	State(s): State<AppState>,
	user: AuthUser,
	Path(team): Path<TeamId>,
	headers: HeaderMap,
	body: Body,
) -> AppResult<Response> {
	let (key, options) = choices(&headers)?;
	let plan = import::plan(&s, user.id, team, body, key, options).await?;
	Ok(axum::Json(plan).into_response())
}

async fn apply(
	State(s): State<AppState>,
	user: AuthUser,
	Path(team): Path<TeamId>,
	headers: HeaderMap,
	body: Body,
) -> AppResult<Response> {
	let (key, options) = choices(&headers)?;
	if options.deploy {
		need(&user, Scope::Deploy, "deploy")?;
	}
	Ok(
		match import::apply(&s, user.id, team, body, key, options).await? {
			Applying::Refused(plan) => (
				StatusCode::UNPROCESSABLE_ENTITY,
				axum::Json(
					json!({ "error": "the plan has issues; nothing was changed", "plan": plan }),
				),
			)
				.into_response(),
			Applying::Running(rx) => {
				let lines = futures_util::stream::unfold(rx, |mut rx| async move {
					let event = rx.recv().await?;
					let mut line = serde_json::to_string(&event).unwrap_or_default();
					line.push('\n');
					Some((Ok::<_, Infallible>(line), rx))
				});
				(
					[(header::CONTENT_TYPE, "application/x-ndjson")],
					Body::from_stream(lines),
				)
					.into_response()
			}
		},
	)
}
