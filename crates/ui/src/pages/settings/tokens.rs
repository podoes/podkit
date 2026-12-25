//! Settings → API tokens: make a token, see yours, revoke one.
//!
//! A token acts as the person who made it, narrowed to the scopes and projects picked here
//! (see `auth::tokens`). Any member may make one for themselves. The secret comes back once,
//! in the response to "Create token", and is never stored or sent again: the list shows only
//! the public prefix.
//!
//! The scope and project checkboxes bind one boolean signal each (`s_<scope>`, `p<id>`), so
//! the form is a plain set of native checkboxes grouped in `fieldset`s.

use std::collections::BTreeMap;

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;

use super::frame::{head, settings_body_with, settings_crumbs};
use crate::components::{
	BUTTON, BUTTON_DANGER, BannerKind, CHECKBOX, INPUT, LABEL, SELECT, Size, Tone, Variant, badge,
	banner, button_class, card, card_content, card_heading, copy_field, dialog, dialog_cancel,
	dialog_open_button, empty_state, icon,
};
use crate::error;
use crate::extract::TeamCtx;
use crate::layout::{app_page, form_error};
use crate::pages::projects::cards::relative_time;
use crate::sse::{self, js_string};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::auth::tokens::service::{self, CreateInput};
use podkit_core::auth::tokens::{ApiToken, Ceiling, Scope, expiry};
use podkit_core::error::ServerError;
use podkit_core::ids::{ApiTokenId, ProjectId, TeamId};
use podkit_core::projects;
use podkit_core::sandboxes::{RUNTIMES, SandboxNetwork};
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new()
		.route(
			"/teams/{team_id}/settings/api-tokens",
			get(page).post(create),
		)
		.route(
			"/teams/{team_id}/settings/api-tokens/{token_id}/revoke",
			post(revoke),
		)
}

const CREATE_DIALOG: &str = "new-token";

fn base(team: TeamId) -> String {
	format!("/teams/{team}/settings/api-tokens")
}

/// What a scope lets the token do, in the words the form shows.
fn blurb(scope: Scope) -> &'static str {
	match scope {
		Scope::Read => "Read anything you can read. Secrets stay hidden.",
		Scope::ReadSensitive => "Also reveal secrets, such as database passwords.",
		Scope::Write => "Create and update.",
		Scope::Deploy => "Deploy, restart and stop.",
		Scope::Delete => "Delete.",
		Scope::Sandbox => "Everything about sandboxes, and nothing else.",
		Scope::Exec => "Open shells and run commands in containers.",
		Scope::Root => "Everything above, and managing API tokens.",
	}
}

/// `read:sensitive` as a signal name: `s_read_sensitive`.
fn scope_signal(scope: Scope) -> String {
	format!("s_{}", scope.as_str().replace(':', "_"))
}

/// `2026-11-17 20:03 UTC`: no locale, no JS, same everywhere.
pub(super) fn when(t: OffsetDateTime) -> String {
	let t = t.to_offset(time::UtcOffset::UTC);
	format!(
		"{}-{:02}-{:02} {:02}:{:02} UTC",
		t.date().year(),
		t.month() as u8,
		t.day(),
		t.hour(),
		t.minute(),
	)
}

pub(super) fn expires_cell(token: &ApiToken) -> Markup {
	let now = OffsetDateTime::now_utc();
	html! {
		@match token.expires_at {
			None => { "Never" }
			Some(at) if at <= now => {
				(badge(Tone::Warning, "Expired"))
			}
			Some(at) => {
				span title=(when(at)) { (days_left((at - now).whole_hours())) }
			}
		}
	}
}

/// How far off an expiry is, counting a started day as a whole one.
fn days_left(hours: i64) -> String {
	match (hours + 23) / 24 {
		0 | 1 => "within a day".to_owned(),
		days => format!("in {days} days"),
	}
}

