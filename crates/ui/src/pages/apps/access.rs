//! The access rules of an application, on two pages. Access: whether it is on the public
//! ingress at all, which addresses may reach it and its basic-auth users. Edge (with the edge
//! server, `edge`): the rate limit, body size, headers and redirects.
//!
//! Traefik does the work: the next deploy writes these settings as middlewares on the
//! container's labels, so a saved change offers to redeploy, like every other setting of an
//! application. Nothing here reads the database: `access_rules::service` hands over an
//! [`AccessView`]. Basic-auth passwords are write-only; the page lists user names only.

use std::net::IpAddr;

use axum::Router;
use axum::extract::{Path, State};
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value, json};

use super::{
	AppPath, Tab, app_url, choice_card, forbid_unless_allowed, load, page, saved_slot, switch_row,
};
use crate::components::{
	BannerKind, INPUT, LABEL, Size, TEXTAREA, Tone, Variant, badge, banner, button_class, card,
	card_content, card_section, empty_state, icon, later_controls, save_bar, save_bar_in,
	save_bar_saved, save_bar_saved_in, soon_tag, table,
};
use crate::extract::TeamCtx;
use crate::layout::form_error;
use crate::sse::{self, js_string};
use crate::{error, sse::Events};
use podkit_core::access_rules::Rules;
use podkit_core::access_rules::service::{self as access, AccessView, RulesInput};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::error::ServerError;
use podkit_core::ids::{ApplicationId, ProjectId, TeamId};
use podkit_core::state::AppState;

const APP: &str = "/teams/{team_id}/projects/{project_id}/apps/{app_id}/access";
const HINT: &str = "ui-hint";

pub fn router() -> Router<AppState> {
	Router::new()
		.route(APP, get(access_page).post(rules_save))
		.route(&format!("{APP}/raw"), post(raw_save))
		.route(&format!("{APP}/users"), post(user_set))
		.route(&format!("{APP}/users/{{name}}/delete"), post(user_remove))
}

/// The signals of the Access page's rules form; its save bar watches them.
const ACCESS_FIELDS: &[&str] = &["acc_internal", "acc_allow", "acc_deny"];

/// The signals of the Edge page's rules form; its save bar watches them.
const EDGE_FIELDS: &[&str] = &[
	"acc_rate",
	"acc_burst",
	"acc_body",
	"acc_headers",
	"acc_redirect_https",
	"acc_redirect_www",
	"acc_redirect_permanent",
	"acc_redirects",
	"acc_req_headers",
	"acc_resp_headers",
];

/// The initial value of every signal of the access rules.
fn signals(view: &AccessView) -> Map<String, Value> {
	let r = &view.rules;
	let num = |n: Option<i32>| n.map_or_else(String::new, |n| n.to_string());
	let Value::Object(map) = json!({
		"acc_internal": if r.internal_only { "on" } else { "off" },
		"acc_allow": r.allow_cidrs.join("\n"),
		"acc_deny": r.deny_cidrs.join("\n"),
		"acc_rate": num(r.rate_average),
		"acc_burst": num(r.rate_burst),
		"acc_body": num(r.max_body_mb),
		"acc_headers": r.security_headers,
		"acc_redirect_https": r.redirect_https,
		"acc_redirect_www": r.redirect_www,
		"acc_redirect_permanent": r.redirect_permanent,
		"acc_redirects": r
			.redirect_rules
			.iter()
			.map(|x| format!("{} => {}", x.regex, x.replacement))
			.collect::<Vec<_>>()
			.join("\n"),
		"acc_req_headers": header_lines(&r.request_headers),
		"acc_resp_headers": header_lines(&r.response_headers),
		"acc_raw": view.raw_labels.as_ref().map_or_else(String::new, |l| l.join("\n")),
		"acc_user": "",
		"acc_pass": "",
	}) else {
		return Map::new();
	};
	map
}

/// `Name: value` per line, as the form takes them.
fn header_lines(headers: &std::collections::BTreeMap<String, String>) -> String {
	headers
		.iter()
		.map(|(name, value)| format!("{name}: {value}"))
		.collect::<Vec<_>>()
		.join("\n")
}

