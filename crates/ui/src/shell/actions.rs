//! What the sidebar's menus, folders and poll call. Each answers with the live parts
//! re-rendered for the page the caller says it is on; what a part links to is filtered by the
//! caller's permissions like any page load, so that page address is only used to mark things.
//! The writes are `podkit_core::sidebar`'s, which checks every id against the team.

use axum::Router;
use axum::extract::{Form, Path, Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use podkit_core::error::{AppResult, ServerError};
use podkit_core::ids::{ProjectId, TeamId};
use podkit_core::projects::overview::ResourceKind;
use podkit_core::sidebar::{self, FolderChange, ResourceRef};
use podkit_core::state::AppState;
use serde::Deserialize;

use super::view::View;
use super::{foot, header, resources, sidebar as side};
use crate::error;
use crate::extract::TeamCtx;
use crate::sse;

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/teams/{team_id}/side", get(refresh))
		.route("/teams/{team_id}/side/favourite", post(favourite))
		.route("/teams/{team_id}/side/move", post(move_to))
		.route("/teams/{team_id}/side/folder", post(create_folder))
		.route(
			"/teams/{team_id}/side/folder/{folder_id}",
			post(change_folder),
		)
		.route("/teams/{team_id}/side/recents/clear", post(clear_recents))
}

/// The page the parts are drawn for, as [`View::query`] writes it.
#[derive(Debug, Default, Deserialize)]
#[allow(clippy::struct_field_names, reason = "`at` is the query's own word")]
struct At {
	#[serde(default)]
	at: String,
	p: Option<i64>,
	e: Option<i64>,
	en: Option<String>,
	place: Option<u8>,
}

impl At {
	fn view(self) -> View {
		View {
			at: self.at,
			project: self.p,
			environment: self.e,
			environment_name: self.en,
			place: self.place.is_some(),
		}
	}
}

async fn parts(state: &AppState, mut ctx: TeamCtx, view: &View) -> sse::Events {
	ctx.load_shell(state).await;
	let mut events = sse::patch(&foot::card(&ctx, view))
		.and(sse::patch(&header::phone_strip(&ctx, view)))
		.and(sse::patch(&foot::poll(&ctx, view)));
	if !view.place {
		events = events
			.and(sse::patch(&resources::favourites(&ctx, view)))
			.and(sse::patch(&side::main_nav(&ctx, view)))
			.and(sse::patch(&resources::project_section(&ctx, view)))
			.and(sse::patch(&foot::project_letters(&ctx, view)));
	}
	events
}

/// The parts again and a toast saying what was done (nothing to say for opening or closing a
/// folder, which shows itself), or a toast saying why nothing changed.
async fn answer(state: &AppState, ctx: TeamCtx, view: &View, done: AppResult<&str>) -> Response {
	match done {
		Ok("") => parts(state, ctx, view).await.into_response(),
		Ok(said) => parts(state, ctx, view)
			.await
			.and(sse::toast(said))
			.into_response(),
		Err(e) => sse::toast_error(&error::message(&e)).into_response(),
	}
}

async fn refresh(State(s): State<AppState>, ctx: TeamCtx, Query(at): Query<At>) -> Response {
	parts(&s, ctx, &at.view()).await.into_response()
}

/// `application:7`.
fn reference(value: &str) -> AppResult<ResourceRef> {
	value
		.split_once(':')
		.and_then(|(kind, id)| {
			Some(ResourceRef {
				// The sidebar lists no domains.
				kind: ResourceKind::from_slug(kind).filter(|k| *k != ResourceKind::Domain)?,
				id: id.parse().ok()?,
			})
		})
		.ok_or(ServerError::NotFound)
}

#[derive(Deserialize)]
struct Favourite {
	r#ref: String,
	on: bool,
}

async fn favourite(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Query(q): Query<Favourite>,
	Query(at): Query<At>,
) -> Response {
	let done = match reference(&q.r#ref) {
		Ok(r) => sidebar::set_favourite(&s.db, &ctx.perms, ctx.user.id, ctx.team.id, r, q.on).await,
		Err(e) => Err(e),
	};
	let done = done.map(|()| {
		if q.on {
			"Added to favourites."
		} else {
			"Removed from favourites."
		}
	});
	answer(&s, ctx, &at.view(), done).await
}

#[derive(Deserialize)]
struct Move {
	r#ref: String,
	/// A folder's id, or `none`.
	folder: String,
}

async fn move_to(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Query(q): Query<Move>,
	Query(at): Query<At>,
) -> Response {
	let done = match reference(&q.r#ref) {
		Ok(r) => {
			let folder = q.folder.parse().ok();
			sidebar::move_to(&s.db, &ctx.perms, ctx.user.id, ctx.team.id, r, folder)
				.await
				.map(|()| {
					if folder.is_some() {
						"Moved to the folder."
					} else {
						"Taken out of the folder."
					}
				})
		}
		Err(e) => Err(e),
	};
	answer(&s, ctx, &at.view(), done).await
}

#[derive(Deserialize)]
struct Name {
	#[serde(default)]
	name: String,
}

#[derive(Deserialize)]
struct InProject {
	project: i64,
}

async fn create_folder(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Query(q): Query<InProject>,
	Query(at): Query<At>,
	Form(form): Form<Name>,
) -> Response {
	let done = sidebar::create_folder(
		&s.db,
		&ctx.perms,
		ctx.user.id,
		ctx.team.id,
		ProjectId(q.project),
		&form.name,
	)
	.await
	.map(|_| "Folder created.");
	answer(&s, ctx, &at.view(), done).await
}

#[derive(Deserialize)]
struct Change {
	project: i64,
	op: String,
}

async fn change_folder(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, folder)): Path<(TeamId, i64)>,
	Query(q): Query<Change>,
	Query(at): Query<At>,
	// Only a rename posts a form; the others post the page's signals, which are not one.
	body: String,
) -> Response {
	let name = url::form_urlencoded::parse(body.as_bytes())
		.find_map(|(k, v)| (k == "name").then(|| v.into_owned()))
		.unwrap_or_default();
	let change = match q.op.as_str() {
		"rename" => Some(FolderChange::Rename(&name)),
		"open" => Some(FolderChange::Open(true)),
		"close" => Some(FolderChange::Open(false)),
		"delete" => Some(FolderChange::Delete),
		_ => None,
	};
	let said = match q.op.as_str() {
		"rename" => "Folder renamed.",
		"delete" => "Folder removed.",
		_ => "",
	};
	let done = match change {
		Some(change) => {
			sidebar::change_folder(
				&s.db,
				&ctx.perms,
				ctx.user.id,
				ctx.team.id,
				ProjectId(q.project),
				folder,
				change,
			)
			.await
		}
		None => Err(ServerError::NotFound),
	};
	answer(&s, ctx, &at.view(), done.map(|()| said)).await
}

async fn clear_recents(State(s): State<AppState>, ctx: TeamCtx, Query(at): Query<At>) -> Response {
	let done = sidebar::clear_recents(&s.db, ctx.user.id, ctx.team.id)
		.await
		.map(|()| "Recent items cleared.");
	answer(&s, ctx, &at.view(), done).await
}
