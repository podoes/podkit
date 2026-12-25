//! The pages of a sign-in that are not the password form: the second step (a code or a
//! passkey), a passkey sign-in with no password, "Sign in with <provider>" and its callback,
//! and the page that asks for a password before an existing account is linked to a provider.
//!
//! None of it is inside a team's frame: the person has no session yet. The handlers only call
//! `two_factor`, `sso` and `auth` services.

use axum::Router;
use axum::extract::{Json, Path, Query, State};
use axum::http::{HeaderMap, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use chadcn::{Attributes, Label};
use chadcn_components::button::{Button, Size, Variant};
use chadcn_components::disclosure::Disclosure;
use chadcn_components::field::{Input, PasswordField};
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::{Value, json};
use tower_cookies::Cookies;

use crate::assets::passkey_script;
use crate::components::icon;
use crate::layout::{self, form_banner};
use crate::{error, safe_next, sse};
use podkit_core::auth::origin::external_base;
use podkit_core::error::ServerError;
use podkit_core::ids::AuthProviderId;
use podkit_core::sso::signin::{self, Callback, Landing, Linked};
use podkit_core::state::AppState;
use podkit_core::two_factor::challenge;

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/login/two-step", get(two_step_page).post(two_step_submit))
		.route(
			"/login/two-step/passkey/start",
			post(two_step_passkey_start),
		)
		.route(
			"/login/two-step/passkey/finish",
			post(two_step_passkey_finish),
		)
		.route("/login/passkey/start", post(passkey_start))
		.route("/login/passkey/finish", post(passkey_finish))
		.route("/sso/{provider_id}/start", get(sso_start))
		.route("/sso/{provider_id}/callback", get(sso_callback))
		.route("/sso/link", get(link_page).post(link_submit))
}

/// A page that sends the browser on at once. Not a redirect: the cookies a provider's
/// callback sets are `SameSite=Strict`, and a browser does not send them on a redirect that
/// follows a navigation from another site. A navigation the page itself starts is
/// same-site, so they go along.
fn continue_to(url: &str) -> Response {
	let card = html! {
		div class="ui-auth-head" {
			h1 id="auth-t" { "Signing you in" }
			p class="ui-lede" { "One moment. If nothing happens, " a href=(url) { "continue" } "." }
		}
	};
	let mut response = layout::auth_page("Signing you in", None, &card).into_response();
	if let Ok(value) = header::HeaderValue::from_str(&format!("0; url={url}")) {
		response.headers_mut().insert(header::REFRESH, value);
	}
	response
}

// --- the second step -------------------------------------------------------------

#[derive(Deserialize)]
struct StepSignals {
	#[serde(default)]
	code: String,
	#[serde(default)]
	recovery: String,
}

/// The wide button that sends a sign-in or sign-up form, off while the request runs.
pub(super) fn auth_submit(label: &str) -> Button<'_> {
	Button::new(label)
		.variant(Variant::Primary)
		.size(Size::Large)
		.class("ui-button-block")
		.submit()
		.flag("data-indicator:_busy")
		.attr("data-attr:disabled", "$_busy")
		.attr("data-attr:aria-busy", "$_busy")
}

/// The wide link that is the one way on from a page of the sign-in.
pub(super) fn auth_link<'a>(label: &'a str, href: &'a str) -> Button<'a> {
	Button::link(label, href)
		.variant(Variant::Primary)
		.size(Size::Large)
		.class("ui-button-block")
}

/// Posts the form's signals. `method="post"` keeps a secret out of the address bar if the
/// form is sent before the scripts run.
pub(super) fn auth_form(url: &str, body: &Markup) -> Markup {
	let submit = format!("evt.preventDefault(); @post({url})");
	html! {
		form class="ui-auth-form" method="post" "data-on:submit"=(submit) { (body) }
	}
}