/// The signals a page declares: `keys` of `view`, and the form's error line.
fn page_signals(view: &AccessView, keys: &[&str]) -> Map<String, Value> {
	let mut map = signals(view);
	map.retain(|k, _| keys.contains(&k.as_str()));
	map.insert("_error".to_owned(), json!(""));
	map
}

/// Where this request came from, for the "add my IP" button.
fn client_ip(parts: &Parts) -> Option<IpAddr> {
	podkit_core::client_ip::client_addr(
		podkit_core::client_ip::peer_of(&parts.extensions),
		&parts.headers,
	)
}

fn lines_field(label: &str, signal: &str, help_id: &str, help: &str, placeholder: &str) -> Markup {
	html! {
		div class="flex flex-col gap-1" {
			label class=(LABEL) for=(signal) { (label) }
			textarea id=(signal) class=(TEXTAREA) rows="3" placeholder=(placeholder) autocomplete="off" autocapitalize="none"
				autocorrect="off" spellcheck="false" aria-describedby=(help_id) "data-bind"=(signal) {}
			span id=(help_id) class=(HINT) { (help) }
		}
	}
}

fn number_field(label: &str, signal: &str, placeholder: &str) -> Markup {
	html! {
		label class=(LABEL) {
			(label)
			input class=(INPUT) type="text" inputmode="numeric" pattern="[0-9]{1,6}" autocomplete="off"
				placeholder=(placeholder) enterkeyhint="next" "data-bind"=(signal);
		}
	}
}

const ROOTLESS_WARNING: &str = "This server runs rootless Podman, where the proxy cannot see the caller's address: allowlists match nobody and rate limits are shared by all callers. Use rootful Podman, or Podman 6 with the setting the server's page names.";

/// Who can reach the application: on the public ingress or not, and which addresses.
fn access_form(base: &str, view: &AccessView, my_ip: Option<IpAddr>, can_update: bool) -> Markup {
	let save = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{base}/access"))
	);
	let add_ip = my_ip.map(|ip| {
		let quoted = js_string(&ip.to_string());
		(
			ip,
			format!("$acc_allow = ($acc_allow.split(/[\\s,]+/).includes({quoted}) ? $acc_allow : ($acc_allow.trim() + '\\n' + {quoted}).trim())"),
		)
	});
	let internal = view.rules.internal_only;
	html! {
		form class="flex flex-col gap-6" "data-on:submit"=(save) aria-label="Access rules" {
			(card(&html! {
				(card_section("Who can reach it", Some("Applies from the next deploy, to the default address and every domain."), None))
				(card_content(&html! {
					@if !can_update {
						p class="text-sm text-muted-foreground" { "You can read these rules but not change them." }
					}
					fieldset class="ui-choice-grid ui-choice-fit" disabled[!can_update] {
						legend class="sr-only" { "Public access" }
						(choice_card("acc_internal", "off", !internal, "Public", "On the ingress: answers on its default address and its domains."))
						(choice_card("acc_internal", "on", internal, "Internal only", "No public route. Only resources on its networks reach it."))
						// Not bound to the signal: it cannot be picked, so it never reaches a save.
						label class="ui-choice" {
							input type="radio" name="acc_members" disabled;
							span class="font-medium flex items-center gap-2" { "Team members" (soon_tag()) }
							span class="ui-hint" { "Sign in with podkit first." }
						}
					}
					fieldset class="m-0 flex min-w-0 flex-col gap-4 border-0 p-0" disabled[!can_update] {
						legend class="sr-only" { "Addresses" }
						@if view.rootless {
							div "data-show"="$acc_allow.trim() || $acc_deny.trim()" style="display: none" {
								(banner(BannerKind::Warning, None, ROOTLESS_WARNING, None))
							}
						}
						(lines_field("Allow only these addresses", "acc_allow", "acc-allow-help",
							"One address or range (10.0.0.0/8) per line. Leave empty to allow any address.", "203.0.113.7\n10.0.0.0/8"))
						@if let Some((ip, expr)) = &add_ip {
							div {
								button type="button" class=(button_class(Variant::Outline, Size::Sm)) "data-on:click"=(expr) {
									"Add my IP (" (ip) ")"
								}
							}
						}
						details class="ui-disclosure" open[!view.rules.deny_cidrs.is_empty()] {
							summary { "Refuse some addresses" }
							div class="pt-4" {
								(lines_field("Refuse these addresses", "acc_deny", "acc-deny-help",
									"Cut out of the allowed addresses. Traefik has no deny list, so podkit works out the ranges that are left.", "198.51.100.0/24"))
							}
						}
						p class=(HINT) { "Addresses are matched against the connection Traefik sees. Behind another proxy or a NAT that is the proxy's address, not the visitor's." }
					}
				}))
			}))
			@if can_update { (save_bar(ACCESS_FIELDS)) }
		}
	}
}

