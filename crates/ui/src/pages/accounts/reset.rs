//! "Forgot password?": the page that asks for a reset link and the page the link opens. Both
//! are outside any team and need no session. What a reset does to sessions, API tokens and
//! second factors is in `podkit_core::auth::password`.
//!
//! The first page says the same after every request, whether or not the address has an
//! account. The link's page keeps its token out of caches and referrers.

use axum::Router;
use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::json;

use crate::components::{BUTTON, BannerKind, INPUT, LABEL, banner, icon, reveal_button};
use crate::layout::{self, form_banner};
use crate::pages::account_security::{mismatch, password_strength};
use crate::{error, sse};
use podkit_core::auth::password;
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/login/forgot", get(forgot_page).post(forgot))
		.route("/login/reset/{token}", get(reset_page).post(reset))
}

/// The way back under a form or a notice.
fn back_to_sign_in() -> Markup {
	html! {
		p class="ui-auth-back" { a href="/login" { "Back to sign in" } }
	}
}

// --- asking for a link -----------------------------------------------------------------

async fn forgot_page(State(s): State<AppState>) -> Response {
	if !password::reset_available(&s) {
		let card = html! {
			div class="ui-auth-head" {
				h1 id="auth-t" { "Reset your password" }
			}
			(banner(
				BannerKind::Warning,
				Some("Email isn't set up here"),
				"This podkit instance cannot send email, so it cannot send a reset link. Whoever runs it turns that on with SMTP_HOST.",
				None,
			))
			(back_to_sign_in())
		};
		return (
			StatusCode::NOT_FOUND,
			layout::auth_page("Password reset is not set up", None, &card),
		)
			.into_response();
	}
	let card = html! {
		div class="ui-auth-head" {
			h1 id="auth-t" { "Reset your password" }
			p class="ui-lede" { "We'll email you a link that works for 30 minutes." }
		}
		form class="ui-auth-form" "data-on:submit"="evt.preventDefault(); @post('/login/forgot')" {
			div class="ui-field-group" {
				label class=(LABEL) for="fp-email" { "Email" }
				input id="fp-email" class=(INPUT) type="email" autocomplete="username" required autofocus placeholder="you@example.com" "data-bind:email";
			}
			(form_banner())
			button type="submit" class={ (BUTTON) " ui-button-lg ui-button-block" } "data-indicator:_busy" "data-attr:disabled"="$_busy" "data-attr:aria-busy"="$_busy" {
				span { "Send reset link" }
			}
		}
		div class="ui-banner ui-banner-ok" role="status" "data-show"="$_sent" style="display: none" {
			(icon("check"))
			div class="ui-banner-body" {
				b { "Check your email" }
				p { "If an account uses that address, a link is on its way. It works once. Nothing after 5 minutes? Check spam, then ask again." }
			}
		}
		(back_to_sign_in())
	};
	layout::auth_page(
		"Reset your password",
		Some("{email: '', _error: '', _sent: false}"),
		&card,
	)
	.into_response()
}

#[derive(Deserialize)]
struct ForgotSignals {
	email: String,
}

async fn forgot(
	State(s): State<AppState>,
	ReadSignals(sig): ReadSignals<ForgotSignals>,
) -> Response {
	match password::request_reset(&s, &sig.email).await {
		Ok(()) => sse::signals(&json!({ "_sent": true, "_error": "" })).into_response(),
		Err(e) => sse::signals(&json!({ "_error": error::message(&e) })).into_response(),
	}
}

// --- choosing the new password -----------------------------------------------------------

const BAD_LINK: &str =
	"This reset link is not valid any more. Links work for 30 minutes and only once.";

/// The page keeps the token out of caches and out of the `Referer` of anything it links to.
fn private(page: Response) -> Response {
	let mut page = page;
	let headers = page.headers_mut();
	headers.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
	headers.insert(header::REFERRER_POLICY, "no-referrer".parse().unwrap());
	page
}

/// What a link that no longer works leads to.
fn dead_link() -> Response {
	let card = html! {
		div class="ui-auth-head" {
			h1 id="auth-t" { "This link does not work" }
		}
		(banner(
			BannerKind::Error,
			Some("Link expired"),
			BAD_LINK,
			None,
		))
		a class={ (BUTTON) " ui-button-lg ui-button-block" } href="/login/forgot" {
			span { "Send a new one" }
		}
		(back_to_sign_in())
	};
	(
		StatusCode::NOT_FOUND,
		layout::auth_page("This link does not work", None, &card),
	)
		.into_response()
}

async fn reset_page(State(s): State<AppState>, Path(token): Path<String>) -> Response {
	let email = match password::link_email(&s, &token).await {
		Ok(Some(email)) => email,
		Ok(None) => return private(dead_link()),
		Err(e) => return error::bare(None, &e),
	};
	let card = html! {
		div class="ui-auth-head" {
			h1 id="auth-t" { "Choose a new password" }
			p class="ui-lede" { "For " (email) ". You will be signed out everywhere." }
		}
		form class="ui-auth-form" "data-show"="!$_done" "data-on:submit"="evt.preventDefault(); @post(window.location.pathname)" {
			div class="ui-field-group" {
				label class=(LABEL) for="rp-pw" { "New password" }
				div class="ui-pw" {
					input id="rp-pw" class=(INPUT) type="password" autocomplete="new-password" required autofocus minlength="8" "data-bind:password";
					(reveal_button())
				}
				p class="ui-hint" { "At least 8 characters. A passphrase works well." }
			}
			(password_strength("password"))
			div class="ui-field-group" {
				label class=(LABEL) for="rp-confirm" { "Repeat it" }
				div class="ui-pw" {
					input id="rp-confirm" class=(INPUT) type="password" autocomplete="new-password" required minlength="8" "data-bind:confirm";
					(reveal_button())
				}
				(mismatch("password", "confirm"))
			}
			(form_banner())
			button type="submit" class={ (BUTTON) " ui-button-lg ui-button-block" } "data-indicator:_busy" "data-attr:disabled"="$_busy" "data-attr:aria-busy"="$_busy" {
				span { "Change password" }
			}
			p class="ui-auth-foot" { "Two-step verification, if you use it, still applies the next time you sign in. API tokens, passkeys and linked sign-ins are not removed." }
		}
		div class="ui-auth-form" "data-show"="$_done" style="display: none" role="status" {
			p class="ui-lede" { "Your password is changed and every session was signed out. Sign in with the new one." }
			p class="ui-hint" { (password::STILL_WORKS) }
			a class={ (BUTTON) " ui-button-lg ui-button-block" } href="/login" {
				span { "Sign in" }
			}
		}
	};
	private(
		layout::auth_page(
			"Choose a new password",
			Some("{password: '', confirm: '', _error: '', _done: false}"),
			&card,
		)
		.into_response(),
	)
}

#[derive(Deserialize)]
struct ResetSignals {
	password: String,
	confirm: String,
}

async fn reset(
	State(s): State<AppState>,
	Path(token): Path<String>,
	ReadSignals(sig): ReadSignals<ResetSignals>,
) -> Response {
	let refused = |message: &str| {
		sse::signals(&json!({ "_error": message, "password": "", "confirm": "" })).into_response()
	};
	if sig.password != sig.confirm {
		return refused("The passwords don't match.");
	}
	match password::reset(&s, &token, &sig.password).await {
		Ok(()) => {
			sse::signals(&json!({ "_done": true, "_error": "", "password": "", "confirm": "" }))
				.into_response()
		}
		Err(e) => refused(&error::message(&e)),
	}
}
