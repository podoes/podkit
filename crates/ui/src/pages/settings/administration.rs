//! Settings → Administration (instance administrator): the people and teams of this podkit,
//! what each uses, and the actions only the administrator has: suspend, delete, and hand the
//! administrator role to someone else.
//!
//! Every handler asks `podkit_core::admin::service`, which answers 404 to anyone else, so
//! the menu entry and the pages exist only for the administrator. Each destructive action
//! sits behind a dialog that asks for the name to be typed; the handler checks the typed
//! text again, so a forged request does not skip the question. Nothing here shows a secret.

use crate::fmt;
use axum::Router;
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chadcn::{Attributes, Id, Label};
use chadcn_components::button::{Button, Variant};
use chadcn_components::card::Card;
use chadcn_components::choice::Checkbox;
use chadcn_components::dialog::Dialog;
use chadcn_components::field::{Input, PasswordField};
use chadcn_components::key_value::{KeyValue, Layout};
use chadcn_components::search_field::SearchField;
use datastar::axum::ReadSignals;
use maud::{Markup, Render, html};
use serde::Deserialize;
use serde_json::json;

use super::frame::{settings_body, settings_crumbs};
use crate::components::{TabItem, Tone, badge, empty_state, glyph, table};
use crate::error;
use crate::extract::TeamCtx;
use crate::layout::{app_page, form_error};
use crate::sse::{self, js_string};
use podkit_core::admin::service::{self, Listing, Query as Filter, TeamRow, UserRow};
use podkit_core::error::{AppResult, ServerError};
use podkit_core::ids::{TeamId, UserId};
use podkit_core::quotas::QuotaKind;
use podkit_core::state::{AppState, Registration};

const TITLE: &str = "Administration";

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/teams/{team_id}/settings/administration", get(users_page))
		.route(
			"/teams/{team_id}/settings/administration/users/{user_id}",
			get(user_page),
		)
		.route(
			"/teams/{team_id}/settings/administration/users/{user_id}/suspend",
			post(suspend_user),
		)
		.route(
			"/teams/{team_id}/settings/administration/users/{user_id}/unsuspend",
			post(unsuspend_user),
		)
		.route(
			"/teams/{team_id}/settings/administration/users/{user_id}/reset-second-factor",
			post(reset_second_factor),
		)
		.route(
			"/teams/{team_id}/settings/administration/users/{user_id}/delete",
			post(delete_user),
		)
		.route(
			"/teams/{team_id}/settings/administration/users/{user_id}/transfer",
			post(transfer),
		)
		.route(
			"/teams/{team_id}/settings/administration/teams",
			get(teams_page),
		)
		.route(
			"/teams/{team_id}/settings/administration/teams/{target}",
			get(team_page),
		)
		.route(
			"/teams/{team_id}/settings/administration/teams/{target}/suspend",
			post(suspend_team),
		)
		.route(
			"/teams/{team_id}/settings/administration/teams/{target}/unsuspend",
			post(unsuspend_team),
		)
		.route(
			"/teams/{team_id}/settings/administration/teams/{target}/delete",
			post(delete_team),
		)
}

fn base(team: TeamId) -> String {
	format!("/teams/{team}/settings/administration")
}

#[derive(Debug, Default, Deserialize)]
struct ListQuery {
	q: Option<String>,
	offset: Option<i64>,
}

