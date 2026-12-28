//! Account → Security: the signed-in person's own sign-in settings. An authenticator app, recovery
//! codes, passkeys, the sessions that are open, and the identity providers linked to the
//! account. It sits inside a team's frame (`/teams/{team}/account/security`) because the shell
//! needs one, but nothing on it belongs to the team, and a team that requires two-step
//! verification sends its members here until they have set it up.
//!
//! Changing the password asks for the current one, and for a code when the account has a
//! second factor; it signs the account out everywhere else.
//!
//! Changes that would weaken the account (turning a factor off, new recovery codes, removing a
//! passkey) ask for the password again when the account has one. Recovery codes are shown
//! once, in the response that makes them, and never again.
//!
//! The handlers call `two_factor`, `sso` and `auth` services only.

use std::net::IpAddr;

use crate::fmt;
use axum::Router;
use axum::extract::{Json, Path, Request, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chadcn::{Attributes, Id, Label};
use chadcn_components::button::{Button, Size, Variant};
use chadcn_components::card::Card;
use chadcn_components::dialog::Dialog;
use chadcn_components::disclosure::Disclosure;
use chadcn_components::field::{Input, PasswordField};
use chadcn_components::icon as glyphs;
use chadcn_components::list_item::{List, ListItem};
use chadcn_components::one_time_code::OneTimeCode;
use datastar::axum::ReadSignals;
use maud::{Markup, Render, html};
use serde::Deserialize;
use serde_json::{Value, json};

use tower_cookies::Cookies;

use crate::assets::passkey_script;
use crate::components::{BannerKind, Tone, badge, banner, glyph, icon, notice, table};
use crate::extract::{TeamCtx, UiUser};
use crate::layout::{app_page, form_error};
use crate::pages::settings::settings_body;
use crate::sse::{self, js_string};
use crate::{error, shell};
use podkit_core::auth::origin::external_base;
use podkit_core::auth::{self, SessionToken};
use podkit_core::client_ip::{peer_of, untrusted_proxy};
use podkit_core::error::{AppResult, ServerError};
use podkit_core::ids::{IdentityId, PasskeyId};
use podkit_core::quotas::service::is_instance_admin;
use podkit_core::sso::signin;
use podkit_core::state::AppState;
use podkit_core::two_factor::policy::{self, Standing};
use podkit_core::two_factor::service::{self as tf, Enrollment, Status};
use podkit_core::two_factor::{passkeys, totp};

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/teams/{team_id}/account/security", get(page))
		.route(
			"/teams/{team_id}/account/security/password",
			post(password_change),
		)
		.route(
			"/teams/{team_id}/account/security/totp/start",
			post(totp_start),
		)
		.route(
			"/teams/{team_id}/account/security/totp/confirm",
			post(totp_confirm),
		)
		.route(
			"/teams/{team_id}/account/security/totp/cancel",
			post(totp_cancel),
		)
		.route(
			"/teams/{team_id}/account/security/totp/disable",
			post(totp_disable),
		)
		.route(
			"/teams/{team_id}/account/security/recovery",
			post(recovery_new),
		)
		.route(
			"/teams/{team_id}/account/security/passkeys/{passkey_id}/remove",
			post(passkey_remove),
		)
		.route(
			"/teams/{team_id}/account/security/sessions/{session_id}/revoke",
			post(session_revoke),
		)
		.route(
			"/teams/{team_id}/account/security/sessions/revoke-others",
			post(sessions_revoke_others),
		)
		.route(
			"/teams/{team_id}/account/security/identities/{identity_id}/unlink",
			post(identity_unlink),
		)
		.route("/account/passkeys/start", post(passkey_start))
		.route("/account/passkeys/finish", post(passkey_finish))
}

fn base(ctx: &TeamCtx) -> String {
	format!("/teams/{}/account/security", ctx.team.id)
}

