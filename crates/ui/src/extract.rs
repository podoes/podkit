//! Request extractors for the web UI. They differ from the API's `AuthUser`
//! in what a failure looks like: a navigation is redirected to the sign-in
//! page or shown an error page, a Datastar action gets an SSE message.

use std::fmt::Write as _;

use axum::extract::{FromRequestParts, RawPathParams};
use axum::http::{Method, request::Parts};
use axum::response::{IntoResponse, Redirect, Response};

use super::{error, shell, sse};
use podkit_core::auth::permission::{self, Action, Permissions, Resource as Perm};
use podkit_core::auth::{SessionToken, session, users};
use podkit_core::environments::{self, Environment};
use podkit_core::error::ServerError;
use podkit_core::ids::{
	ApplicationId, DatabaseId, EnvironmentId, ModelId, ProjectId, StackId, TeamId, UserId,
};
use podkit_core::projects::nav::NavProject;
use podkit_core::projects::{self, Project};
use podkit_core::servers::AgentSummary;
use podkit_core::sidebar::{self, LiveDeploy, Prefs as SidePrefs, ResourceRef};
use podkit_core::state::AppState;
use podkit_core::teams::{self, Team};
use serde::{Deserialize, Deserializer};
use serde_json::Value;

/// A signal value as text, whether Datastar sent it as a string, a number or nothing.
pub fn text_or_number<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
	Ok(match Value::deserialize(d)? {
		Value::String(s) => s,
		Value::Number(n) => n.to_string(),
		_ => String::new(),
	})
}

/// `None` for an empty field; `what` names the field in the refusal.
pub fn optional_number<T: std::str::FromStr>(
	raw: &str,
	what: &str,
) -> Result<Option<T>, ServerError> {
	let raw = raw.trim();
	if raw.is_empty() {
		return Ok(None);
	}
	raw.parse()
		.map(Some)
		.map_err(|_| ServerError::Validation(format!("{what} must be a number.")))
}

fn is_navigation(method: &Method) -> bool {
	method == Method::GET || method == Method::HEAD
}

/// Percent-encodes everything but unreserved characters, for a query value.
fn encode_component(s: &str) -> String {
	let mut out = String::with_capacity(s.len());
	for b in s.bytes() {
		if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
			out.push(char::from(b));
		} else {
			let _ = write!(out, "%{b:02X}");
		}
	}
	out
}

/// Where to send someone without a session. A navigation comes back to where
/// it was after sign-in; an action just opens the sign-in page.
fn to_login(parts: &Parts) -> Response {
	if !is_navigation(&parts.method) {
		return sse::redirect("/login").into_response();
	}
	let target = parts.uri.path_and_query().map_or("/", |pq| pq.as_str());
	if target == "/" {
		Redirect::to("/login").into_response()
	} else {
		Redirect::to(&format!("/login?next={}", encode_component(target))).into_response()
	}
}

/// The signed-in user behind the `session` cookie.
#[derive(Debug, Clone)]
pub struct UiUser {
	pub id: UserId,
	pub name: String,
	/// Hash of their picture, when they have one.
	pub avatar: Option<String>,
}

impl FromRequestParts<AppState> for UiUser {
	type Rejection = Response;

	async fn from_request_parts(
		parts: &mut Parts,
		state: &AppState,
	) -> Result<Self, Self::Rejection> {
		let Ok(SessionToken(token)) = SessionToken::from_request_parts(parts, state).await else {
			return Err(to_login(parts));
		};
		let id = match session::resolve(&state.db, &token).await {
			Ok(Some(id)) => id,
			Ok(None) => return Err(to_login(parts)),
			Err(e) => return Err(error::respond(&parts.method, None, &e.into())),
		};
		let header = match users::header_of(&state.db, id).await {
			Ok(Some(header)) => header,
			Ok(None) => return Err(to_login(parts)),
			Err(e) => return Err(error::respond(&parts.method, None, &e.into())),
		};
		Ok(Self {
			id,
			name: header.name,
			avatar: header.avatar,
		})
	}
}