/// When a token last signed a request, as a time ago with the exact time behind it.
pub(super) fn last_used(token: &ApiToken) -> Markup {
	html! {
		@if let Some(at) = token.last_used_at {
			(relative_time(at, OffsetDateTime::now_utc()))
		} @else {
			"Never"
		}
	}
}

fn expired(token: &ApiToken) -> bool {
	token
		.expires_at
		.is_some_and(|at| at <= OffsetDateTime::now_utc())
}

/// The tokens card: head with the count, then the rows. Patched whole after a create or a
/// revoke, so the count follows.
fn token_list(tokens: &[ApiToken], project_names: &BTreeMap<i64, String>) -> Markup {
	html! {
		div id="token-list" {
			(card(&html! {
				div class="ui-card-h" {
					div {
						h2 class="ui-card-title" { "Your tokens" span class="ui-count" { (tokens.len()) } }
						p class="ui-card-sub" {
							"Yours. Send one as "
							code class="ui-mono" { "Authorization: Bearer pk_…" }
							". See docs/api.md."
						}
					}
				}
				(token_rows(tokens, project_names))
			}))
		}
	}
}

fn token_rows(tokens: &[ApiToken], project_names: &BTreeMap<i64, String>) -> Markup {
	html! {
		div {
			@if tokens.is_empty() {
				div class="ui-card-b" {
					(empty_state(
						"terminal",
						"No API tokens yet.",
						Some("Make one with New token to call the API from a script or a CI job."),
						None,
					))
				}
			} @else {
				table class="ui-table" {
					caption class="ui-visually-hidden" { "Your API tokens" }
					thead {
						tr {
							th scope="col" { "Name" }
							th scope="col" { "Token" }
							th scope="col" { "Scopes" }
							th scope="col" { "Projects" }
							th scope="col" { "Expires" }
							th scope="col" { "Last used" }
							th scope="col" { span class="ui-visually-hidden" { "Actions" } }
						}
					}
					tbody {
						@for t in tokens {
							@let open = revoke_open(t);
							tr {
								th scope="row" { (t.name) }
								td data-label="Token" class="ui-mono" { (podkit_core::auth::tokens::PREFIX) (t.prefix) "_…" }
								td data-label="Scopes" {
									div class="ui-token-scopes" {
										@for scope in &t.scopes {
											@if *scope == Scope::Root {
												span class="ui-tag ui-tag-warning" { (scope.as_str()) }
											} @else {
												span class="ui-tag ui-tag-neutral" { (scope.as_str()) }
											}
										}
									}
									@if let Some(ceiling) = &t.ceiling {
										p class="ui-hint" { (ceiling_words(ceiling)) }
									}
								}
								td data-label="Projects" {
									@if t.project_ids.is_empty() {
										"All projects"
									} @else {
										@for (i, p) in t.project_ids.iter().enumerate() {
											@if i > 0 { ", " }
											@if let Some(name) = project_names.get(&p.0) { (name) } @else { "Project " (p.0) }
										}
									}
								}
								td data-label="Expires" { (expires_cell(t)) }
								td data-label="Last used" { (last_used(t)) }
								td class="ui-table-act" {
									button type="button" class=(BUTTON_DANGER)
										aria-label={ "Revoke " (t.name) } command="show-modal" commandfor="revoke-token-dialog"
										aria-haspopup="dialog" "data-on:click"=(open) {
										@if expired(t) { "Delete" } @else { "Revoke" }
									}
								}
							}
						}
					}
				}
			}
		}
	}
}

/// What the button that revokes `t` runs: it fills the signals of [`revoke_dialog`], which
/// says which token it is about, and opens it.
pub fn revoke_open(t: &ApiToken) -> String {
	format!(
		"$_rev_id = {}; $_rev_name = {}; $_rev_error = ''; el.commandForElement || document.getElementById('revoke-token-dialog').showModal()",
		js_string(&t.id.0.to_string()),
		js_string(&t.name)
	)
}