/// What the proxy does to a request and its response: limits, headers and redirects.
fn proxy_form(base: &str, view: &AccessView, can_update: bool) -> Markup {
	let rootless = view.rootless;
	let save = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{base}/access"))
	);
	html! {
		form class="flex flex-col gap-6" "data-on:submit"=(save) aria-label="Proxy rules" {
			(card(&html! {
				(card_section("Proxy", Some("What the proxy does in front of this application. Applies from the next deploy."), None))
				(card_content(&html! {
					@if !can_update {
						p class="text-sm text-muted-foreground" { "You can read these rules but not change them." }
					}
					fieldset class="m-0 flex min-w-0 flex-col gap-4 border-0 p-0" disabled[!can_update] {
						legend class="sr-only" { "Limits and headers" }
						(switch_row("acc-headers", "acc_headers", "Security headers",
							Some("HSTS for a year, no framing, no content sniffing, a strict referrer policy. On for new applications; turn it off if the app embeds itself or sets its own."), !can_update))
						(later_controls("proxy-protocol", &html! {
							div class="flex flex-col gap-4" {
								@for title in ["Compress responses", "HTTP/3"] {
									label class="ui-switch-line" {
										span class="flex items-center gap-2" { (title) (soon_tag()) }
										input type="checkbox" switch role="switch" class="ui-switch";
									}
								}
							}
						}))
						@if rootless {
							div "data-show"="$acc_rate.trim()" style="display: none" {
								(banner(BannerKind::Warning, None, ROOTLESS_WARNING, None))
							}
						}
						div class="grid grid-cols-1 gap-4 sm:grid-cols-3" {
							(number_field("Requests per second", "acc_rate", "No limit"))
							(number_field("Burst", "acc_burst", "1"))
							(number_field("Largest request body (MB)", "acc_body", "No limit"))
						}
						span class=(HINT) { "The rate is per client address. A burst is how many requests above it are let through at once; it needs a rate." }
						(lines_field("Request headers", "acc_req_headers", "acc-req-headers-help",
							"One per line: Name: value. Added to every request on its way to the application. A name with no value removes the header.",
							"X-Forwarded-Team: blue"))
						(lines_field("Extra response headers", "acc_resp_headers", "acc-resp-headers-help",
							"One per line: Name: value. Added to every response. A name with no value removes the header, so Server: removes the Server header.",
							"X-Robots-Tag: noindex"))
					}
				}))
			}))
			(card(&html! {
				(card_section("Redirects", None, None))
				(card_content(&html! {
					fieldset class="m-0 flex min-w-0 flex-col gap-4 border-0 p-0" disabled[!can_update] {
						legend class="sr-only" { "Redirects" }
						(redirect_table(&view.rules))
						(switch_row("acc-redirect-https", "acc_redirect_https", "Send HTTP to HTTPS",
							Some("On by default. Plain HTTP requests for the custom domains go to HTTPS. The default address stays on HTTP."), !can_update))
						(switch_row("acc-redirect-www", "acc_redirect_www", "Canonical www",
							Some("The other spelling of each custom domain (www. added or removed) goes to the domain. Each needs its own DNS record: a certificate is ordered for it."), !can_update))
						(switch_row("acc-redirect-permanent", "acc_redirect_permanent", "Permanent redirects",
							Some("301 instead of 302, for the redirects here. Browsers remember a 301."), !can_update))
						(lines_field("Redirect by expression", "acc_redirects", "acc-redirects-help",
							"One per line: expression => target. The expression matches the whole URL (https://host/path?query) in Go syntax; ${1} is the first group. They run first, on the default address and every domain.",
							"^https://example.com/old/(.*) => https://example.com/new/${1}"))
					}
				}))
			}))
			@if can_update { (save_bar(EDGE_FIELDS)) }
		}
	}
}