/// The signed-in user inside one of their teams, with what they may do there.
/// Someone outside the team gets the 404 page, exactly as if it didn't exist.
#[derive(Debug, Clone)]
pub struct TeamCtx {
	pub user: UiUser,
	pub team: Team,
	pub perms: Permissions,
	/// Every team the user belongs to, for the switcher.
	pub teams: Vec<Team>,
	/// The request path, so the sidebar can mark the current page.
	pub path: String,
	/// The project (and environment) the page is about, when its path names one the
	/// user may read; the header's switchers are built from it.
	pub scope: Option<ProjectScope>,
	/// Events the user has not read yet, for the bell. Counted on page loads only.
	pub unread: i64,
	/// The team's servers at a glance, for the sidebar's server card. Read on page loads
	/// only, and only for someone who may read servers.
	pub agents: Option<AgentSummary>,
	/// Memory in use and in total on those servers, in bytes; `None` without recent samples.
	pub memory: Option<(i64, i64)>,
	/// The team's projects and their resources' states, for the sidebar. Read on page loads
	/// only.
	pub nav: Vec<NavProject>,
	/// How the person arranged the sidebar. Like the two below, read on page loads only.
	pub side: SidePrefs,
	/// The deployment the sidebar's card is about.
	pub live: Option<LiveDeploy>,
	/// Uptime checks down and scheduled jobs that failed, for Monitoring's badge.
	pub wrong: sidebar::Wrong,
	/// Whether the user may create a team (`TEAM_CREATION`); the switcher offers it only then.
	pub can_create_team: bool,
	/// Whether the person is the instance administrator; the menu offers Administration
	/// only then.
	pub instance_admin: bool,
}

/// A project page's place in the hierarchy: the project and the
/// environment in view (`?environment=<id>`, else the project's first).
#[derive(Debug, Clone)]
pub struct ProjectScope {
	pub project: Project,
	pub environments: Vec<Environment>,
	pub environment: Environment,
}

/// The resource a page is about, named by its path parameter.
#[derive(Debug, Clone, Copy)]
enum Resource {
	App(ApplicationId),
	Database(DatabaseId),
	Stack(StackId),
	Model(ModelId),
}

impl Resource {
	/// The environment the resource lives in; `None` when it is not found (the page's
	/// own handler reports that).
	async fn environment(
		self,
		state: &AppState,
		team: TeamId,
		project: ProjectId,
	) -> Option<EnvironmentId> {
		use podkit_core::scope;
		let db = &state.db;
		match self {
			Self::App(id) => scope::application(db, team, project, id)
				.await
				.ok()
				.map(|r| r.environment_id),
			Self::Database(id) => scope::database(db, team, project, id)
				.await
				.ok()
				.map(|r| r.environment_id),
			Self::Stack(id) => scope::stack(db, team, project, id)
				.await
				.ok()
				.map(|r| r.environment_id),
			Self::Model(id) => scope::model(db, team, project, id)
				.await
				.ok()
				.map(|r| r.environment_id),
		}
	}
}

impl ProjectScope {
	/// Best effort: a failure leaves the header without switchers, and the page's own
	/// handler reports the real error. Only navigations pay for it.
	async fn load(
		parts: &Parts,
		state: &AppState,
		user: UserId,
		team: TeamId,
		project: Option<ProjectId>,
		env_slug: Option<&str>,
		resource: Option<Resource>,
	) -> Option<Self> {
		// Datastar fragments (polls, previews) never render the header.
		if !is_navigation(&parts.method) || parts.headers.contains_key("datastar-request") {
			return None;
		}
		let project_id = project?;
		let wanted = parts.uri.query().and_then(|q| {
			url::form_urlencoded::parse(q.as_bytes())
				.find(|(k, _)| k == "environment")
				.and_then(|(_, v)| v.parse::<i64>().ok())
				.map(EnvironmentId)
		});
		let project = projects::service::find(&state.db, user, team, project_id)
			.await
			.ok()?;
		let environments = environments::service::list(&state.db, user, team, project_id)
			.await
			.ok()?;
		// The path names the environment (`/projects/{p}/{env_slug}`) on an environment's
		// own page; `?environment=<id>` picks it on the project's other pages.
		// A resource's own pages sit in the environment the resource lives in.
		let resource_environment = match (resource, wanted) {
			(Some(resource), None) => resource.environment(state, team, project_id).await,
			_ => None,
		};
		let environment = environments
			.iter()
			.find(|e| env_slug.is_some_and(|slug| e.slug == slug))
			.or_else(|| environments.iter().find(|e| Some(e.id) == wanted))
			.or_else(|| {
				environments
					.iter()
					.find(|e| Some(e.id) == resource_environment)
			})
			.or_else(|| environments.first())?
			.clone();
		Some(Self {
			project,
			environments,
			environment,
		})
	}
}