impl ListQuery {
	fn filter(&self) -> Filter {
		Filter {
			search: self.q.clone(),
			limit: None,
			offset: self.offset,
		}
	}
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Signals {
	confirm: String,
	stop: bool,
	password: String,
	code: String,
}

/// The text the person typed must be the name the dialog asked for.
fn confirmed(typed: &str, expected: &str) -> AppResult<()> {
	if typed.trim() == expected {
		Ok(())
	} else {
		Err(ServerError::Validation(format!(
			"Type {expected} to confirm."
		)))
	}
}

fn tabs(ctx: &TeamCtx, current: &str) -> Markup {
	let users = base(ctx.team.id);
	let teams = format!("{users}/teams");
	crate::components::tabs(
		"Administration",
		&[
			TabItem {
				label: "Users",
				href: &users,
				current: current == "users",
			},
			TabItem {
				label: "Teams",
				href: &teams,
				current: current == "teams",
			},
		],
	)
}

/// The resident memory of this process, which is the control plane. `None` where `/proc` is not.
fn resident_memory() -> Option<String> {
	let status = std::fs::read_to_string("/proc/self/status").ok()?;
	let kib: u64 = status
		.lines()
		.find_map(|l| l.strip_prefix("VmRSS:"))?
		.trim()
		.strip_suffix(" kB")?
		.parse()
		.ok()?;
	Some(format!("{} MB", kib.div_ceil(1024)))
}

/// Who may sign up, as the design shows it here; the page that explains it is Registration.
fn registration_card(ctx: &TeamCtx, policy: Registration) -> Markup {
	Card::new()
		.title("Registration")
		.action(
			Button::link(
				"Registration settings",
				&format!("/teams/{}/settings/registration", ctx.team.id),
			)
			.render(),
		)
		.body(super::registration::policies(policy))
		.render()
}

fn search_box(action: &str, q: &str) -> Markup {
	html! {
		form method="get" action=(action) class="flex flex-wrap gap-2" role="search" {
			(SearchField::new(Label("Search"), "q")
				.value(q)
				.placeholder("Search by name or email")
				.attr("maxlength", 100))
			(Button::new("Search")
				.submit()
				.icon(glyph("search")))
		}
	}
}

fn pager<T>(href: &str, q: &str, listing: &Listing<T>, filter: &Filter) -> Markup {
	let (limit, offset) = (filter.limit(), filter.offset());
	let link = |to: i64| {
		let encoded: String = url::form_urlencoded::byte_serialize(q.as_bytes()).collect();
		format!("{href}?q={encoded}&offset={to}")
	};
	html! {
		div class="flex items-center gap-3 text-sm" {
			span { (listing.total) @if listing.total == 1 { " result" } @else { " results" } }
			@if offset > 0 {
				a class="ui-link" href=(link((offset - limit).max(0))) { "Previous" }
			}
			@if offset + limit < listing.total {
				a class="ui-link" href=(link(offset + limit)) { "Next" }
			}
		}
	}
}

fn user_status(u: &UserRow) -> Markup {
	if u.suspended_at.is_some() {
		badge(Tone::Danger, "Suspended")
	} else if u.instance_admin {
		badge(Tone::Progress, "Administrator")
	} else {
		badge(Tone::Success, "Active")
	}
}

fn team_status(t: &TeamRow) -> Markup {
	if t.suspended_at.is_some() {
		badge(Tone::Danger, "Suspended")
	} else {
		badge(Tone::Success, "Active")
	}
}

async fn users_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Query(q): Query<ListQuery>,
) -> Result<Markup, Response> {
	let filter = q.filter();
	let listing = service::users(&s.db, ctx.user.id, &filter)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let totals = service::totals(&s.db, ctx.user.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let search = q.q.clone().unwrap_or_default();
	let me = base(ctx.team.id);
	let rows: Vec<Vec<Markup>> = listing
		.items
		.iter()
		.map(|u| {
			vec![
				html! { div class="ui-who" { div { b { (u.name) } small class="break-all" { (u.email) } } } },
				html! { (u.teams) },
				user_status(u),
				if u.two_factor {
					badge(Tone::Neutral, "On")
				} else {
					badge(Tone::Warning, "Off")
				},
				html! { @if let Some(t) = u.last_sign_in_at { (fmt::utc(t)) } @else { "Never" } },
				html! { (fmt::utc(u.created_at)) },
				Button::link("View", &format!("{me}/users/{}", u.id)).render(),
			]
		})
		.collect();
	let body = html! {
		(tabs(&ctx, "users"))
		div class="ui-joined" {
			dl class="ui-stats" {
				div { dt { "Teams" } dd { (totals.teams) } }
				div {
					dt { "Accounts" }
					dd { (totals.users) }
					dd class="ui-stats-sub" { (totals.without_two_factor) " without two-factor" }
				}
				div { dt { "Version" } dd { (env!("CARGO_PKG_VERSION")) } }
				@if let Some(memory) = resident_memory() {
					div { dt { "Control plane" } dd { (memory) } dd class="ui-stats-sub" { "memory in use now" } }
				}
			}
		}
		(Card::new()
			.title("Accounts")
			.description("Everyone with an account on this podkit.")
			.body(html! {
				div class="flex flex-col gap-4" {
					(search_box(&me, &search))
					@if rows.is_empty() {
						(empty_state("users", "Nobody matches", None, None))
					} @else {
						(table("admin-users", "Accounts", &["Account", "Teams", "Status", "Two-factor", "Last sign-in", "Created", ""], &rows))
					}
					(pager(&me, &search, &listing, &filter))
				}
			}))
		(registration_card(&ctx, s.config.registration))
	};
	Ok(page(&ctx, &body))
}

fn page(ctx: &TeamCtx, body: &Markup) -> Markup {
	app_page(
		ctx,
		TITLE,
		&settings_crumbs(ctx, TITLE),
		&settings_body(ctx, body),
	)
}

/// The dialog that asks for `expected` to be typed before `action` runs.
pub(super) fn confirm_dialog(
	id: &str,
	title: &str,
	text: &str,
	expected: &str,
	action_url: &str,
	label: &str,
	extra: &Markup,
) -> Markup {
	let run = format!("@post({})", js_string(action_url));
	let wrong = format!("$confirm.trim() !== {}", js_string(expected));
	let typed = format!("Type {expected} to confirm");
	let typed_id = format!("{id}-confirm");
	Dialog::new(Id::new(id), title)
		.description(text)
		.body(html! {
			div class="flex flex-col gap-3" {
				(extra)
				(Input::new(Label(&typed), "confirm")
					.id(&typed_id)
					.autocomplete("off")
					.flag("data-bind:confirm"))
				(form_error())
			}
		})
		.footer(html! {
			(Button::new("Cancel").closes(Id::new(id)))
			(Button::new(label)
				.variant(Variant::DangerSolid)
				.attr("data-on:click", &run)
				.flag("data-indicator:_busy")
				.attr("data-attr:disabled", format_args!("$_busy || {wrong}")))
		})
		.render()
}

/// A button that opens the dialog `id`, its icon first.
fn open_button<'a>(id: &'a str, label: &'a str, icon_name: &'static str) -> Button<'a> {
	Button::new(label).icon(glyph(icon_name)).opens(Id::new(id))
}