/// What is left of a user-agent string a person can recognise: it is cut, and maud escapes it.
fn browser(user_agent: Option<&str>) -> String {
	let ua = user_agent.unwrap_or("Unknown browser");
	let known = [
		("Firefox/", "Firefox"),
		("Edg/", "Edge"),
		("Chrome/", "Chrome"),
		("Safari/", "Safari"),
	];
	let name = known.iter().find(|(m, _)| ua.contains(m)).map(|(_, n)| *n);
	let os = ["Windows", "Android", "iPhone", "iPad", "Mac OS X", "Linux"]
		.iter()
		.find(|o| ua.contains(**o))
		.copied();
	match (name, os) {
		(Some(n), Some(o)) => format!("{n} on {o}"),
		(Some(n), None) => n.to_owned(),
		_ => ua.chars().take(48).collect(),
	}
}

// --- pieces of the page ----------------------------------------------------------

/// The longest list of sessions shown open; the rest are folded away.
const SESSIONS_SHOWN: usize = 8;

const CONFIRM_DIALOG: Id<'static> = Id::new("confirm-dialog");

/// A bar under a new password, from its length alone: a long passphrase beats a short mix of
/// symbols. It is a hint; the server's only rule is the minimum length. `signal` is the field's
/// bound signal, a plain identifier written by the caller.
pub(crate) fn password_strength(signal: &str) -> Markup {
	let score = format!(
		"(${signal}.length < 8 ? (${signal} ? 1 : 0) : 2 + (${signal}.length >= 12) + (${signal}.length >= 16))"
	);
	let word = format!("['', 'Too short', 'Fair', 'Good', 'Strong'][{score}]");
	let width = format!("({score}) * 25 + '%'");
	html! {
		div class="ui-strength" {
			div class="ui-strength-head" {
				span { "Strength" }
				output aria-live="polite" "data-text"=(word) {}
			}
			div class="ui-strength-track" aria-hidden="true" {
				span class="ui-strength-fill" style="width: 0%" "data-style:width"=(width) {}
			}
		}
	}
}

/// Said under "Repeat it" as soon as it differs from the first field.
pub(crate) fn mismatch(first: &str, second: &str) -> Markup {
	html! {
		p class="ui-field-error" role="alert" style="display: none"
			"data-show"=(format!("${second} !== '' && ${first} !== ${second}")) {
			(icon("triangle-alert"))
			span { "The passwords don't match." }
		}
	}
}

/// The password card: the form to change it, or why there is none.
fn password_card(ctx: &TeamCtx, has_password: bool, second_factor: bool) -> Markup {
	let base = base(ctx);
	let change = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{base}/password"))
	);
	let body = html! {
		@if has_password {
			// `method="post"` keeps the passwords out of the address bar if the form is sent
			// before the scripts run.
			form class="flex flex-col gap-4" method="post" "data-on:submit"=(change) {
				(PasswordField::new(Label("Current password"), "cur")
					.id("pw-current")
					.required()
					.flag("data-bind:cur"))
				(PasswordField::new(Label("New password"), "npw")
					.id("pw-new")
					.new_password()
					.required()
					.help("At least 8 characters. A passphrase works well.")
					.attr("minlength", 8)
					.flag("data-bind:npw"))
				(password_strength("npw"))
				div {
					(PasswordField::new(Label("Repeat it"), "ncf")
						.id("pw-confirm")
						.new_password()
						.required()
						.attr("minlength", 8)
						.flag("data-bind:ncf"))
					(mismatch("npw", "ncf"))
				}
				@if second_factor {
					(Input::new(Label("Code from your app, or a recovery code"), "tfcode")
						.id("pw-code")
						.autocomplete("one-time-code")
						.required()
						.attr("spellcheck", "false")
						.flag("data-bind:tfcode"))
				}
				(form_error())
				div class="flex justify-end" {
					(Button::new("Change password")
						.variant(Variant::Primary)
						.submit()
						.flag("data-indicator:_busy")
						.attr("data-attr:disabled", "$_busy"))
				}
			}
		} @else {
			p class="text-sm text-muted-foreground" { "This account signs in through an identity provider and has no podkit password. Change it with the provider." }
		}
	};
	Card::new()
		.title("Password")
		.description("Changing it signs you out of every other session.")
		.body(body)
		.render()
}