/// Whether the person is the instance administrator; a failed lookup hides the menu entry.
/// Only a page navigation asks.
async fn is_admin(state: &AppState, parts: &Parts, user: &UiUser) -> bool {
	is_navigation(&parts.method)
		&& podkit_core::quotas::service::is_instance_admin(&state.db, user.id)
			.await
			.unwrap_or(false)
}

/// A page load, not an action and not a Datastar fragment: only it renders the shell.
fn is_page_load(parts: &Parts) -> bool {
	is_navigation(&parts.method) && !parts.headers.contains_key("datastar-request")
}

/// The sidebar's figures, from what the status sync and the sampler stored: the shell never
/// reaches an agent. A failure only hides the card.
async fn servers_of(
	state: &AppState,
	parts: &Parts,
	perms: &Permissions,
	team: TeamId,
) -> (Option<AgentSummary>, Option<(i64, i64)>) {
	if !is_navigation(&parts.method) || !perms.can(Action::Read, Perm::Server) {
		return (None, None);
	}
	let agents = podkit_core::servers::agent_summary(&state.db, team)
		.await
		.ok();
	let memory = if is_page_load(parts) {
		podkit_core::servers::memory_in_use(&state.db, team)
			.await
			.ok()
			.flatten()
	} else {
		None
	};
	(agents, memory)
}

/// The sidebar's projects and resources; a failure only leaves them out.
async fn nav_of(
	state: &AppState,
	parts: &Parts,
	perms: &Permissions,
	team: TeamId,
) -> Vec<NavProject> {
	if !is_page_load(parts) {
		return Vec::new();
	}
	podkit_core::projects::nav::sidebar(&state.db, perms, team)
		.await
		.unwrap_or_default()
}

impl Resource {
	fn side_ref(self) -> ResourceRef {
		use podkit_core::projects::overview::ResourceKind as Kind;
		let (kind, id) = match self {
			Self::App(id) => (Kind::Application, id.0),
			Self::Database(id) => (Kind::Database, id.0),
			Self::Stack(id) => (Kind::Stack, id.0),
			Self::Model(id) => (Kind::Model, id.0),
		};
		ResourceRef { kind, id }
	}
}

impl TeamCtx {
	/// What the sidebar says beyond the project list. A failure only leaves it out: none of
	/// it may fail a page.
	async fn load_side(&mut self, state: &AppState) {
		let (db, team) = (&state.db, self.team.id);
		self.side = sidebar::load(db, self.user.id, team)
			.await
			.unwrap_or_default();
		self.live = sidebar::live_deploy(db, &self.perms, team, shell::dismissed_deploy())
			.await
			.unwrap_or_default();
		self.wrong = sidebar::wrong_count(db, &self.perms, team)
			.await
			.unwrap_or_default();
	}

	/// Everything the sidebar shows, for the requests that only re-render it (they are not
	/// page loads, so the extractor read none of it).
	pub async fn load_shell(&mut self, state: &AppState) {
		let (db, team) = (&state.db, self.team.id);
		self.nav = podkit_core::projects::nav::sidebar(db, &self.perms, team)
			.await
			.unwrap_or_default();
		if self.perms.can(Action::Read, Perm::Server) {
			self.agents = podkit_core::servers::agent_summary(db, team).await.ok();
			self.memory = podkit_core::servers::memory_in_use(db, team)
				.await
				.ok()
				.flatten();
		}
		self.load_side(state).await;
	}
}

/// Whether the switcher offers "New team"; a failed lookup hides it.
async fn may_create_team(state: &AppState, user: &UiUser) -> bool {
	teams::service::can_create(&state.db, state.config.team_creation, user.id)
		.await
		.unwrap_or(false)
}

impl FromRequestParts<AppState> for TeamCtx {
	type Rejection = Response;

