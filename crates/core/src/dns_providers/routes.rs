//! `/api/v1/teams/{team}/dns-providers`. The use cases are in [`super::service`].

use axum::extract::{Path, State};
use axum::routing::{post, put};
use axum::{Json, Router};
use proto::DnsConfig;
use serde::{Deserialize, Serialize};

use super::service::{self, Input, Saved, TestInput};
use super::{DnsProvider, PushFailure};
use crate::auth::AuthUser;
use crate::error::AppResult;
use crate::ids::{DnsProviderId, ServerId, TeamId};
use crate::openapi::api;
use crate::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/", post(api!(create)).get(api!(list)))
		.route("/resend", post(api!(resend)))
		.route("/{id}", put(api!(update)).delete(api!(remove)))
		.route("/{id}/test", post(api!(test)))
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "DnsProvidersBody"))]
struct Body {
	name: String,
	zones: Vec<String>,
	config: DnsConfig,
	/// The TSIG secret, or the webhook's basic-auth password (user `podkit`). On an update, left out it keeps the stored one.
	#[serde(default)]
	secret: Option<String>,
}

impl From<Body> for Input {
	fn from(b: Body) -> Self {
		Self {
			name: b.name,
			zones: b.zones,
			config: b.config,
			secret: b.secret.filter(|s| !s.is_empty()),
		}
	}
}

/// No secret: it goes in once and does not come back out.
#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "DnsProvidersView"))]
struct View {
	id: DnsProviderId,
	name: String,
	zones: Vec<String>,
	config: DnsConfig,
	has_secret: bool,
	version: i64,
	created_at: String,
	updated_at: String,
}

impl From<&DnsProvider> for View {
	fn from(p: &DnsProvider) -> Self {
		Self {
			id: p.id,
			name: p.name.clone(),
			zones: p.zones.clone(),
			config: p.config.0.clone(),
			has_secret: p.secret.is_some(),
			version: p.version,
			created_at: p.created_at.to_string(),
			updated_at: p.updated_at.to_string(),
		}
	}
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "DnsProvidersFailure"))]
struct Failure {
	server: String,
	error: String,
}

fn failures(failed: &[PushFailure]) -> Vec<Failure> {
	failed
		.iter()
		.map(|f| Failure {
			server: f.server.clone(),
			error: f.error.clone(),
		})
		.collect()
}

/// The provider, and the servers that did not take it.
#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct SavedView {
	provider: View,
	failed: Vec<Failure>,
}

impl From<&Saved> for SavedView {
	fn from(s: &Saved) -> Self {
		Self {
			provider: View::from(&s.provider),
			failed: failures(&s.failed),
		}
	}
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct Pushed {
	failed: Vec<Failure>,
}

async fn create(
	State(s): State<AppState>,
	user: AuthUser,
	Path(team): Path<TeamId>,
	Json(body): Json<Body>,
) -> AppResult<Json<SavedView>> {
	let saved = service::create(&s, user.id, team, body.into()).await?;
	Ok(Json(SavedView::from(&saved)))
}

async fn list(
	State(s): State<AppState>,
	user: AuthUser,
	Path(team): Path<TeamId>,
) -> AppResult<Json<Vec<View>>> {
	let providers = service::list(&s.db, user.id, team).await?;
	Ok(Json(providers.iter().map(View::from).collect()))
}

async fn update(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, id)): Path<(TeamId, DnsProviderId)>,
	Json(body): Json<Body>,
) -> AppResult<Json<SavedView>> {
	let saved = service::update(&s, user.id, team, id, body.into()).await?;
	Ok(Json(SavedView::from(&saved)))
}

async fn remove(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, id)): Path<(TeamId, DnsProviderId)>,
) -> AppResult<Json<Pushed>> {
	let failed = service::remove(&s, user.id, team, id).await?;
	Ok(Json(Pushed {
		failed: failures(&failed),
	}))
}

#[derive(Deserialize, Default)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(default)]
#[cfg_attr(feature = "openapi", schemars(rename = "DnsProvidersTestBody"))]
struct TestBody {
	/// Where to run it; default a server that uses the provider.
	server_id: Option<ServerId>,
	/// One of the provider's zones; default the first.
	zone: Option<String>,
}

/// What a test found. Every step that ran says how it went; `ok` is false when one failed or the
/// record may be left behind.
#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct Tested {
	server: String,
	zone: String,
	ok: bool,
	#[serde(flatten)]
	report: proto::DnsTestReport,
}

/// Publishes, looks for and removes a TXT record through the provider.
async fn test(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, id)): Path<(TeamId, DnsProviderId)>,
	body: Option<Json<TestBody>>,
) -> AppResult<Json<Tested>> {
	let body = body.map(|Json(b)| b).unwrap_or_default();
	let input = TestInput {
		server_id: body.server_id,
		zone: body.zone,
	};
	let tested = service::test(&s, user.id, team, id, input).await?;
	Ok(Json(Tested {
		ok: tested.report.ok(),
		server: tested.server,
		zone: tested.zone,
		report: tested.report,
	}))
}

/// Sends every provider to every server of the team again.
async fn resend(
	State(s): State<AppState>,
	user: AuthUser,
	Path(team): Path<TeamId>,
) -> AppResult<Json<Pushed>> {
	let failed = service::resend(&s, user.id, team).await?;
	Ok(Json(Pushed {
		failed: failures(&failed),
	}))
}