/// The confirmation of a revoke. With `reload` the page is loaded again afterwards; without
/// it the tokens page's own list is patched.
pub fn revoke_dialog(team: TeamId, reload: bool) -> Markup {
	let action = format!(
		"@post({} + $_rev_id + '/revoke{}')",
		js_string(&format!("{}/", base(team))),
		if reload { "?reload=1" } else { "" }
	);
	dialog(
		"revoke-token-dialog",
		"Revoke this token?",
		Some("Anything that uses it stops working at once. This cannot be undone."),
		&html! {
			div class="flex flex-col gap-3" {
				p { "Revoke " strong class="break-all" "data-text"="$_rev_name" {} "?" }
				p class="text-sm text-destructive" role="alert" "data-show"="$_rev_error" "data-text"="$_rev_error" style="display: none" {}
			}
		},
		&html! {
			form method="dialog" {
				button class=(button_class(Variant::Outline, Size::Md)) autofocus { "Keep it" }
			}
			button type="button" class=(button_class(Variant::Destructive, Size::Md)) "data-on:click"=(action)
				"data-indicator:_revoking" "data-attr:disabled"="$_revoking" { "Revoke token" }
		},
	)
}

/// A sandbox ceiling in a line.
fn ceiling_words(ceiling: &Ceiling) -> String {
	let mut parts = Vec::new();
	if let Some(network) = ceiling.network {
		parts.push(format!("network up to {}", network.as_str()));
	}
	parts.push(
		if ceiling.edit_allow_list {
			"chooses allowed hosts"
		} else {
			"no allowed hosts of its own"
		}
		.to_owned(),
	);
	if !ceiling.runtimes.is_empty() {
		parts.push(ceiling.runtimes.join(" or "));
	}
	if let Some(n) = ceiling.max_sandboxes {
		parts.push(format!("{n} at once"));
	}
	if let Some(cpu) = ceiling.cpu {
		parts.push(format!("{cpu} vCPU"));
	}
	if let Some(mb) = ceiling.memory_mb {
		parts.push(format!("{mb} MB"));
	}
	if let Some(seconds) = ceiling.lifetime_s {
		parts.push(format!("{} min", seconds / 60));
	}
	format!("Sandboxes: {}", parts.join(" \u{b7} "))
}

/// The limits of a `sandbox` token, shown once that scope is ticked.
fn ceiling_fieldset() -> Markup {
	let number = |signal: &str, label: &str, step: &str| {
		html! {
			label class=(LABEL) {
				(label)
				input class=(INPUT) type="number" min="0" step=(step) inputmode="decimal" autocomplete="off" "data-bind"=(signal);
			}
		}
	};
	html! {
		fieldset class="ui-token-fieldset" data-show="$s_sandbox" style="display: none" {
			legend { "Sandbox limits" }
			div class="ui-check" {
				input id="tok-c-on" type="checkbox" class=(CHECKBOX) "data-bind"="c_on";
				label for="tok-c-on" class="cursor-pointer" { "Limit what its sandboxes can be. Set once, now." }
			}
			div class="flex flex-col gap-3" data-show="$c_on" style="display: none" {
				div class="ui-pair" {
					label class=(LABEL) {
						"Widest network"
						select class=(SELECT) "data-bind"="c_network" {
							button type="button" { selectedcontent {} }
							option value="none" { "No network" }
							option value="allowlist" { "Listed hosts only" }
							option value="open" { "Open" }
						}
					}
					(number("c_max", "Most sandboxes at once", "1"))
				}
				div class="ui-pair" {
					(number("c_cpu", "CPU cores each", "0.1"))
					(number("c_memory", "Memory each, MB", "1"))
				}
				(number("c_minutes", "Longest lifetime, minutes", "1"))
				div class="ui-check" {
					input id="tok-c-edit" type="checkbox" class=(CHECKBOX) "data-bind"="c_edit";
					label for="tok-c-edit" class="cursor-pointer" { "May choose which hosts an allow list holds" }
				}
				@for class in RUNTIMES {
					@let id = format!("tok-c-{class}");
					div class="ui-check" {
						input id=(id) type="checkbox" class=(CHECKBOX) "data-bind"=(format!("c_{class}"));
						label for=(id) class="cursor-pointer" { "Runtime class " code { (class) } " (none ticked: any)" }
					}
				}
			}
		}
	}
}