	#[allow(
		clippy::too_many_lines,
		reason = "one read of everything a team page needs"
	)]
	async fn from_request_parts(
		parts: &mut Parts,
		state: &AppState,
	) -> Result<Self, Self::Rejection> {
		let user = UiUser::from_request_parts(parts, state).await?;
		let fail = |parts: &Parts, user: &UiUser, e: ServerError| {
			error::respond(&parts.method, Some(user), &e)
		};

		let (team_id, project_id, env_slug, resource) =
			match RawPathParams::from_request_parts(parts, state).await {
				Ok(params) => {
					let id = |name: &str| {
						params
							.iter()
							.find(|(k, _)| *k == name)
							.and_then(|(_, v)| v.parse::<i64>().ok())
					};
					let slug = params
						.iter()
						.find(|(k, _)| *k == "env_slug")
						.map(|(_, v)| v.to_owned());
					(
						id("team_id"),
						id("project_id").map(ProjectId),
						slug,
						id("app_id")
							.map(|n| Resource::App(ApplicationId(n)))
							.or_else(|| {
								id("database_id").map(|n| Resource::Database(DatabaseId(n)))
							})
							.or_else(|| id("stack_id").map(|n| Resource::Stack(StackId(n))))
							.or_else(|| id("model_id").map(|n| Resource::Model(ModelId(n)))),
					)
				}
				Err(_) => (None, None, None, None),
			};
		let Some(team_id) = team_id.map(TeamId) else {
			return Err(fail(parts, &user, ServerError::NotFound));
		};

		let perms = permission::granted(&state.db, user.id, team_id)
			.await
			.map_err(|e| fail(parts, &user, e))?;
		if !perms.is_member() {
			return Err(fail(parts, &user, ServerError::NotFound));
		}
		// A team that requires two-step verification, past its grace period, lets a member
		// without one reach nothing but their own Account pages, where they can set it up.
		let account = format!("/teams/{team_id}/account");
		let path = parts.uri.path();
		if path != account
			&& !path.starts_with(&format!("{account}/"))
			&& podkit_core::two_factor::policy::blocks(&state.db, user.id, team_id)
				.await
				.unwrap_or(false)
		{
			let to = format!("{account}/security");
			return Err(if is_navigation(&parts.method) {
				Redirect::to(&to).into_response()
			} else {
				sse::redirect(&to).into_response()
			});
		}
		let teams = teams::list_for_user(&state.db, user.id)
			.await
			.map_err(|e| fail(parts, &user, e.into()))?;
		let Some(team) = teams.iter().find(|t| t.id == team_id).cloned() else {
			return Err(fail(parts, &user, ServerError::NotFound));
		};

		let path = parts.uri.path().to_owned();
		let scope = ProjectScope::load(
			parts,
			state,
			user.id,
			team_id,
			project_id,
			env_slug.as_deref(),
			resource,
		)
		.await;

		let unread = if is_navigation(&parts.method) {
			podkit_core::notifications::service::unread_count(&state.db, user.id, team_id)
				.await
				.unwrap_or(0)
		} else {
			0
		};

		let (agents, memory) = servers_of(state, parts, &perms, team_id).await;
		let nav = nav_of(state, parts, &perms, team_id).await;

		let mut ctx = Self {
			can_create_team: is_navigation(&parts.method) && may_create_team(state, &user).await,
			instance_admin: is_admin(state, parts, &user).await,
			user,
			team,
			perms,
			teams,
			path,
			scope,
			unread,
			agents,
			memory,
			nav,
			side: SidePrefs::default(),
			live: None,
			wrong: sidebar::Wrong::default(),
		};
		if is_page_load(parts) {
			// Noted before the sidebar is read, so this page is already among the recent.
			if let Some(resource) = resource {
				let _ = sidebar::record_open(
					&state.db,
					&ctx.perms,
					ctx.user.id,
					team_id,
					resource.side_ref(),
				)
				.await;
			}
			ctx.load_side(state).await;
		}
		Ok(ctx)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn encodes_a_path_and_query_for_next() {
		assert_eq!(
			encode_component("/teams/1/projects"),
			"%2Fteams%2F1%2Fprojects"
		);
		assert_eq!(encode_component("/a?b=c&d"), "%2Fa%3Fb%3Dc%26d");
	}
}