/// The second factors, one row each, and the authenticator app being set up. Patched whole
/// after a step.
fn factor_rows(ctx: &TeamCtx, status: &Status, pending: Option<&Enrollment>) -> Markup {
	let base = base(ctx);
	let totp_off = format!("{base}/totp/disable");
	let mut rows: Vec<Vec<Markup>> = status
		.passkeys
		.iter()
		.map(|p| {
			vec![
				html! { "Passkey · " (p.name) },
				html! { (fmt::utc(p.created_at)) },
				html! { @if let Some(at) = p.last_used_at { (fmt::utc(at)) } @else { "Never" } },
				confirm_button(
					"Remove",
					&format!("{base}/passkeys/{}/remove", p.id),
					&format!("Remove the passkey {}?", p.name),
					"You will not be able to sign in with it any more.",
				),
			]
		})
		.collect();
	rows.push(vec![
		html! {
			"Authenticator app "
			@if status.totp { (badge(Tone::Success, "On")) } @else { (badge(Tone::Neutral, "Off")) }
			small class="ui-cell-note" { "A 6-digit code from your phone, asked for after your password." }
		},
		html! {},
		html! {},
		html! {
			@if status.totp {
				(confirm_button(
					"Turn off",
					&totp_off,
					"Turn off the authenticator app?",
					&if status.passkeys.is_empty() {
						"Signing in will need only your password again.".to_owned()
					} else {
						format!(
							"You still have {}: signing in with your password will keep asking for a second step. Remove the passkey as well to sign in with only your password.",
							passkeys_phrase(status.passkeys.len())
						)
					},
				))
			} @else if pending.is_none() {
				(Button::new("Set up").attr("data-on:click", format_args!("@post({})", js_string(&format!("{base}/totp/start")))))
			}
		},
	]);
	rows.push(vec![
		html! {
			"Recovery codes "
			@if status.enrolled() {
				(badge(if status.recovery_left > 2 { Tone::Neutral } else { Tone::Warning }, &format!("{} of {} left", status.recovery_left, tf::RECOVERY_CODES)))
			}
			small class="ui-cell-note" {
				@if status.enrolled() {
					"One-time codes for when your phone or passkey is not at hand."
				} @else {
					"Turn on an authenticator app or add a passkey first: the codes go with them."
				}
			}
		},
		html! {},
		html! {},
		html! {
			@if status.enrolled() {
				(confirm_button(
					"Make new codes",
					&format!("{base}/recovery"),
					"Make new recovery codes?",
					"The old codes stop working at once.",
				))
			}
		},
	]);
	html! {
		div id="two-factor" {
			(table(
				"two-factor-methods",
				"Two-factor methods and passkeys",
				&["Method", "Added", "Last used", ""],
				&rows,
			))
			@if let Some(setup) = pending {
				(totp_setup(&base, setup))
			}
		}
	}
}