fn scopes_fieldset() -> Markup {
	html! {
		fieldset class="ui-token-fieldset" {
			legend { "Scopes" }
			@for scope in Scope::ALL {
				@let signal = scope_signal(scope);
				@let id = format!("tok-{signal}");
				div class="ui-token-scope-row" {
					input id=(id) type="checkbox" class=(CHECKBOX) "data-bind"=(signal) checked[scope == Scope::Read]
						aria-describedby={ (id) "-hint" };
					label for=(id) class="ui-token-scope" {
						span class="ui-check-title ui-mono" { (scope.as_str()) }
						small id={ (id) "-hint" } { (blurb(scope)) }
					}
				}
			}
		}
	}
}

fn projects_fieldset(list: &[projects::Project]) -> Markup {
	html! {
		fieldset class="ui-token-fieldset" {
			legend { "Projects" }
			p class="ui-hint" {
				@if list.is_empty() {
					"The token can reach every project of this team."
				} @else {
					"Leave all unchecked for every project of this team, or pick the ones the token may reach. Other projects answer as if they did not exist."
				}
			}
			@for p in list {
				@let id = format!("tok-p{}", p.id.0);
				div class="ui-check" {
					input id=(id) type="checkbox" class=(CHECKBOX) "data-bind"=(format!("p{}", p.id.0));
					label for=(id) class="cursor-pointer" { (p.name) }
				}
			}
		}
	}
}

async fn load(
	s: &AppState,
	ctx: &TeamCtx,
) -> Result<(Vec<ApiToken>, Vec<projects::Project>), ServerError> {
	let tokens = service::list(&s.db, ctx.user.id, ctx.team.id).await?;
	let projects = if ctx.perms.can(Action::Read, Resource::Project) {
		projects::service::list(&s.db, ctx.user.id, ctx.team.id)
			.await?
			.into_iter()
			.map(|p| p.project)
			.collect()
	} else {
		Vec::new()
	};
	Ok((tokens, projects))
}

fn names(projects: &[projects::Project]) -> BTreeMap<i64, String> {
	projects.iter().map(|p| (p.id.0, p.name.clone())).collect()
}

/// The starting value of every signal on the page.
fn signals(projects: &[projects::Project]) -> Value {
	let mut s = json!({
		"name": "", "expires": "90",
		"_rev_id": "", "_rev_name": "", "_rev_error": "", "_error": "",
	});
	for scope in Scope::ALL {
		s[scope_signal(scope)] = Value::Bool(scope == Scope::Read);
	}
	for p in projects {
		s[format!("p{}", p.id.0)] = Value::Bool(false);
	}
	for flag in ["c_on", "c_edit", "c_crun", "c_runc", "c_runsc"] {
		s[flag] = Value::Bool(false);
	}
	s["c_network"] = json!("allowlist");
	for field in ["c_max", "c_cpu", "c_memory", "c_minutes"] {
		s[field] = json!("");
	}
	s
}

fn create_dialog(team: TeamId, list: &[projects::Project]) -> Markup {
	let post = format!("evt.preventDefault(); @post({})", js_string(&base(team)));
	dialog(
		CREATE_DIALOG,
		"Create a token",
		Some("It acts as you, limited to what you tick. The secret is shown once, right after."),
		&html! {
			form id="create-token" class="flex flex-col gap-5" "data-on:submit"=(post) {
				div class="ui-pair" {
					label class=(LABEL) {
						"Name"
						input class=(INPUT) type="text" required maxlength="60" autocomplete="off" placeholder="CI deploy" "data-bind:name";
					}
					label class=(LABEL) {
						"Expires"
						select class=(SELECT) "data-bind:expires" {
							button { selectedcontent {} }
							option value="30" { "In 30 days" }
							option value="90" selected { "In 90 days" }
							option value="365" { "In a year" }
							option value="" { "Never" }
						}
					}
				}
				(scopes_fieldset())
				(ceiling_fieldset())
				(projects_fieldset(list))
				(form_error())
			}
		},
		&html! {
			(dialog_cancel(&button_class(Variant::Outline, Size::Md), &html! { "Cancel" }))
			button type="submit" form="create-token" class=(BUTTON) "data-indicator:_busy" "data-attr:disabled"="$_busy" {
				"Create token"
			}
		},
	)
}