/// The saved redirects by expression, one to a row, with the status they answer.
fn redirect_table(rules: &Rules) -> Markup {
	let code = if rules.redirect_permanent {
		"301"
	} else {
		"302"
	};
	let rows: Vec<Vec<Markup>> = rules
		.redirect_rules
		.iter()
		.map(|r| {
			vec![
				html! { code class="font-mono break-all" { (r.regex) } },
				html! { code class="font-mono break-all" { (r.replacement) } },
				badge(Tone::Neutral, code),
			]
		})
		.collect();
	html! {
		@if !rows.is_empty() {
			(table("redirect-table", "Saved redirects", &["From", "To", "Code"], &rows))
		}
	}
}

/// The hand-written Traefik labels, for whoever may change servers: they reach what the proxy
/// does for every application, so an administrator sets them. Off while empty.
fn raw_card(base: &str) -> Markup {
	let save = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{base}/access/raw"))
	);
	html! {
		div id="access-raw" {
			form "data-on:submit"=(save) aria-label="Raw Traefik labels" {
				(card(&html! {
					(card_section("Raw Traefik labels", Some("For what the settings above do not cover. Only an administrator can set them; each save is in the audit log."), None))
					(card_content(&html! {
						div class="flex flex-col gap-4" {
							(lines_field("Labels", "acc_raw", "acc-raw-help",
								"One key=value per line. Only a middleware named app-<id>-raw-<name>, the middlewares of this application's routers and the options of its load balancer (not its servers) are accepted. The rule, entrypoints, TLS and servers are managed by podkit. Not applied on a podgate server.",
								"traefik.http.middlewares.app-1-raw-cors.headers.accesscontrolalloworiginlist=https://example.com"))
							(save_bar_in("raw", &["acc_raw"]))
						}
					}))
				}))
			}
		}
	}
}

fn users_card(base: &str, users: &[String], can_update: bool) -> Markup {
	let add = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{base}/access/users"))
	);
	html! {
		div id="access-users" {
			(card(&html! {
				(card_section("Basic auth", Some("Visitors must sign in with one of these users. Passwords are hashed with bcrypt and never shown again."), None))
				div class="ui-card-list" {
					@if users.is_empty() {
						(empty_state("lock", "No login is asked for.", Some("Add a user to put a username and password in front of the application."), None))
					} @else {
						ul class="ui-card-rows" aria-label="Basic auth users" {
							@for name in users {
								li class="ui-card-row" {
									span class="font-mono text-sm break-all" { (name) }
									@if can_update {
										button type="button" class=(button_class(Variant::Ghost, Size::Icon)) aria-label={ "Remove " (name) }
											"data-on:click"={ "@post(" (js_string(&format!("{base}/access/users/{name}/delete"))) ")" } {
											(icon("trash-2"))
										}
									}
								}
							}
						}
					}
				}
				@if can_update {
					(card_content(&html! {
						form class="flex flex-col gap-4" "data-on:submit"=(add) aria-labelledby="access-user-title" {
							h3 id="access-user-title" class="m-0 text-sm font-medium" { "Add a user, or set a new password" }
							div class="grid grid-cols-1 gap-4 sm:grid-cols-2" {
								label class=(LABEL) {
									"Username"
									input class={ (INPUT) " font-mono" } type="text" required maxlength="64" autocomplete="off" autocapitalize="none"
										autocorrect="off" spellcheck="false" "data-bind:acc_user";
								}
								label class=(LABEL) {
									"Password"
									input class=(INPUT) type="password" required minlength="8" maxlength="72" autocomplete="new-password"
										"data-bind:acc_pass";
								}
							}
							(form_error())
							div {
								button type="submit" class=(button_class(Variant::Outline, Size::Md)) "data-indicator:_busy" "data-attr:disabled"="$_busy" { "Save user" }
							}
						}
					}))
				}
			}))
		}
	}
}