fn totp_setup(base: &str, setup: &Enrollment) -> Markup {
	let qr = totp::qr(&setup.uri);
	let confirm = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{base}/totp/confirm"))
	);
	let cancel = format!("@post({})", js_string(&format!("{base}/totp/cancel")));
	html! {
		div {
			h3 class="ui-dialog-sub" { "Set up the authenticator app" }
			p class="cn-help" { "Scan the code with an app such as Aegis, 2FAS, Google Authenticator or your password manager." }
			div class="ui-totp-setup" {
				@if let Some(qr) = &qr {
					svg class="ui-qr" viewBox={ "0 0 " (qr.size) " " (qr.size) } role="img" aria-label="QR code for your authenticator app" shape-rendering="crispEdges" {
						path d=(qr.path) {}
					}
				}
				div class="ui-totp-key" {
					p class="cn-help" { "Can't scan it? Type this key into the app:" }
					code class="ui-mono ui-totp-secret" { (setup.secret) }
				}
			}
			form class="ui-totp-confirm" method="post" "data-on:submit"=(confirm) {
				(OneTimeCode::new(Label("Code from the app"), "code")
					.id("totp-code")
					.help("Six digits. Enter it to finish.")
					.required()
					.flag("data-bind:code"))
				(form_error())
				div class="ui-actions" {
					(Button::new("Turn on")
						.variant(Variant::Primary)
						.icon(glyphs::CHECK)
						.submit()
						.flag("data-indicator:_busy")
						.attr("data-attr:disabled", "$_busy"))
					(Button::new("Cancel").attr("data-on:click", &cancel))
				}
			}
		}
	}
}

/// A button that opens the shared "Confirm with your password" dialog for `action`.
fn confirm_button(label: &str, action: &str, title: &str, text: &str) -> Markup {
	let open = format!(
		"$_act = {}; $_title = {}; $_text = {}; $pw = ''; $_confirm_error = ''; el.commandForElement || document.getElementById('confirm-dialog').showModal()",
		js_string(action),
		js_string(title),
		js_string(text),
	);
	Button::new(label)
		.variant(Variant::Ghost)
		.opens(CONFIRM_DIALOG)
		.attr("data-on:click", &open)
		.render()
}

fn confirm_dialog(has_password: bool) -> Markup {
	Dialog::new(CONFIRM_DIALOG, "Are you sure?")
		.body(html! {
			div class="flex flex-col gap-3" {
				h3 class="ui-dialog-sub" "data-text"="$_title" {}
				p class="text-sm" "data-text"="$_text" {}
				@if has_password {
					(PasswordField::new(Label("Your password"), "pw")
						.id("confirm-pw")
						.flag("data-bind:pw"))
				}
				p class="text-sm text-destructive" role="alert" "data-show"="$_confirm_error" "data-text"="$_confirm_error" style="display: none" {}
			}
		})
		.footer(html! {
			(Button::new("Cancel").closes(CONFIRM_DIALOG).flag("autofocus"))
			(Button::new("Confirm")
				.variant(Variant::DangerSolid)
				.attr("data-on:click", "@post($_act)")
				.flag("data-indicator:_confirming")
				.attr("data-attr:disabled", "$_confirming"))
		})
		.render()
}

/// The codes, once. The slot exists on every page (hidden) so the passkey script can fill it.
fn codes_block(codes: &[String], back: &str) -> Markup {
	html! {
		div id="recovery-codes" data-passkey-codes hidden[codes.is_empty()] role="status" {
			(Card::new()
				.title("Save your recovery codes")
				.description("Each works once if you lose your phone or passkey. They are shown now and never again. Keep them somewhere safe, like your password manager.")
				.body(html! {
					ol class="ui-codes" {
						@for code in codes { li { code class="ui-mono" { (code) } } }
					}
					(Button::link("I saved them", back).variant(Variant::Primary).icon(glyphs::CHECK))
				}))
		}
	}
}

fn two_factor_card(
	ctx: &TeamCtx,
	status: &Status,
	pending: Option<&Enrollment>,
	rp_sync: &Markup,
) -> Markup {
	let body = html! {
		div class="flex flex-col gap-4" {
		(factor_rows(ctx, status, pending))
		div data-passkey-scope {
			div data-passkey-register-form {
				(Input::new(Label("New passkey's name"), "passkey-name")
					.autocomplete("off")
					.placeholder("Laptop, phone, YubiKey")
					.attr("maxlength", 60))
				div class="ui-actions" {
					(Button::new("Add a passkey")
						.icon(glyph("key-round"))
						.attr("data-passkey", "register")
						.flag("hidden"))
				}
			}
			p class="cn-help" data-passkey-status role="status" {}
			p class="cn-help" data-passkey-note hidden { "Passkeys need a secure connection (HTTPS, or localhost) and a browser that supports them." }
		}
		(rp_sync)
		}
	};
	Card::new()
		.title("Two-factor and passkeys")
		.description("A second step after your password. A passkey signs you in with your fingerprint, face or a security key, and counts as two-step verification.")
		.body(body)
		.render()
}