fn step_card(totp: bool, passkeys: bool) -> Markup {
	let code = Input::new(Label("Code"), "code")
		.id("tf-code")
		.help("Six digits. It changes every 30 seconds.")
		.autocomplete("one-time-code")
		.required()
		.attr("inputmode", "numeric")
		.attr("pattern", "[0-9 ]{6,7}")
		.attr("maxlength", 7)
		.flag("autofocus")
		.flag("data-bind:code");
	let recovery = Input::new(Label("Recovery code"), "recovery")
		.id("tf-recovery")
		.help("One of the codes you saved. Each works once.")
		.autocomplete("off")
		.required()
		.attr("autocapitalize", "none")
		.attr("spellcheck", "false")
		.attr("maxlength", 24)
		.flag("data-bind:recovery");
	let by_recovery = auth_form(
		"'/login/two-step'",
		&html! {
			(recovery)
			(Button::new("Use recovery code")
				.variant(Variant::Primary)
				.size(Size::Large)
				.class("ui-button-block")
				.submit()
				.flag("data-indicator:_busy")
				.attr("data-attr:disabled", "$_busy"))
		},
	);
	html! {
		div class="ui-auth-head" {
			h1 id="auth-t" { "Two-step verification" }
			p class="ui-lede" {
				@if totp { "Enter the 6-digit code from your authenticator app." }
				@else { "Use a passkey to finish signing in." }
			}
		}
		@if totp {
			(auth_form("'/login/two-step'", &html! {
				(code)
				(form_banner())
				(auth_submit("Verify").trailing(icon("arrow-right")))
			}))
			(Disclosure::new(Label("Use a recovery code instead"), by_recovery).class("ui-auth-alt"))
		}
		@if passkeys {
			div class="ui-auth-form" {
				(Button::new("Use a passkey")
					.size(Size::Large)
					.class("ui-button-block ui-icon-lead")
					.trailing(icon("key-round"))
					.attr("data-passkey", "second")
					.flag("hidden"))
				p class="cn-help" data-passkey-status role="status" {}
				p class="cn-help" data-passkey-note hidden { "Passkeys need a secure connection (HTTPS) and a browser that supports them." }
			}
		}
		p class="ui-auth-foot" { a href="/login" { "Start over" } }
	}
}

async fn two_step_page(State(s): State<AppState>, cookies: Cookies) -> Response {
	let pending = match challenge::pending(&s, &cookies).await {
		Ok(Some(p)) => p,
		Ok(None) => return Redirect::to("/login").into_response(),
		Err(e) => return error::bare(None, &e),
	};
	let card = html! {
		(step_card(pending.totp, pending.passkeys))
		@if pending.passkeys { (passkey_script()) }
	};
	let signals = "{code: '', recovery: '', _error: ''}";
	layout::auth_page("Two-step verification", Some(signals), &card).into_response()
}

async fn two_step_submit(
	State(s): State<AppState>,
	cookies: Cookies,
	headers: HeaderMap,
	ReadSignals(sig): ReadSignals<StepSignals>,
) -> Response {
	let code = if sig.code.trim().is_empty() {
		sig.recovery
	} else {
		sig.code
	};
	match challenge::submit_code(&s, &cookies, &headers, &code).await {
		Ok(next) => sse::redirect(safe_next(&next)).into_response(),
		Err(ServerError::InvalidCredentials) => sse::signals(&json!({
			"_error": "That code is not right.", "code": "", "recovery": "",
		}))
		.into_response(),
		Err(e) => {
			sse::signals(&json!({ "_error": error::message(&e), "code": "", "recovery": "" }))
				.into_response()
		}
	}
}

async fn two_step_passkey_start(
	State(s): State<AppState>,
	cookies: Cookies,
	headers: HeaderMap,
) -> Response {
	let origin = external_base(&s.config, &headers);
	match challenge::passkey_options(&s, &cookies, &origin).await {
		Ok(c) => Json(json!({ "flow": c.flow, "options": c.options })).into_response(),
		Err(e) => error::json(&e),
	}
}

#[derive(Deserialize)]
struct Finish {
	flow: String,
	credential: Value,
}

fn parse<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, ServerError> {
	serde_json::from_value(value)
		.map_err(|_| ServerError::Validation("The passkey answer could not be read.".to_owned()))
}

async fn two_step_passkey_finish(
	State(s): State<AppState>,
	cookies: Cookies,
	headers: HeaderMap,
	Json(body): Json<Finish>,
) -> Response {
	let origin = external_base(&s.config, &headers);
	let done = async {
		let credential = parse(body.credential)?;
		challenge::submit_passkey(&s, &cookies, &headers, &origin, &body.flow, &credential).await
	}
	.await;
	match done {
		Ok(next) => Json(json!({ "next": safe_next(&next) })).into_response(),
		Err(e) => error::json(&e),
	}
}

// --- a passkey and nothing else --------------------------------------------------

#[derive(Deserialize)]
struct EmailBody {
	email: String,
}

async fn passkey_start(
	State(s): State<AppState>,
	headers: HeaderMap,
	Json(body): Json<EmailBody>,
) -> Response {
	let origin = external_base(&s.config, &headers);
	match challenge::passwordless_options(&s, &origin, &body.email).await {
		Ok(Some(c)) => Json(json!({ "flow": c.flow, "options": c.options })).into_response(),
		// An unknown email and an email with no passkey look the same.
		Ok(None) => error::json(&ServerError::Validation(
			"No passkey is registered for that email.".to_owned(),
		)),
		Err(e) => error::json(&e),
	}
}