async fn user_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, user)): Path<(TeamId, UserId)>,
) -> Result<Markup, Response> {
	let detail = service::user(&s.db, ctx.user.id, user)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let u = &detail.user;
	let me = base(ctx.team.id);
	let at = format!("{me}/users/{}", u.id);
	let rows: Vec<Vec<Markup>> = detail
		.memberships
		.iter()
		.map(|m| {
			vec![
				html! { a class="ui-link" href={ (me) "/teams/" (m.team_id) } { (m.team_name) } },
				html! { (m.role) },
			]
		})
		.collect();
	let body = html! {
		(tabs(&ctx, "users"))
		div class="flex flex-col gap-6" "data-signals"=(json!({ "confirm": "", "password": "", "code": "", "_error": "", "_busy": false }).to_string()) {
			(Card::new()
				.title(&u.name)
				.description(&u.email)
				.body(html! {
					(KeyValue::new()
						.layout(Layout::Beside)
						.row("Status", html! { (user_status(u)) })
						.row("Created", html! { (fmt::utc(u.created_at)) })
						.row("Last sign-in", html! { @if let Some(t) = u.last_sign_in_at { (fmt::utc(t)) } @else { "Never" } })
						.row("Two-step verification", html! { @if u.two_factor { "On" } @else { "Off" } })
						.maybe_row("Suspended", u.suspended_at.map(|t| html! { (fmt::utc(t)) })))
				}))
			(Card::new()
				.title("Teams")
				.description("Where this person is a member, and as what.")
				.body(html! {
					@if rows.is_empty() {
						p class="text-sm text-muted-foreground" { "Not in any team." }
					} @else {
						(table("admin-user-teams", "Teams of this person", &["Team", "Role"], &rows))
					}
				}))
			@if !u.instance_admin {
				(user_actions(u, &at))
			} @else {
				p class="cn-help" { "This is the administrator. To suspend or delete this account, hand the role to someone else first." }
			}
		}
	};
	let crumbs = [
		("Settings", Some(format!("/teams/{}/settings", ctx.team.id))),
		(TITLE, Some(me)),
		(u.name.as_str(), None),
	];
	Ok(app_page(
		&ctx,
		&u.name,
		&crumbs,
		&settings_body(&ctx, &body),
	))
}