/// For the administrator: the addresses below are a proxy's, and how to get the visitors'.
fn proxy_hint(proxy: IpAddr) -> Markup {
	notice(
		BannerKind::Warning,
		&html! {
			b { "podkit sees a proxy's address instead of yours." }
			" This page came through " code class="ui-mono" { (proxy) }
			", so sessions, the audit log and the sign-in limits use that address for everybody behind it. If the proxy is yours, add the address to "
			code class="ui-mono" { "TRUSTED_PROXIES" }
			" and restart podkit. See docs/trusted-proxies.md."
		},
		None,
	)
}

fn sessions_card(
	ctx: &TeamCtx,
	sessions: &[auth::session::Entry],
	proxy: Option<IpAddr>,
) -> Markup {
	let base = base(ctx);
	let revoke_others = format!(
		"@post({})",
		js_string(&format!("{base}/sessions/revoke-others"))
	);
	let body = html! {
		div class="flex flex-col gap-4" {
		@if let Some(proxy) = proxy { (proxy_hint(proxy)) }
		(session_table(&base, "sessions-open", "Your open sessions", sessions.iter().take(SESSIONS_SHOWN)))
		@if sessions.len() > SESSIONS_SHOWN {
			(Disclosure::new(
				Label(&format!("{} older sessions", sessions.len() - SESSIONS_SHOWN)),
				session_table(&base, "sessions-older", "Your older sessions", sessions.iter().skip(SESSIONS_SHOWN)),
			).class("ui-more"))
		}
		@if sessions.iter().any(|s| !s.current) {
			div {
				(Button::new("Sign out all other sessions").attr("data-on:click", &revoke_others))
			}
		}
		}
	};
	Card::new()
		.title("Where you're signed in")
		.description("Sign out of any you do not recognise.")
		.body(body)
		.render()
}

fn session_table<'a>(
	base: &str,
	id: &str,
	caption: &str,
	sessions: impl Iterator<Item = &'a auth::session::Entry>,
) -> Markup {
	let rows: Vec<Vec<Markup>> = sessions
		.map(|s| {
			vec![
				html! {
					(browser(s.user_agent.as_deref()))
					@if let Some(ip) = &s.ip { small class="ui-mono" { " " (ip) } }
				},
				html! { (method_label(&s.method)) },
				html! { (fmt::utc(s.created_at)) },
				html! {
					@if s.current {
						(badge(Tone::Success, "This device"))
					} @else {
						(Button::new("Sign out")
							.variant(Variant::Ghost)
							.attr("data-on:click", format_args!("@post({})", js_string(&format!("{base}/sessions/{}/revoke", s.id)))))
					}
				},
			]
		})
		.collect();
	table(
		id,
		caption,
		&["Session", "Signed in with", "Started", ""],
		&rows,
	)
}

fn method_label(method: &str) -> &'static str {
	match method {
		"sso" => "Identity provider",
		"passkey" => "Passkey",
		_ => "Password",
	}
}

fn linked_card(ctx: &TeamCtx, linkages: &[signin::Linkage]) -> Markup {
	let base = base(ctx);
	let body = linkages
		.iter()
		.fold(List::new(Label("Linked sign-ins")), |list, l| {
			let unlink = format!("{base}/identities/{}/unlink", l.id.0);
			list.item(
				ListItem::new(&l.provider)
					.detail(l.email.as_deref().unwrap_or_default())
					.actions(
						Button::new("Unlink")
							.size(Size::Small)
							.attr(
								"data-on:click",
								format_args!("@post({})", js_string(&unlink)),
							)
							.render(),
					),
			)
		});
	Card::new()
		.title("Linked sign-ins")
		.description("Identity providers that sign in to this account.")
		.flush()
		.body(body.render())
		.render()
}

