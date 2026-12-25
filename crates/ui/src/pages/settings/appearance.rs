//! Appearance: the color theme, and two habits of this browser (less motion, a folded
//! sidebar). The theme is a cookie written by `POST /theme` (see `ui::theme`); the two switches
//! are cookies written here. All are plain forms, so they work without script.

use axum::Router;
use axum::extract::Form;
use axum::response::Redirect;
use axum::routing::{get, post};
use maud::{Markup, html};
use serde::Deserialize;
use tower_cookies::cookie::SameSite;
use tower_cookies::cookie::time::Duration;
use tower_cookies::{Cookie, Cookies};

use super::frame::settings_page;
use crate::components::{Size, Variant, button_class, card, card_content, card_heading};
use crate::extract::TeamCtx;
use crate::shell::{self, MOTION};
use crate::theme::{self, Theme};
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/teams/{team_id}/settings/appearance", get(page))
		.route("/teams/{team_id}/account/preferences", post(save))
}

/// The theme choice and the switches. `back` says which page the switches return to.
pub(crate) fn appearance_card(ctx: &TeamCtx, back: Back) -> Markup {
	let current = theme::current();
	let option = |choice: Theme, label: &str, hint: &str| {
		html! {
			button type="submit" name="theme" value=(choice.as_str()) aria-pressed=(if choice == current { "true" } else { "false" })
				class="ui-theme-opt" {
				span class="ui-theme-opt-head" { (label) }
				span class="ui-theme-opt-hint" { (hint) }
			}
		}
	};
	let switch = |name: &str, on: bool, title: &str, hint: &str| {
		let id = format!("pref-{name}");
		let hint_id = format!("{id}-hint");
		html! {
			div class="ui-check-row" {
				input id=(id) name=(name) value="on" type="checkbox" switch role="switch" class="cn-switch"
					checked[on] aria-describedby=(hint_id) "data-on:change"="el.form.submit()";
				div {
					label for=(id) class="ui-check-title" { (title) }
					small id=(hint_id) { (hint) }
				}
			}
		}
	};
	card(&html! {
		(card_heading("Appearance", Some("Follows your system by default. The choices are kept in this browser.")))
		(card_content(&html! {
			div class="ui-pref-list" {
				form method="post" action="/theme" class="ui-theme-opts" aria-label="Color theme" {
					(option(Theme::System, "System", "Follow the device."))
					(option(Theme::Dark, "Dark", "Warm dark."))
					(option(Theme::Light, "Light", "Warm paper."))
				}
				form method="post" action={ "/teams/" (ctx.team.id) "/account/preferences" } class="ui-pref-list" {
					input type="hidden" name="back" value=(back.as_str());
					(switch("motion", shell::reduce_motion(), "Reduce motion", "On top of your system setting."))
					(switch("folded", shell::sidebar_collapsed(), "Start with the sidebar folded", "The sidebar's own button changes it too."))
					noscript { button type="submit" class=(button_class(Variant::Outline, Size::Md)) { "Save" } }
				}
			}
		}))
	})
}

/// The two pages that carry the switches, so the form cannot name any other place.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Back {
	#[default]
	Appearance,
	Account,
}

impl Back {
	const fn as_str(self) -> &'static str {
		match self {
			Self::Appearance => "appearance",
			Self::Account => "account",
		}
	}
}

#[derive(Debug, Deserialize)]
struct Preferences {
	#[serde(default)]
	back: Back,
	motion: Option<String>,
	folded: Option<String>,
}

async fn save(ctx: TeamCtx, cookies: Cookies, Form(form): Form<Preferences>) -> Redirect {
	let year = Duration::days(365);
	cookies.add(
		Cookie::build((
			MOTION,
			if form.motion.is_some() {
				"reduce"
			} else {
				"full"
			},
		))
		.path("/")
		.same_site(SameSite::Lax)
		.max_age(year)
		.build(),
	);
	// The sidebar's own toggle writes this cookie from script, so it must not be HttpOnly.
	cookies.add(
		Cookie::build((
			"sidebar",
			if form.folded.is_some() {
				"collapsed"
			} else {
				"open"
			},
		))
		.path("/")
		.same_site(SameSite::Lax)
		.max_age(year)
		.build(),
	);
	let page = match form.back {
		Back::Appearance => "settings/appearance",
		Back::Account => "account",
	};
	Redirect::to(&format!("/teams/{}/{page}", ctx.team.id))
}

async fn page(ctx: TeamCtx) -> Markup {
	settings_page(&ctx, "Appearance", &appearance_card(&ctx, Back::Appearance))
}

#[cfg(test)]
mod tests {
	use axum::body::Body;
	use axum::http::{Request, StatusCode, header};
	use tower::ServiceExt;

	use crate::testing::{HOST, assert_contains, get_html, ui_session};
	use crate::tests::{PgPool, app, db_test};

	#[db_test(migrator = "podkit_core::db::MIGRATOR")]
	async fn the_switches_are_kept_in_cookies_and_reduce_motion_marks_the_document(db: PgPool) {
		let app = app(db).await;
		let (alice, team) = ui_session(&app, "alice").await;
		let request = Request::post(format!("/teams/{team}/account/preferences"))
			.header(header::HOST, HOST)
			.header(header::ORIGIN, format!("http://{HOST}"))
			.header(header::COOKIE, &alice)
			.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
			.body(Body::from("back=account&motion=on"))
			.expect("a well-formed request");
		let response = app.clone().oneshot(request).await.expect("a response");
		assert_eq!(response.status(), StatusCode::SEE_OTHER);
		assert_eq!(
			response.headers()[header::LOCATION],
			format!("/teams/{team}/account")
		);
		let cookies: Vec<_> = response
			.headers()
			.get_all(header::SET_COOKIE)
			.iter()
			.filter_map(|value| value.to_str().ok())
			.collect();
		let has = |start: &str| cookies.iter().any(|cookie| cookie.starts_with(start));
		assert!(has("motion=reduce;") && has("sidebar=open;"), "{cookies:?}");

		let both = format!("{alice}; motion=reduce");
		let (_, _, body) = get_html(&app, &format!("/teams/{team}/account"), Some(&both)).await;
		assert_contains(&body, "data-motion=\"reduce\"");
	}
}
