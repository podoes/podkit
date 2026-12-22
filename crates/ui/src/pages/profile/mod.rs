//! The signed-in person's own page: their name, their sign-in email, picture and theme.
//! It sits inside a team's frame (`/teams/{team}/account`) because the shell needs one, but
//! nothing on it belongs to the team. Only the owner can change their picture.

use axum::Router;
use axum::extract::{DefaultBodyLimit, Multipart, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use maud::html;
use tower_cookies::Cookies;

use crate::components::{
	AvatarField, Tone, avatar_field, card, card_content, card_heading, user_avatar_lg,
};
use crate::extract::TeamCtx;
use crate::layout::app_page;
use crate::pages::settings::{settings_body_with, theme_card};
use crate::{error, shell};
use podkit_core::auth::service as auth_service;
use podkit_core::avatars::{self, MAX_UPLOAD};
use podkit_core::error::AppResult;
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/teams/{team_id}/account", get(page))
		.route(
			"/teams/{team_id}/account/avatar",
			post(upload).layer(DefaultBodyLimit::max(MAX_UPLOAD + 64 * 1024)),
		)
		.route("/teams/{team_id}/account/avatar/remove", post(remove))
}

fn url(ctx: &TeamCtx) -> String {
	format!("/teams/{}/account", ctx.team.id)
}

/// Turns the outcome of a picture change into a toast on the page the person came from.
/// A plain form post, so the answer is a redirect, not a stream.
pub fn answer(cookies: &Cookies, back: &str, result: AppResult<()>, done: &str) -> Response {
	match result {
		Ok(()) => shell::flash(cookies, Tone::Success, done),
		Err(e) => shell::flash(cookies, Tone::Danger, &error::message(&e)),
	}
	Redirect::to(back).into_response()
}

async fn page(State(s): State<AppState>, ctx: TeamCtx) -> Response {
	let email = match auth_service::email_of(&s.db, ctx.user.id).await {
		Ok(email) => email,
		Err(e) => return error::bare(Some(&ctx.user), &e),
	};
	let current = user_avatar_lg(&ctx.user.name, ctx.user.id, ctx.user.avatar.as_deref());
	let base = url(&ctx);
	let remove = format!("{base}/avatar/remove");
	let email = email.unwrap_or_default();
	let content = html! {
		(card(&html! {
			(card_heading("You", Some("Teammates see your picture and name in the sidebar and the members list.")))
			(card_content(&html! {
				(avatar_field(&AvatarField {
					id: "account-picture",
					subject: "account",
					current: &current,
					action: &format!("{base}/avatar"),
					remove_action: ctx.user.avatar.is_some().then_some(remove.as_str()),
				}))
				dl class="ui-facts-col" {
					div { dt class="ui-hint" { "Name" } dd class="text-sm" { (ctx.user.name) } }
					div { dt class="ui-hint" { "Email" } dd class="text-sm" { (email) } }
				}
			}))
		}))
		(theme_card())
	};
	let lede = format!("{} · {email}", ctx.user.name);
	app_page(
		&ctx,
		"Profile",
		&[("Profile", None)],
		&settings_body_with("Profile", &lede, None, &content),
	)
	.into_response()
}

async fn upload(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	form: Multipart,
) -> Response {
	let result = match avatars::read_upload(form).await {
		Ok((declared, bytes)) => {
			avatars::service::set_user(&s.db, ctx.user.id, ctx.user.id, declared.as_deref(), &bytes)
				.await
				.map(|_| ())
		}
		Err(e) => Err(e),
	};
	answer(&cookies, &url(&ctx), result, "Your picture was updated.")
}

async fn remove(State(s): State<AppState>, ctx: TeamCtx, cookies: Cookies) -> Response {
	let result = avatars::service::clear_user(&s.db, ctx.user.id, ctx.user.id).await;
	answer(&cookies, &url(&ctx), result, "Your picture was removed.")
}