/// What the teams the person is in ask of them.
async fn policy_banners(s: &AppState, ctx: &TeamCtx) -> AppResult<Markup> {
	let mut out = Vec::new();
	for team in &ctx.teams {
		match policy::standing(&s.db, ctx.user.id, team.id).await? {
			Standing::Fine => {}
			Standing::Grace(deadline) => out.push(banner(
				BannerKind::Warning,
				Some(&format!("{} requires two-step verification.", team.name)),
				&format!(
					"Set it up before {}, or you lose access to the team.",
					fmt::utc(deadline)
				),
				None,
			)),
			Standing::Blocked => out.push(banner(
				BannerKind::Error,
				Some(&format!("{} requires two-step verification.", team.name)),
				"You cannot open that team until you turn on an authenticator app or add a passkey.",
				None,
			)),
		}
	}
	Ok(html! { @for b in &out { (b) } })
}

async fn render(
	s: &AppState,
	ctx: &TeamCtx,
	token: &str,
	origin: &str,
	proxy: Option<IpAddr>,
) -> AppResult<Markup> {
	let user = ctx.user.id;
	let status = tf::status(&s.db, user).await?;
	let has_password = tf::has_password(&s.db, user).await?;
	let pending = if status.totp {
		None
	} else {
		tf::pending_totp(s, user).await?
	};
	let sessions = auth::service::sessions(&s.db, user, token).await?;
	let linkages = signin::linkages(&s.db, user).await?;
	let banners = policy_banners(s, ctx).await?;
	let sync = passkeys::sync_info(&s.db, origin, user).await?;
	let rp_sync = html! {
		div data-passkey-sync data-rp-id=(sync.rp_id) data-user-id=(sync.user_id) data-credential-ids=(sync.credential_ids) hidden {}
	};
	let base = base(ctx);
	let content = html! {
		(banners)
		div class="ui-settings-main" "data-signals"=(json!({ "code": "", "_error": "", "pw": "", "cur": "", "npw": "", "ncf": "", "tfcode": "", "_act": "", "_title": "", "_text": "", "_confirm_error": "" }).to_string()) {
			(codes_block(&[], &base))
			(password_card(ctx, has_password, status.enrolled()))
			(two_factor_card(ctx, &status, pending.as_ref(), &rp_sync))
			(sessions_card(ctx, &sessions, proxy))
			@if !linkages.is_empty() { (linked_card(ctx, &linkages)) }
			(confirm_dialog(has_password))
		}
		(passkey_script())
	};
	let account = format!("/teams/{}/account", ctx.team.id);
	Ok(app_page(
		ctx,
		"Sign-in and security",
		&[("Profile", Some(account)), ("Sign-in and security", None)],
		&settings_body(ctx, &content),
	))
}

async fn page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	headers: HeaderMap,
	SessionToken(token): SessionToken,
	req: Request,
) -> Response {
	let origin = external_base(&s.config, &headers);
	let proxy = match untrusted_proxy(peer_of(req.extensions()), &headers) {
		Some(proxy) if is_instance_admin(&s.db, ctx.user.id).await.unwrap_or(false) => Some(proxy),
		_ => None,
	};
	match render(&s, &ctx, &token, &origin, proxy).await {
		Ok(page) => page.into_response(),
		Err(e) => error::page(&ctx, &e),
	}
}

// --- actions -------------------------------------------------------------------------

/// Back to the page after a change, with a message for the toast.
fn done(cookies: &Cookies, ctx: &TeamCtx, message: &str) -> Response {
	shell::flash(cookies, Tone::Success, message);
	sse::redirect(&base(ctx)).into_response()
}