async fn passkey_finish(
	State(s): State<AppState>,
	cookies: Cookies,
	headers: HeaderMap,
	Json(body): Json<Finish>,
) -> Response {
	let origin = external_base(&s.config, &headers);
	let done = async {
		let credential = parse(body.credential)?;
		challenge::passwordless_finish(&s, &cookies, &headers, &origin, &body.flow, &credential)
			.await
	}
	.await;
	match done {
		Ok(()) => Json(json!({ "next": "/" })).into_response(),
		Err(e) => error::json(&e),
	}
}

// --- an identity provider --------------------------------------------------------

#[derive(Deserialize)]
struct StartQuery {
	next: Option<String>,
}

async fn sso_start(
	State(s): State<AppState>,
	cookies: Cookies,
	headers: HeaderMap,
	Path(id): Path<AuthProviderId>,
	Query(q): Query<StartQuery>,
) -> Response {
	let next = safe_next(q.next.as_deref().unwrap_or("/"));
	match signin::begin(&s, &cookies, &headers, id, next).await {
		Ok(url) => Redirect::to(&url).into_response(),
		Err(e) => error::bare(None, &e),
	}
}

#[derive(Deserialize)]
struct CallbackQuery {
	code: Option<String>,
	state: Option<String>,
	error: Option<String>,
}

async fn sso_callback(
	State(s): State<AppState>,
	cookies: Cookies,
	headers: HeaderMap,
	Path(id): Path<AuthProviderId>,
	Query(q): Query<CallbackQuery>,
) -> Response {
	let answer = Callback {
		code: q.code,
		state: q.state,
		error: q.error,
	};
	match signin::callback(&s, &cookies, &headers, id, answer).await {
		Ok(Landing::SignedIn(next)) => continue_to(safe_next(&next)),
		Ok(Landing::LinkNeeded) => continue_to("/sso/link"),
		Err(e) => sign_in_failed(&e),
	}
}

/// What a person sees when the round trip fails: the reason, and the way back.
fn sign_in_failed(e: &ServerError) -> Response {
	let message = error::message(e);
	let card = html! {
		div class="ui-auth-head" {
			h1 id="auth-t" { "Sign-in did not work" }
			p class="ui-lede" { (message) }
		}
		(auth_link("Back to sign in", "/login").class("ui-icon-lead").trailing(icon("arrow-left")))
	};
	(
		e.status(),
		layout::auth_page("Sign-in did not work", None, &card),
	)
		.into_response()
}

#[derive(Deserialize)]
struct LinkSignals {
	#[serde(default)]
	password: String,
}

async fn link_page(State(s): State<AppState>, cookies: Cookies) -> Response {
	let prompt = match signin::pending_link(&s, &cookies).await {
		Ok(Some(p)) => p,
		Ok(None) => return Redirect::to("/login").into_response(),
		Err(e) => return error::bare(None, &e),
	};
	let card = html! {
		div class="ui-auth-head" {
			h1 id="auth-t" { "Link your account" }
			p class="ui-lede" {
				"A podkit account already uses "
				@if let Some(email) = &prompt.email { strong { (email) } } @else { "this email" }
				". Enter its password to link " strong { (prompt.provider) } " to it. You only do this once."
			}
		}
		(auth_form("'/sso/link'", &html! {
			(PasswordField::new(Label("Password"), "password")
				.id("lk-pw")
				.required()
				.flag("autofocus")
				.flag("data-bind:password"))
			(form_banner())
			(auth_submit("Link and sign in").trailing(icon("arrow-right")))
		}))
		p class="ui-auth-foot" { a href="/login" { "Cancel" } }
	};
	layout::auth_page(
		"Link your account",
		Some("{password: '', _error: ''}"),
		&card,
	)
	.into_response()
}

async fn link_submit(
	State(s): State<AppState>,
	cookies: Cookies,
	headers: HeaderMap,
	ReadSignals(sig): ReadSignals<LinkSignals>,
) -> Response {
	match signin::finish_link(&s, &cookies, &headers, &sig.password).await {
		Ok(Linked::SignedIn(next)) => sse::redirect(safe_next(&next)).into_response(),
		Ok(Linked::SecondFactor) => sse::redirect("/login/two-step").into_response(),
		Err(ServerError::InvalidCredentials) => {
			sse::signals(&json!({ "_error": "Wrong password.", "password": "" })).into_response()
		}
		Err(e) => {
			sse::signals(&json!({ "_error": error::message(&e), "password": "" })).into_response()
		}
	}
}