/// The proxy rules of the Edge page with their signals, and, for an administrator, the raw
/// labels. Reads the rules itself, so the caller only places it.
pub(super) fn proxy_section(ctx: &TeamCtx, base: &str, view: &AccessView) -> Markup {
	let can_update = ctx.perms.can(Action::Update, Resource::Domain);
	let mut signals = page_signals(view, EDGE_FIELDS);
	if let Some(labels) = &view.raw_labels {
		signals.insert("acc_raw".to_owned(), json!(labels.join("\n")));
	}
	html! {
		div class="flex flex-col gap-6" data-signals=(Value::Object(signals).to_string()) {
			(proxy_form(base, view, can_update))
			@if view.raw_labels.is_some() { (raw_card(base)) }
		}
	}
}

async fn access_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	parts: Parts,
	Path((_, project, app)): Path<(TeamId, ProjectId, ApplicationId)>,
) -> Result<Markup, Response> {
	forbid_unless_allowed(&ctx, Tab::Access)?;
	let (project, app) = load(&s, &ctx, project, app).await?;
	let view = access::get(&s.db, ctx.user.id, ctx.team.id, project.id, app.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let base = app_url(ctx.team.id, project.id, app.id);
	let can_update = ctx.perms.can(Action::Update, Resource::Domain);
	let mut signals = page_signals(&view, ACCESS_FIELDS);
	signals.insert("acc_user".to_owned(), json!(""));
	signals.insert("acc_pass".to_owned(), json!(""));
	let content = html! {
		div class="flex flex-col gap-6" data-signals=(Value::Object(signals).to_string()) {
			(saved_slot(&ctx, &base, false))
			(access_form(&base, &view, client_ip(&parts), can_update))
			(users_card(&base, &view.users, can_update))
		}
	};
	Ok(page(&s, &ctx, &project, &app, Tab::Access, &content).await)
}

/// What the Security tab says about the application's access, with the way to change it.
pub(super) fn security_card(base: &str, view: &AccessView) -> Markup {
	let r = &view.rules;
	let line = |on: bool, text: &str| {
		html! {
			li class="flex items-center gap-2" {
				(icon(if on { "circle-check" } else { "minus" }))
				span class=(if on { "" } else { "text-muted-foreground" }) { (text) }
			}
		}
	};
	html! {
		(card(&html! {
			(card_section("Access", Some("What Traefik does to requests before they reach this application."), None))
			(card_content(&html! {
				@if r.internal_only {
					(banner(BannerKind::Info, Some("Internal only."), "It has no public route; only the resources on its networks reach it.", None))
				}
				ul class="m-0 flex list-none flex-col gap-2 p-0 text-sm" {
					(line(!r.allow_cidrs.is_empty() || !r.deny_cidrs.is_empty(), "IP allow and deny lists"))
					(line(r.rate_average.is_some(), "Rate limit"))
					(line(!view.users.is_empty(), "Basic auth"))
					(line(r.max_body_mb.is_some(), "Request size limit"))
					(line(r.security_headers, "Security headers"))
					(line(r.redirect_https || r.redirect_www || !r.redirect_rules.is_empty(), "Redirects"))
					(line(!r.request_headers.is_empty() || !r.response_headers.is_empty(), "Custom headers"))
				}
				p class="m-0 text-sm" {
					a class="ui-link" href={ (base) "/access" } { "Change access" }
					" or "
					a class="ui-link" href={ (base) "/edge" } { "change limits, headers and redirects" }
				}
			}))
		}))
	}
}

// --- actions -------------------------------------------------------------------------------

fn lenient<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
	Ok(match Value::deserialize(d)? {
		Value::String(s) => s,
		Value::Number(n) => n.to_string(),
		_ => String::new(),
	})
}