/// What the administrator can do to a person, and the question each action asks first.
fn user_actions(u: &UserRow, at: &str) -> Markup {
	let suspended = u.suspended_at.is_some();
	html! {
		(Card::new()
			.title("Actions")
			.description("Suspending ends their sessions and API tokens at once; their teams keep running.")
			.body(html! {
				div class="flex flex-wrap gap-2" {
					@if suspended {
						(Button::new("Lift suspension")
							.attr("data-on:click", format_args!("@post({})", js_string(&format!("{at}/unsuspend")))))
					} @else {
						(open_button("suspend-user", "Suspend", "lock"))
					}
					@if !suspended {
						(open_button("transfer-admin", "Make administrator", "key-round"))
					}
					@if u.two_factor {
						(open_button("reset-second-factor", "Remove second factors", "key-round"))
					}
					(open_button("delete-user", "Delete", "trash-2").variant(Variant::DangerSolid))
				}
			}))
		(confirm_dialog("suspend-user", "Suspend this person?",
			"They are signed out now and cannot sign in until you lift it. Their teams keep running.",
			&u.email, &format!("{at}/suspend"), "Suspend", &html! {}))
		@if u.two_factor {
			(reset_dialog(&u.email, at))
		}
		(confirm_dialog("delete-user", "Delete this person?",
			"Their account, sessions, API tokens, two-step verification and memberships go. It is refused while they are the only Owner of a team.",
			&u.email, &format!("{at}/delete"), "Delete person", &html! {}))
		@if !suspended {
			(confirm_dialog("transfer-admin", "Make this person the administrator?",
				"You lose the administrator console at once and cannot take it back yourself. Confirm with your own password.",
				&u.email, &format!("{at}/transfer"), "Hand over the role",
				&html! {
					(PasswordField::new(Label("Your password"), "password")
						.id("transfer-password")
						.flag("data-bind:password"))
					(Input::new(Label("Authenticator or recovery code (when you use two-step verification)"), "code")
						.id("transfer-code")
						.autocomplete("one-time-code")
						.flag("data-bind:code"))
				}))
		}
	}
}

fn reset_dialog(email: &str, at: &str) -> Markup {
	confirm_dialog(
		"reset-second-factor",
		"Remove this person's second factors?",
		"Their authenticator app, passkeys and recovery codes go and they are signed out. They then sign in with their password alone, so make sure the request is really theirs.",
		email,
		&format!("{at}/reset-second-factor"),
		"Remove second factors",
		&html! {},
	)
}

async fn run(
	ctx: &TeamCtx,
	back: &str,
	done: impl std::future::Future<Output = AppResult<()>>,
) -> Response {
	let _ = ctx;
	match done.await {
		Ok(()) => sse::redirect(back).into_response(),
		Err(e) => error::action(&e),
	}
}

async fn suspend_user(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, user)): Path<(TeamId, UserId)>,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	let at = format!("{}/users/{user}", base(ctx.team.id));
	run(&ctx, &at, async {
		let email = service::user(&s.db, ctx.user.id, user).await?.user.email;
		confirmed(&sig.confirm, &email)?;
		service::suspend_user(&s.db, ctx.user.id, user)
			.await
			.map(|_| ())
	})
	.await
}

async fn unsuspend_user(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, user)): Path<(TeamId, UserId)>,
) -> Response {
	let at = format!("{}/users/{user}", base(ctx.team.id));
	run(&ctx, &at, async {
		service::unsuspend_user(&s.db, ctx.user.id, user)
			.await
			.map(|_| ())
	})
	.await
}

async fn reset_second_factor(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, user)): Path<(TeamId, UserId)>,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	let at = format!("{}/users/{user}", base(ctx.team.id));
	run(&ctx, &at, async {
		let email = service::user(&s.db, ctx.user.id, user).await?.user.email;
		confirmed(&sig.confirm, &email)?;
		service::reset_second_factors(&s.db, ctx.user.id, user)
			.await
			.map(|_| ())
	})
	.await
}

