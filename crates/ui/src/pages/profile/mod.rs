//! The signed-in person's own page: their name, their sign-in email, picture and how podkit
//! looks. It sits inside a team's frame (`/teams/{team}/account`) because the shell needs one,
//! but nothing on it belongs to the team. Only the owner can change their name and picture.
//!
//! The email is shown read-only: it is what a person signs in with and where a password reset
//! goes, and there is no confirmed way yet to prove a new address is theirs.

use axum::Router;
use axum::extract::{DefaultBodyLimit, Multipart, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use datastar::axum::ReadSignals;
use maud::html;
use serde::Deserialize;
use serde_json::json;
use tower_cookies::Cookies;

use crate::components::{
	AvatarField, INPUT, LABEL, Tone, avatar_field, card, card_content, card_heading, save_bar,
	save_bar_saved, user_avatar_lg,
};
use crate::extract::TeamCtx;
use crate::layout::app_page;
use crate::pages::settings::{Back, appearance_card, settings_body_with};
use crate::sse::{self, js_string};
use crate::{error, shell};
use podkit_core::auth::service as auth_service;
use podkit_core::avatars::{self, MAX_UPLOAD};
use podkit_core::error::AppResult;
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/teams/{team_id}/account", get(page).post(rename))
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
	let signals = json!({ "pname": ctx.user.name, "_error": "", "_busy": false }).to_string();
	let content = html! {
		div class="flex flex-col gap-6" data-signals=(signals) {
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
					form class="ui-pref-list" "data-on:submit"={ "evt.preventDefault(); @post(" (js_string(&base)) ")" } {
						label class=(LABEL) {
							"Name"
							input class=(INPUT) type="text" required maxlength="60" autocomplete="name" "data-bind:pname";
						}
						div class="ui-field-group" {
							label class=(LABEL) for="account-email" { "Email" }
							input id="account-email" class=(INPUT) type="email" readonly value=(email) aria-describedby="account-email-why";
							p id="account-email-why" class="ui-hint" {
								"It is how you sign in. podkit cannot change it yet, because it has no way to confirm that a new address is yours."
							}
						}
						(save_bar(&["pname"]))
					}
				}))
			}))
			(appearance_card(&ctx, Back::Account))
		}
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

#[derive(Deserialize)]
struct NameSignals {
	pname: String,
}

async fn rename(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	ReadSignals(sig): ReadSignals<NameSignals>,
) -> Response {
	match auth_service::rename_self(&s.db, ctx.user.id, &sig.pname).await {
		Ok(_) => {
			shell::flash(&cookies, Tone::Success, "Your name was updated.");
			sse::signals(&json!({ "_error": "" }))
				.and(save_bar_saved())
				.and(sse::redirect(&url(&ctx)))
				.into_response()
		}
		Err(e) => error::action(&e),
	}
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

#[cfg(test)]
mod tests {
	use axum::http::StatusCode;
	use serde_json::json;

	use crate::testing::{assert_contains, get_html, post_signals, ui_session};
	use crate::tests::{PgPool, app, db_test};

	#[db_test(migrator = "podkit_core::db::MIGRATOR")]
	async fn a_person_renames_only_themselves_and_bad_names_are_refused(db: PgPool) {
		let app = app(db.clone()).await;
		let (alice, team) = ui_session(&app, "alice").await;
		let (_bob, _) = ui_session(&app, "bob").await;
		let page = format!("/teams/{team}/account");

		let (s, _, body) = post_signals(
			&app,
			&page,
			Some(&alice),
			&json!({ "pname": "  Ada <b>  " }),
		)
		.await;
		assert_eq!(s, StatusCode::OK);
		assert_contains(&body, "location");
		let names: Vec<String> = sqlx::query_scalar("SELECT name FROM users ORDER BY id")
			.fetch_all(&db)
			.await
			.unwrap();
		assert_eq!(names, ["Ada <b>", "bob"]);
		let (_, _, body) = get_html(&app, &page, Some(&alice)).await;
		assert_contains(&body, "Ada &lt;b&gt;");

		for bad in ["   ", "a\nb"] {
			let (_, _, body) =
				post_signals(&app, &page, Some(&alice), &json!({ "pname": bad })).await;
			assert_contains(&body, "Name must be 1 to");
		}
	}
}