/// The one-time reveal, patched over the empty `#token-created` after a create.
fn created_panel(name: &str, secret: &str) -> Markup {
	html! {
		div id="token-created" class="ui-slot ui-slot-new" role="status" {
			(card(&html! {
				(card_heading("Token created", None))
				(card_content(&html! {
					(banner(BannerKind::Warning, None, "Copy it now. You won't see it again: podkit keeps a hash, not the token.", None))
					p class="text-sm" { "Token " strong { (name) } }
					(copy_field("token-secret", "API token", secret))
				}))
			}))
		}
	}
}

fn created_slot() -> Markup {
	html! { div id="token-created" class="ui-slot" {} }
}

async fn page(State(s): State<AppState>, ctx: TeamCtx) -> Result<Markup, Response> {
	let (tokens, list) = load(&s, &ctx).await.map_err(|e| error::page(&ctx, &e))?;
	let body = html! {
		div class="ui-settings-tokens" "data-signals"=(signals(&list).to_string()) "data-on:close__capture"="$_error = ''" {
			(token_list(&tokens, &names(&list)))
			(created_slot())
			(create_dialog(ctx.team.id, &list))
			(revoke_dialog(ctx.team.id, false))
		}
	};
	let new = dialog_open_button(
		CREATE_DIALOG,
		BUTTON,
		&html! { (icon("key-round")) "New token" },
	);
	let (title, lede) = head(&ctx);
	Ok(app_page(
		&ctx,
		"API tokens",
		&settings_crumbs(&ctx, "API tokens"),
		&settings_body_with(title, &lede, Some(&new), &body),
	))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CreateSignals {
	name: String,
	expires: String,
	/// `s_<scope>` and `p<project id>` booleans.
	#[serde(flatten)]
	rest: BTreeMap<String, Value>,
}

impl CreateSignals {
	fn ticked(&self, key: &str) -> bool {
		self.rest.get(key) == Some(&Value::Bool(true))
	}

	/// A number field: empty means no limit. The browser sends it as a number or as text.
	fn number<T: std::str::FromStr>(&self, key: &str) -> Result<Option<T>, ServerError> {
		let text = match self.rest.get(key) {
			Some(Value::Number(n)) => n.to_string(),
			Some(Value::String(s)) => s.trim().to_owned(),
			_ => String::new(),
		};
		if text.is_empty() {
			return Ok(None);
		}
		text.parse()
			.map(Some)
			.map_err(|_| ServerError::Validation("A sandbox limit is a number.".to_owned()))
	}

	fn ceiling(&self) -> Result<Option<Ceiling>, ServerError> {
		if !self.ticked("s_sandbox") || !self.ticked("c_on") {
			return Ok(None);
		}
		let network = match self.rest.get("c_network") {
			Some(Value::String(s)) => SandboxNetwork::parse(s),
			_ => None,
		};
		Ok(Some(Ceiling {
			runtimes: RUNTIMES
				.into_iter()
				.filter(|c| self.ticked(&format!("c_{c}")))
				.map(str::to_owned)
				.collect(),
			network,
			edit_allow_list: self.ticked("c_edit"),
			max_sandboxes: self.number("c_max")?,
			cpu: self.number("c_cpu")?,
			memory_mb: self.number("c_memory")?,
			lifetime_s: self
				.number::<i32>("c_minutes")?
				.map(|m| m.saturating_mul(60)),
		}))
	}

	fn input(&self) -> Result<CreateInput, ServerError> {
		let days = match self.expires.trim() {
			"" => None,
			raw => Some(
				raw.parse::<u32>()
					.map_err(|_| ServerError::Validation("Pick an expiry.".to_owned()))?,
			),
		};
		let project_ids = self
			.rest
			.keys()
			.filter(|k| self.ticked(k))
			.filter_map(|k| k.strip_prefix('p')?.parse::<i64>().ok())
			.map(ProjectId)
			.collect();
		Ok(CreateInput {
			name: self.name.trim().to_owned(),
			scopes: Scope::ALL
				.into_iter()
				.filter(|s| self.ticked(&scope_signal(*s)))
				.collect(),
			project_ids,
			ceiling: self.ceiling()?,
			expires_at: expiry(days)?,
		})
	}
}

async fn create(
	State(s): State<AppState>,
	ctx: TeamCtx,
	ReadSignals(sig): ReadSignals<CreateSignals>,
) -> Response {
	let result = async {
		let made = service::create(&s.db, ctx.user.id, ctx.team.id, sig.input()?).await?;
		let (tokens, list) = load(&s, &ctx).await?;
		Ok::<_, ServerError>((made, tokens, list))
	}
	.await;
	match result {
		Ok((made, tokens, list)) => {
			let mut reset = signals(&list);
			reset["name"] = Value::String(String::new());
			sse::patch(&created_panel(&made.token.name, &made.secret))
				.and(sse::patch(&token_list(&tokens, &names(&list))))
				// Back to the form as rendered (and out of the "touched" state that paints an
				// empty name red), then the signals to match.
				.and(sse::script(&format!(
					"document.getElementById('create-token').reset(); document.getElementById('{CREATE_DIALOG}').close(); document.getElementById('token-created').scrollIntoView({{block: 'nearest'}})",
				)))
				.and(sse::signals(&reset))
				.into_response()
		}
		Err(e) => error::action(&e),
	}
}

#[derive(Debug, Deserialize)]
struct RevokeQuery {
	reload: Option<u8>,
}

async fn revoke(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, token)): Path<(TeamId, ApiTokenId)>,
	Query(q): Query<RevokeQuery>,
) -> Response {
	let result = async {
		service::revoke(&s.db, ctx.user.id, ctx.team.id, token).await?;
		if q.reload.is_some() {
			return Ok(None);
		}
		load(&s, &ctx).await.map(Some)
	}
	.await;
	match result {
		Ok(None) => sse::reload().into_response(),
		Ok(Some((tokens, list))) => sse::patch(&token_list(&tokens, &names(&list)))
			.and(sse::script(
				"document.getElementById('revoke-token-dialog')?.close()",
			))
			.into_response(),
		Err(e) => sse::signals(&json!({ "_rev_error": error::message(&e) })).into_response(),
	}
}