async fn delete_user(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, user)): Path<(TeamId, UserId)>,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	run(&ctx, &base(ctx.team.id), async {
		let email = service::user(&s.db, ctx.user.id, user).await?.user.email;
		confirmed(&sig.confirm, &email)?;
		service::delete_user(&s.db, ctx.user.id, user).await
	})
	.await
}

async fn transfer(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, user)): Path<(TeamId, UserId)>,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	// The caller is not the administrator any more: Settings is where they land.
	run(&ctx, &format!("/teams/{}/settings", ctx.team.id), async {
		let email = service::user(&s.db, ctx.user.id, user).await?.user.email;
		confirmed(&sig.confirm, &email)?;
		let code = Some(sig.code.as_str()).filter(|c| !c.trim().is_empty());
		service::transfer(
			&s,
			ctx.user.id,
			&service::Transfer {
				to: user,
				password: &sig.password,
				code,
			},
		)
		.await
	})
	.await
}

async fn teams_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Query(q): Query<ListQuery>,
) -> Result<Markup, Response> {
	let filter = q.filter();
	let listing = service::teams(&s.db, ctx.user.id, &filter)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let search = q.q.clone().unwrap_or_default();
	let me = format!("{}/teams", base(ctx.team.id));
	let rows: Vec<Vec<Markup>> = listing
		.items
		.iter()
		.map(|t| {
			vec![
				html! { (t.name) },
				html! { (t.owners.join(", ")) },
				html! { (t.members) },
				html! { (t.servers) },
				html! { (fmt::utc(t.created_at)) },
				usage_summary(t),
				team_status(t),
				Button::link("View", &format!("{me}/{}", t.id)).render(),
			]
		})
		.collect();
	let body = html! {
		(tabs(&ctx, "teams"))
		(Card::new()
			.title("Teams")
			.description("Every team on this podkit and what it reserves against its limits.")
			.body(html! {
				div class="flex flex-col gap-4" {
					(search_box(&me, &search))
					@if rows.is_empty() {
						(empty_state("users", "No team matches", None, None))
					} @else {
						(table("admin-teams", "Teams", &["Name", "Owners", "Members", "Servers", "Created", "Usage", "Status", ""], &rows))
					}
					(pager(&me, &search, &listing, &filter))
				}
			}))
	};
	Ok(page(&ctx, &body))
}

/// "3 applications, 1 database, CPU 1 core of 2 cores", on one line.
fn usage_summary(t: &TeamRow) -> Markup {
	html! {
		@for u in &t.usage {
			span class="whitespace-nowrap" { (u.kind.label()) " " (amount(u.kind, u.used))
				@if let Some(l) = u.limit { " of " (amount(u.kind, l)) } }
			" "
		}
	}
}

fn amount(kind: QuotaKind, value: i64) -> String {
	match kind {
		QuotaKind::CpuMillis
		| QuotaKind::MemoryMb
		| QuotaKind::DiskMb
		| QuotaKind::ModelTokens
		| QuotaKind::BuildMinutes => kind.show(value),
		_ => value.to_string(),
	}
}