#[derive(Deserialize, Default)]
#[serde(default)]
#[allow(
	clippy::struct_field_names,
	clippy::struct_excessive_bools,
	reason = "the fields are the page's signals"
)]
struct RulesSignals {
	acc_internal: String,
	acc_allow: String,
	acc_deny: String,
	#[serde(deserialize_with = "lenient")]
	acc_rate: String,
	#[serde(deserialize_with = "lenient")]
	acc_burst: String,
	#[serde(deserialize_with = "lenient")]
	acc_body: String,
	acc_headers: bool,
	acc_redirect_https: bool,
	acc_redirect_www: bool,
	acc_redirect_permanent: bool,
	acc_redirects: String,
	acc_req_headers: String,
	acc_resp_headers: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawSignals {
	acc_raw: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct UserSignals {
	acc_user: String,
	acc_pass: String,
}

/// What every action ends with: the "saved, redeploy" banner.
fn saved(ctx: &TeamCtx, base: &str) -> Events {
	sse::patch(&saved_slot(ctx, base, true))
}

/// Saves the rules. The Access and Edge pages each send their own fields; the rest keep
/// what is stored.
async fn rules_save(
	State(s): State<AppState>,
	ctx: TeamCtx,
	path: AppPath,
	ReadSignals(sent): ReadSignals<Map<String, Value>>,
) -> Response {
	let Path((_, project, app)) = path;
	let result = async {
		let stored = access::get(&s.db, ctx.user.id, ctx.team.id, project, app).await?;
		let mut all = signals(&stored);
		all.extend(sent.clone());
		let sig: RulesSignals = serde_json::from_value(Value::Object(all))
			.map_err(|_| ServerError::Validation("The form could not be read.".to_owned()))?;
		let input = RulesInput {
			allow: sig.acc_allow,
			deny: sig.acc_deny,
			rate_average: sig.acc_rate,
			rate_burst: sig.acc_burst,
			max_body_mb: sig.acc_body,
			security_headers: sig.acc_headers,
			redirect_https: sig.acc_redirect_https,
			redirect_www: sig.acc_redirect_www,
			redirect_permanent: sig.acc_redirect_permanent,
			redirect_rules: sig.acc_redirects,
			request_headers: sig.acc_req_headers,
			response_headers: sig.acc_resp_headers,
		};
		access::save(&s.db, ctx.user.id, ctx.team.id, project, app, &input).await?;
		let internal = sig.acc_internal == "on";
		if internal != stored.rules.internal_only {
			access::set_internal(&s.db, ctx.user.id, ctx.team.id, project, app, internal).await?;
		}
		access::get(&s.db, ctx.user.id, ctx.team.id, project, app).await
	}
	.await;
	match result {
		Ok(view) => {
			let base = app_url(ctx.team.id, project, app);
			// Only what this page holds: patching the others would create them here, and the
			// next save would send them.
			let mut fields = signals(&view);
			fields.retain(|k, _| {
				sent.contains_key(k)
					&& (ACCESS_FIELDS.contains(&k.as_str()) || EDGE_FIELDS.contains(&k.as_str()))
			});
			fields.insert("_error".to_owned(), Value::String(String::new()));
			sse::signals(&Value::Object(fields))
				.and(saved(&ctx, &base))
				.and(sse::toast("Access rules saved"))
				.and(save_bar_saved())
				.into_response()
		}
		Err(e) => error::action(&e),
	}
}

async fn raw_save(
	State(s): State<AppState>,
	ctx: TeamCtx,
	path: AppPath,
	ReadSignals(sig): ReadSignals<RawSignals>,
) -> Response {
	let Path((_, project, app)) = path;
	let result = async {
		access::set_raw_labels(&s.db, ctx.user.id, ctx.team.id, project, app, &sig.acc_raw).await?;
		access::get(&s.db, ctx.user.id, ctx.team.id, project, app).await
	}
	.await;
	match result {
		Ok(view) => {
			let base = app_url(ctx.team.id, project, app);
			let labels = view.raw_labels.unwrap_or_default().join("\n");
			sse::signals(&json!({ "acc_raw": labels, "_raw_error": "" }))
				.and(saved(&ctx, &base))
				.and(sse::toast("Raw labels saved"))
				.and(save_bar_saved_in("raw"))
				.into_response()
		}
		Err(e) => sse::signals(&json!({ "_raw_error": error::message(&e) })).into_response(),
	}
}

async fn users_patch(ctx: &TeamCtx, s: &AppState, path: (ProjectId, ApplicationId)) -> Response {
	let (project, app) = path;
	match access::get(&s.db, ctx.user.id, ctx.team.id, project, app).await {
		Ok(view) => {
			let base = app_url(ctx.team.id, project, app);
			let can_update = ctx.perms.can(Action::Update, Resource::Domain);
			sse::patch(&users_card(&base, &view.users, can_update))
				.and(saved(ctx, &base))
				.and(sse::signals(
					&json!({ "acc_user": "", "acc_pass": "", "_error": "" }),
				))
				.into_response()
		}
		Err(e) => error::action(&e),
	}
}

async fn user_set(
	State(s): State<AppState>,
	ctx: TeamCtx,
	path: AppPath,
	ReadSignals(sig): ReadSignals<UserSignals>,
) -> Response {
	let Path((_, project, app)) = path;
	match access::set_password(
		&s.db,
		ctx.user.id,
		ctx.team.id,
		project,
		app,
		&sig.acc_user,
		&sig.acc_pass,
	)
	.await
	{
		Ok(()) => users_patch(&ctx, &s, (project, app)).await,
		Err(e) => error::action(&e),
	}
}

async fn user_remove(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app, name)): Path<(TeamId, ProjectId, ApplicationId, String)>,
) -> Response {
	match access::remove_user(&s.db, ctx.user.id, ctx.team.id, project, app, &name).await {
		Ok(()) => users_patch(&ctx, &s, (project, app)).await,
		Err(e) => error::action(&e),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn view(rootless: bool) -> AccessView {
		AccessView {
			rules: podkit_core::access_rules::Rules::default(),
			users: Vec::new(),
			rootless,
			raw_labels: None,
		}
	}

	#[test]
	fn the_my_ip_button_names_the_address_and_only_exists_when_it_is_known() {
		let ip: IpAddr = "203.0.113.7".parse().unwrap();
		let with = access_form("/x", &view(false), Some(ip), true).into_string();
		assert!(with.contains("Add my IP (203.0.113.7)"), "{with}");
		assert!(
			with.contains("type=\"button\""),
			"a helper must not submit the form: {with}"
		);
		let without = access_form("/x", &view(false), None, true).into_string();
		assert!(!without.contains("Add my IP"), "{without}");
	}

	#[test]
	fn the_address_warning_is_for_rootless_servers_and_shows_once_a_rule_needs_the_address() {
		let rootless = access_form("/x", &view(true), None, true).into_string();
		assert!(rootless.contains(ROOTLESS_WARNING), "{rootless}");
		assert!(
			rootless.contains("data-show=\"$acc_allow.trim() || $acc_deny.trim()\""),
			"{rootless}"
		);
		let limits = proxy_form("/x", &view(true), true).into_string();
		assert!(
			limits.contains("data-show=\"$acc_rate.trim()\""),
			"{limits}"
		);
		let rootful = access_form("/x", &view(false), None, true).into_string();
		assert!(!rootful.contains("rootless Podman"), "{rootful}");
	}

	#[test]
	fn a_reader_gets_a_disabled_form_and_no_save_bar() {
		let access = access_form("/x", &view(false), None, false).into_string();
		let proxy = proxy_form("/x", &view(false), false).into_string();
		for html in [access, proxy] {
			assert!(
				html.contains("You can read these rules but not change them."),
				"{html}"
			);
			assert!(!html.contains("ui-save-bar"), "{html}");
			assert!(
				html.contains("<fieldset class=\"ui-choice-grid ui-choice-fit\" disabled")
					|| html.contains("border-0 p-0\" disabled"),
				"{html}"
			);
		}
	}

	#[test]
	fn the_client_address_is_the_socket_peer_unless_a_trusted_proxy_forwards_it() {
		use axum::extract::ConnectInfo;
		use std::net::SocketAddr;
		// No `TRUSTED_PROXIES` is set in tests: nobody's forwarding header is believed, not
		// even a proxy on this machine's. The trusted case is in `sec_cleanup`.
		let mut req = axum::http::Request::builder()
			.uri("/")
			.header("x-forwarded-for", "198.51.100.4")
			.body(())
			.unwrap();
		req.extensions_mut()
			.insert(ConnectInfo("127.0.0.1:1234".parse::<SocketAddr>().unwrap()));
		let (parts, ()) = req.into_parts();
		assert_eq!(
			client_ip(&parts).map(|i| i.to_string()).as_deref(),
			Some("127.0.0.1")
		);
	}
}