#[cfg(test)]
mod tests {
	use axum::http::StatusCode;
	use serde_json::{Value, json};

	use crate::testing::{
		assert_contains, assert_not_contains, get_html, page_main, post_signals, ui_login,
		ui_session,
	};
	use crate::tests::{PgPool, app, call, count, db_test, registries_ui};

	fn page(team: i64) -> String {
		format!("/teams/{team}/settings/api-tokens")
	}

	/// The `pk_…` string in a create response.
	fn secret_in(body: &str) -> String {
		let start = body.find("pk_").expect("a token in the response");
		body[start..]
			.chars()
			.take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
			.collect()
	}

	fn form(name: &str) -> Value {
		json!({
			"name": name, "expires": "30", "s_read": true, "s_write": false, "s_root": false,
		})
	}

	#[db_test(migrator = "podkit_core::db::MIGRATOR")]
	async fn creating_shows_the_secret_once_and_stores_only_a_hash(db: PgPool) {
		let app = app(db.clone()).await;
		let (alice, team) = ui_session(&app, "alice").await;

		let (s, _, body) = get_html(&app, &page(team), Some(&alice)).await;
		assert_eq!(s, StatusCode::OK);
		let main = page_main(&body);
		assert_contains(main, "No API tokens yet.");
		assert_contains(main, "read:sensitive");
		assert_eq!(main.matches("<h1").count(), 1);

		let (s, _, body) = post_signals(&app, &page(team), Some(&alice), &form("CI")).await;
		assert_eq!(s, StatusCode::OK);
		let secret = secret_in(&body);
		assert!(secret.len() > 60, "{secret}");
		assert_contains(&body, "token-created");

		// Never again: not on the page, not in the database.
		let (_, _, body) = get_html(&app, &page(team), Some(&alice)).await;
		assert_not_contains(&body, &secret);
		assert_contains(page_main(&body), "CI");
		let hash = registries_ui::token_hash(&db).await;
		assert!(!String::from_utf8_lossy(&hash).contains(&secret));
		assert_ne!(hash, secret.as_bytes());

		// And it works as a bearer token on the API.
		let (s, _) = call(&app, "GET", "/api/v1/teams", Some(&secret), None).await;
		assert_eq!(s, StatusCode::OK);
		// It is not a login for the web UI.
		let (s, _, _) = crate::testing::send(
			&app,
			"GET",
			&page(team),
			Some(&format!("session={secret}")),
			None,
			None,
		)
		.await;
		assert_ne!(s, StatusCode::OK);
	}

