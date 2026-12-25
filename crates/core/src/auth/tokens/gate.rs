//! The gate in front of the JSON API: resolves a `pk_` bearer token and decides, from the
//! method and path alone, whether the token may make this request. Requests with any other
//! credential (a session) pass through untouched.

use axum::extract::{OriginalUri, Request, State};
use axum::http::{Method, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use super::{Grant, PREFIX, Scope, service};
use crate::error::ServerError;
use crate::ids::ProjectId;
use crate::state::AppState;

/// Segments after which a `POST` is a deploy rather than a write.
const DEPLOY_VERBS: [&str; 10] = [
	"uploads",
	"deploy",
	"deployments",
	"stop",
	"restart",
	"start",
	"rollback",
	"promote",
	"cancel",
	"bootstrap",
];

tokio::task_local! {
	/// Set while a request is served for a token without `read:sensitive`.
	static WITHHOLD: ();
}

/// Refuses inside a request made by a token without `read:sensitive`: for a service that
/// would hand out a secret some other way than in its answer.
///
/// # Errors
/// `MissingScope`.
pub fn require_reveal() -> Result<(), ServerError> {
	match WITHHOLD.try_with(|()| ()) {
		Ok(()) => Err(ServerError::MissingScope(Scope::ReadSensitive.as_str())),
		Err(_) => Ok(()),
	}
}

pub async fn gate(State(state): State<AppState>, mut req: Request, next: Next) -> Response {
	let Some(token) = bearer(&req).filter(|t| t.starts_with(PREFIX)) else {
		return next.run(req).await;
	};
	let path = req
		.extensions()
		.get::<OriginalUri>()
		.map_or_else(|| req.uri().path(), |o| o.0.path())
		.to_owned();
	let path = path.strip_prefix("/api/v1").unwrap_or(&path);
	let method = req.method().clone();
	let result = async {
		let grant = service::resolve(&state.db, &token).await?;
		check(&grant, &method, path)?;
		Ok::<_, ServerError>(grant)
	}
	.await;
	match result {
		Ok(grant) => {
			crate::audit::note_token(grant.token);
			let reveals = grant.allows(Scope::ReadSensitive);
			req.extensions_mut().insert(grant);
			if reveals {
				next.run(req).await
			} else {
				WITHHOLD.scope((), next.run(req)).await
			}
		}
		Err(e) => e.into_response(),
	}
}

fn bearer(req: &Request) -> Option<String> {
	let value = req.headers().get(header::AUTHORIZATION)?.to_str().ok()?;
	let (scheme, token) = value.split_once(' ')?;
	scheme
		.eq_ignore_ascii_case("bearer")
		.then(|| token.trim().to_owned())
}

/// The scope a request needs, from its method and last path segment.
pub fn required_scope(method: &Method, segments: &[&str]) -> Scope {
	// A streamed command opens with a GET and runs one.
	if segments.last() == Some(&"stream")
		&& segments.contains(&"exec")
		&& segments.contains(&"sandboxes")
	{
		Scope::Deploy
	} else if method == Method::GET || method == Method::HEAD || method == Method::OPTIONS {
		Scope::Read
	} else if method == Method::DELETE
		// Stopping a sandbox throws its files away.
		|| (segments.last() == Some(&"kill") && segments.contains(&"sandboxes"))
		// Pruning a host removes its images and volumes for good.
		|| (segments.last() == Some(&"prune") && segments.contains(&"host"))
	{
		Scope::Delete
	} else if segments.last() == Some(&"plan")
		// An export changes nothing either; what it reveals needs `read:sensitive`.
		|| segments.last() == Some(&"bundle-export")
		// Asking what a preset needs changes nothing either.
		|| (segments.last() == Some(&"needs") && segments.contains(&"presets"))
	{
		// A plan compares and changes nothing, so reading is enough to ask for one.
		Scope::Read
	} else if segments.last().is_some_and(|s| DEPLOY_VERBS.contains(s))
		// Running a scheduled task runs a command: as much a deploy as a restart is.
		|| (segments.last() == Some(&"run") && segments.contains(&"cron"))
		// A command in a sandbox is one too.
		|| (segments.last() == Some(&"exec") && segments.contains(&"sandboxes"))
		// Check now deploys the new image it finds.
		|| (segments.last() == Some(&"check") && segments.contains(&"auto-update"))
	{
		Scope::Deploy
	} else {
		Scope::Write
	}
}

fn id(segment: Option<&&str>) -> Option<i64> {
	segment.and_then(|s| s.parse().ok())
}

/// Applies a grant to a request. `path` is relative to `/api/v1`. Order matters: another
/// team's or an excluded project's path is a 404 before scope is considered, so a token
/// cannot probe what it may not see.
pub fn check(grant: &Grant, method: &Method, path: &str) -> Result<(), ServerError> {
	let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
	let first = segments.first().copied().unwrap_or_default();

	// Signing in and out belongs to people, not tokens.
	if first == "auth" {
		return Err(ServerError::Forbidden);
	}

	// The instance's settings are a person's too, whoever the token's user is: a token belongs to
	// one team.
	// So is the template catalog's refresh: the catalog is the whole instance's.
	if first == "instance" || (first == "templates" && segments.get(1) == Some(&"refresh")) {
		return Err(ServerError::Forbidden);
	}

	let in_team = first == "teams" && segments.len() >= 2;
	if in_team && id(segments.get(1)) != Some(grant.team.0) {
		return Err(ServerError::NotFound);
	}
	// A team's sandbox classes, like its limits, are the instance administrator's.
	if in_team
		&& segments.get(2) == Some(&"sandboxes")
		&& segments.get(3) == Some(&"runtimes")
		&& method != Method::GET
	{
		return Err(ServerError::Forbidden);
	}
	// A team's limits are set by the instance administrator, not by a team's token.
	if in_team && segments.get(2) == Some(&"usage") && segments.get(3) == Some(&"limits") {
		return Err(ServerError::Forbidden);
	}
	// An exception lifts an instance rule: the administrator's, in person.
	if in_team && segments.get(2) == Some(&"policies") && segments.get(3) == Some(&"exceptions") {
		return Err(ServerError::Forbidden);
	}

	let in_project = in_team && segments.get(2) == Some(&"projects") && segments.len() >= 4;
	if in_project {
		match id(segments.get(3)) {
			Some(p) if grant.sees(ProjectId(p)) => {}
			_ => return Err(ServerError::ProjectNotFound),
		}
	} else if grant.is_limited() && !limited_may_reach(method, &segments) {
		return Err(ServerError::Forbidden);
	}

	let need = match (first, segments.get(2), method) {
		// Tokens manage tokens, teams get made, members change, invites go out and roles
		// change, only with `root`.
		("teams", Some(&"api-tokens"), _) => Scope::Root,
		// An Owner's view of other members' tokens is token management too, reads included.
		("teams", Some(&"members"), _) if segments.get(4) == Some(&"api-tokens") => Scope::Root,
		("teams", Some(&"members" | &"invites" | &"roles"), m) if m != Method::GET => Scope::Root,
		("teams", None, m) if m != Method::GET => Scope::Root,
		// A rule a token could turn off would be no rule for it.
		("teams", Some(&"policies"), m) if m != Method::GET => Scope::Root,
		_ => required_scope(method, &segments),
	};
	let sandboxes = in_team && segments.get(2) == Some(&"sandboxes");
	if grant.allows(need) || (sandboxes && grant.allows(Scope::Sandbox)) {
		Ok(())
	} else {
		Err(ServerError::MissingScope(need.as_str()))
	}
}

/// What a project-limited token may still read outside its projects: the lists it needs
/// to find them, who it acts as (`/me`), and the public catalogs.
fn limited_may_reach(method: &Method, segments: &[&str]) -> bool {
	if method != Method::GET {
		return false;
	}
	matches!(
		segments,
		["teams" | "me"] | ["teams", _, "projects" | "servers"] | ["templates" | "catalog", ..]
	)
}