async fn team_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, target)): Path<(TeamId, TeamId)>,
) -> Result<Markup, Response> {
	let detail = service::team(&s.db, ctx.user.id, target)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let t = &detail.team;
	let me = base(ctx.team.id);
	let at = format!("{me}/teams/{}", t.id);
	let suspended = t.suspended_at.is_some();
	let members: Vec<Vec<Markup>> = detail
		.members
		.iter()
		.map(|m| {
			vec![
				html! { a class="ui-link" href={ (me) "/users/" (m.user_id) } { (m.name) } },
				html! { span class="break-all" { (m.email) } },
				html! { (m.role) },
			]
		})
		.collect();
	let usage: Vec<Vec<Markup>> = t
		.usage
		.iter()
		.map(|u| {
			vec![
				html! { (u.kind.label()) },
				html! { (amount(u.kind, u.used)) },
				html! { @if let Some(l) = u.limit { (amount(u.kind, l)) } @else { "No limit" } },
			]
		})
		.collect();
	let body = html! {
		(tabs(&ctx, "teams"))
		div class="flex flex-col gap-6" "data-signals"=(json!({ "confirm": "", "stop": false, "_error": "", "_busy": false }).to_string()) {
			(Card::new()
				.title(&t.name)
				.description(&t.slug)
				.body(html! {
					(KeyValue::new()
						.layout(Layout::Beside)
						.row("Status", html! { (team_status(t)) })
						.row("Created", html! { (fmt::utc(t.created_at)) })
						.row("Owners", html! { (t.owners.join(", ")) })
						.row("Servers", html! { (t.servers) })
						.maybe_row("Used by other teams", (!detail.borrowers.is_empty()).then(|| html! {
							(detail.borrowers.iter().map(|b| format!("{} ({})", b.name, b.count)).collect::<Vec<_>>().join(", "))
						}))
						.maybe_row("Suspended", t.suspended_at.map(|at| html! { (fmt::utc(at)) })))
				}))
			(Card::new()
				.title("Usage")
				.description("What the team reserves, against the limits it has.")
				.body(table("admin-team-usage", "Usage of this team", &["", "Used", "Limit"], &usage)))
			(Card::new()
				.title("Members")
				.body(table("admin-team-members", "Members of this team", &["Name", "Email", "Role"], &members)))
			(Card::new()
				.title("Actions")
				.description("A suspended team can be read but not deployed to or changed. Backups keep running.")
				.body(html! {
					div class="flex flex-wrap gap-2" {
						@if suspended {
							(Button::new("Lift suspension")
								.attr("data-on:click", format_args!("@post({})", js_string(&format!("{at}/unsuspend")))))
						}
						(open_button("suspend-team", if suspended { "Suspend and stop everything" } else { "Suspend" }, "lock"))
						(open_button("delete-team", "Delete", "trash-2").variant(Variant::DangerSolid))
					}
				}))
			(confirm_dialog("suspend-team", "Suspend this team?",
				"Deploys, creates, restarts and changes are refused. What runs keeps running unless you stop it here.",
				&t.slug, &format!("{at}/suspend"), "Suspend",
				&html! {
					(Checkbox::new(Label("Also stop every running application, database, model and stack"), "stop")
						.id("suspend-stop")
						.flag("data-bind:stop"))
				}))
			(confirm_dialog("delete-team", "Delete this team?",
				&if detail.blockers.is_empty() {
					"Its members, settings and audit log go.".to_owned()
				} else {
					format!("It cannot be deleted yet. {}", detail.blockers.join(" "))
				},
				&t.slug, &format!("{at}/delete"), "Delete team", &html! {}))
		}
	};
	let crumbs = [
		("Settings", Some(format!("/teams/{}/settings", ctx.team.id))),
		(TITLE, Some(format!("{me}/teams"))),
		(t.name.as_str(), None),
	];
	Ok(app_page(
		&ctx,
		&t.name,
		&crumbs,
		&settings_body(&ctx, &body),
	))
}

async fn suspend_team(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, target)): Path<(TeamId, TeamId)>,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	let at = format!("{}/teams/{target}", base(ctx.team.id));
	run(&ctx, &at, async {
		let slug = service::team(&s.db, ctx.user.id, target).await?.team.slug;
		confirmed(&sig.confirm, &slug)?;
		service::suspend_team(&s, ctx.user.id, target, sig.stop)
			.await
			.map(|_| ())
	})
	.await
}

async fn unsuspend_team(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, target)): Path<(TeamId, TeamId)>,
) -> Response {
	let at = format!("{}/teams/{target}", base(ctx.team.id));
	run(&ctx, &at, async {
		service::unsuspend_team(&s.db, ctx.user.id, target)
			.await
			.map(|_| ())
	})
	.await
}

async fn delete_team(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, target)): Path<(TeamId, TeamId)>,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	// Deleting the team the page is in leaves nothing to come back to.
	let back = if target == ctx.team.id {
		"/".to_owned()
	} else {
		format!("{}/teams", base(ctx.team.id))
	};
	run(&ctx, &back, async {
		let slug = service::team(&s.db, ctx.user.id, target).await?.team.slug;
		confirmed(&sig.confirm, &slug)?;
		service::delete_team(&s, ctx.user.id, target).await
	})
	.await
}