	#[db_test(migrator = "podkit_core::db::MIGRATOR")]
	async fn names_are_escaped_and_bad_forms_are_refused(db: PgPool) {
		let app = app(db.clone()).await;
		let (alice, team) = ui_session(&app, "alice").await;

		let (s, _, body) =
			post_signals(&app, &page(team), Some(&alice), &form("<script>x</script>")).await;
		assert_eq!(s, StatusCode::OK);
		assert_not_contains(&body, "<script>x");
		let (_, _, body) = get_html(&app, &page(team), Some(&alice)).await;
		assert_not_contains(page_main(&body), "<script>x");
		assert_contains(page_main(&body), "&lt;script&gt;");

		// No scope ticked, or an unknown project: nothing is made.
		let none = json!({ "name": "empty", "expires": "30" });
		let (_, _, body) = post_signals(&app, &page(team), Some(&alice), &none).await;
		assert_contains(&body, "_error");
		let foreign = json!({ "name": "x", "expires": "30", "s_read": true, "p999999": true });
		let (_, _, body) = post_signals(&app, &page(team), Some(&alice), &foreign).await;
		assert_contains(&body, "_error");
		assert_eq!(count(&db, "api_tokens").await, 1);
	}

	#[db_test(migrator = "podkit_core::db::MIGRATOR")]
	async fn revoking_takes_effect_at_once_and_only_for_the_owner(db: PgPool) {
		let app = app(db.clone()).await;
		let (alice, team) = ui_session(&app, "alice").await;
		let (_, _, body) = post_signals(&app, &page(team), Some(&alice), &form("CI")).await;
		let secret = secret_in(&body);
		let id = registries_ui::token_id(&db).await;

		// Another account, even a member of nothing, cannot revoke it.
		let creds = json!({ "name": "mallory", "email": "mallory@example.com", "password": "correct horse battery" });
		call(&app, "POST", "/api/v1/auth/register", None, Some(creds)).await;
		let mallory = ui_login(&app, "mallory").await;
		let url = format!("{}/{id}/revoke", page(team));
		let (_, _, _) = post_signals(&app, &url, Some(&mallory), &json!({})).await;
		assert_eq!(count(&db, "api_tokens").await, 1);
		let (s, _) = call(&app, "GET", "/api/v1/teams", Some(&secret), None).await;
		assert_eq!(s, StatusCode::OK);

		let (s, _, _) = post_signals(&app, &url, Some(&alice), &json!({})).await;
		assert_eq!(s, StatusCode::OK);
		assert_eq!(count(&db, "api_tokens").await, 0);
		let (s, _) = call(&app, "GET", "/api/v1/teams", Some(&secret), None).await;
		assert_eq!(s, StatusCode::UNAUTHORIZED);
	}
}