async fn card_now(s: &AppState, ctx: &TeamCtx, pending: Option<&Enrollment>) -> AppResult<Markup> {
	let status = tf::status(&s.db, ctx.user.id).await?;
	Ok(factor_rows(ctx, &status, pending))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct PasswordChangeSignals {
	cur: String,
	npw: String,
	ncf: String,
	tfcode: String,
}

async fn password_change(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	SessionToken(token): SessionToken,
	ReadSignals(sig): ReadSignals<PasswordChangeSignals>,
) -> Response {
	let refused = |message: &str| {
		sse::signals(&json!({
			"_error": message, "cur": "", "npw": "", "ncf": "", "tfcode": "",
		}))
		.into_response()
	};
	if sig.npw != sig.ncf {
		return refused("The new passwords don't match.");
	}
	let changed = auth::password::change(
		&s,
		ctx.user.id,
		&token,
		auth::password::Change {
			current: &sig.cur,
			new: &sig.npw,
			code: Some(sig.tfcode.as_str()),
		},
	)
	.await;
	match changed {
		Ok(_) => done(
			&cookies,
			&ctx,
			"Password changed. Every other session was signed out.",
		),
		Err(ServerError::TwoFactorCodeRequired) => {
			refused("Enter a code from your app or a recovery code.")
		}
		Err(e) => refused(&error::message(&e)),
	}
}

async fn totp_start(State(s): State<AppState>, ctx: TeamCtx) -> Response {
	let result = async {
		let setup = tf::begin_totp(&s, ctx.user.id).await?;
		card_now(&s, &ctx, Some(&setup)).await
	}
	.await;
	match result {
		Ok(card) => sse::patch(&card).into_response(),
		Err(e) => error::action(&e),
	}
}

async fn totp_cancel(State(s): State<AppState>, ctx: TeamCtx) -> Response {
	let result = async {
		tf::cancel_totp(&s.db, ctx.user.id).await?;
		card_now(&s, &ctx, None).await
	}
	.await;
	match result {
		Ok(card) => sse::patch(&card).into_response(),
		Err(e) => error::action(&e),
	}
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CodeSignals {
	code: String,
}

async fn totp_confirm(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	ReadSignals(sig): ReadSignals<CodeSignals>,
) -> Response {
	match tf::confirm_totp(&s, ctx.user.id, &sig.code).await {
		Ok(codes) if codes.is_empty() => done(&cookies, &ctx, "Authenticator app turned on."),
		Ok(codes) => reveal(&s, &ctx, &codes).await,
		Err(e) => {
			sse::signals(&json!({ "_error": error::message(&e), "code": "" })).into_response()
		}
	}
}

/// Patches in the new codes and the refreshed rows; the page is not reloaded, so the codes
/// are on screen until the person leaves.
async fn reveal(s: &AppState, ctx: &TeamCtx, codes: &[String]) -> Response {
	match card_now(s, ctx, None).await {
		Ok(rows) => sse::patch(&codes_block(codes, &base(ctx)))
			.and(sse::patch(&rows))
			.and(sse::script(
				"document.getElementById('confirm-dialog')?.close(); document.getElementById('recovery-codes')?.scrollIntoView({block: 'start'})",
			))
			.into_response(),
		Err(e) => error::action(&e),
	}
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct PasswordSignals {
	#[serde(rename = "pw")]
	password: String,
}

/// A refused confirmation says so inside the dialog.
fn confirm_failed(e: &ServerError) -> Response {
	sse::signals(&json!({ "_confirm_error": error::message(e), "pw": "" })).into_response()
}

async fn totp_disable(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	ReadSignals(sig): ReadSignals<PasswordSignals>,
) -> Response {
	match tf::disable_totp(&s.db, ctx.user.id, &sig.password).await {
		Ok(()) => {
			let left = match tf::status(&s.db, ctx.user.id).await {
				Ok(status) => status.passkeys.len(),
				Err(e) => return error::action(&e),
			};
			if left == 0 {
				return done(&cookies, &ctx, "Authenticator app turned off.");
			}
			shell::flash(
				&cookies,
				Tone::Warning,
				&format!(
					"Authenticator app turned off, but you still have {}: signing in with your password still asks for a second step. Remove the passkey to sign in with only your password.",
					passkeys_phrase(left)
				),
			);
			sse::redirect(&base(&ctx)).into_response()
		}
		Err(e) => confirm_failed(&e),
	}
}

fn passkeys_phrase(n: usize) -> String {
	if n == 1 {
		"a passkey".to_owned()
	} else {
		format!("{n} passkeys")
	}
}

async fn recovery_new(
	State(s): State<AppState>,
	ctx: TeamCtx,
	ReadSignals(sig): ReadSignals<PasswordSignals>,
) -> Response {
	match tf::regenerate_recovery_codes(&s.db, ctx.user.id, &sig.password).await {
		Ok(codes) => reveal(&s, &ctx, &codes).await,
		Err(e) => confirm_failed(&e),
	}
}

async fn passkey_remove(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	Path((_, id)): Path<(i64, PasskeyId)>,
	ReadSignals(sig): ReadSignals<PasswordSignals>,
) -> Response {
	match passkeys::remove(&s.db, ctx.user.id, id, &sig.password).await {
		Ok(()) => done(&cookies, &ctx, "Passkey removed."),
		Err(e) => confirm_failed(&e),
	}
}

async fn session_revoke(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	Path((_, id)): Path<(i64, i64)>,
) -> Response {
	match auth::service::revoke_session(&s.db, ctx.user.id, id).await {
		Ok(()) => done(&cookies, &ctx, "Signed out of that session."),
		Err(e) => error::action(&e),
	}
}

async fn sessions_revoke_others(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	SessionToken(token): SessionToken,
) -> Response {
	match auth::service::revoke_other_sessions(&s.db, ctx.user.id, &token).await {
		Ok(_) => done(&cookies, &ctx, "Signed out of every other session."),
		Err(e) => error::action(&e),
	}
}

async fn identity_unlink(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	Path((_, id)): Path<(i64, i64)>,
) -> Response {
	match signin::unlink(&s.db, ctx.user.id, IdentityId(id)).await {
		Ok(()) => done(&cookies, &ctx, "Provider sign-in removed."),
		Err(e) => error::action(&e),
	}
}

// --- the passkey ceremony (JSON, for passkey.js) ---------------------------------------

async fn passkey_start(State(s): State<AppState>, headers: HeaderMap, user: UiUser) -> Response {
	let origin = external_base(&s.config, &headers);
	let result = async {
		let email = auth::service::email_of(&s.db, user.id)
			.await?
			.ok_or(ServerError::NotFound)?;
		passkeys::start_enroll(&s.db, &origin, user.id, &email, &user.name).await
	}
	.await;
	match result {
		Ok(c) => Json(json!({ "flow": c.flow, "options": c.options })).into_response(),
		Err(e) => error::json(&e),
	}
}

#[derive(Deserialize)]
struct EnrollFinish {
	flow: String,
	#[serde(default)]
	name: String,
	credential: Value,
}

async fn passkey_finish(
	State(s): State<AppState>,
	headers: HeaderMap,
	user: UiUser,
	Json(body): Json<EnrollFinish>,
) -> Response {
	let origin = external_base(&s.config, &headers);
	let result = async {
		let credential = serde_json::from_value(body.credential).map_err(|_| {
			ServerError::Validation("The passkey answer could not be read.".to_owned())
		})?;
		passkeys::finish_enroll(&s.db, &origin, user.id, &body.flow, &body.name, &credential).await
	}
	.await;
	match result {
		Ok(codes) => Json(json!({ "codes": codes })).into_response(),
		Err(e) => error::json(&e),
	}
}
