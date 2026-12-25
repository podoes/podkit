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
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::json;

use super::frame::{settings_body, settings_crumbs};
use crate::components::{
	BUTTON_OUTLINE, INPUT, LABEL, Size, TabItem, Tone, Variant, badge, button_class, card,
	card_content, card_heading, card_section, dialog, dialog_cancel, empty_state, icon, table,
};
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
	card(&html! {
		(card_section("Registration", None, Some(&html! {
			a class=(BUTTON_OUTLINE) href={ "/teams/" (ctx.team.id) "/settings/registration" } { "Registration settings" }
		})))
		(card_content(&super::registration::policies(policy)))
	})
}

fn search_box(action: &str, q: &str) -> Markup {
	html! {
		form method="get" action=(action) class="flex gap-2" role="search" {
			input class=(INPUT) type="search" name="q" value=(q) maxlength="100"
				placeholder="Search by name or email" aria-label="Search";
			button class=(BUTTON_OUTLINE) type="submit" { (icon("search")) span { "Search" } }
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
				html! { a class=(BUTTON_OUTLINE) href={ (me) "/users/" (u.id) } { "View" } },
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
		(card(&html! {
			(card_heading("Accounts", Some("Everyone with an account on this podkit.")))
			(card_content(&html! {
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
	dialog(
		id,
		title,
		Some(text),
		&html! {
			div class="flex flex-col gap-3" {
				(extra)
				label class=(LABEL) {
					"Type " strong class="break-all" { (expected) } " to confirm"
					input class=(INPUT) type="text" autocomplete="off" "data-bind:confirm";
				}
				(form_error())
			}
		},
		&html! {
			(dialog_cancel(&button_class(Variant::Outline, Size::Md), &html! { "Cancel" }))
			button type="button" class=(button_class(Variant::Destructive, Size::Md))
				"data-on:click"=(run) "data-indicator:_busy"
				"data-attr:disabled"=(format!("$_busy || {wrong}")) { (label) }
		},
	)
}

fn open_button(id: &str, class: &str, label: &str, icon_name: &str) -> Markup {
	crate::components::dialog_open_button(id, class, &html! { (icon(icon_name)) span { (label) } })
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
	let suspended = u.suspended_at.is_some();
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
			(card(&html! {
				(card_heading(&u.name, Some(&u.email)))
				(card_content(&html! {
					dl class="grid grid-cols-2 gap-2 text-sm" {
						dt { "Status" } dd { (user_status(u)) }
						dt { "Created" } dd { (fmt::utc(u.created_at)) }
						dt { "Last sign-in" } dd { @if let Some(t) = u.last_sign_in_at { (fmt::utc(t)) } @else { "Never" } }
						dt { "Two-step verification" } dd { @if u.two_factor { "On" } @else { "Off" } }
						@if let Some(t) = u.suspended_at { dt { "Suspended" } dd { (fmt::utc(t)) } }
					}
				}))
			}))
			(card(&html! {
				(card_heading("Teams", Some("Where this person is a member, and as what.")))
				(card_content(&html! {
					@if rows.is_empty() {
						p class="text-sm text-muted-foreground" { "Not in any team." }
					} @else {
						(table("admin-user-teams", "Teams of this person", &["Team", "Role"], &rows))
					}
				}))
			}))
			@if !u.instance_admin {
				(card(&html! {
					(card_heading("Actions", Some("Suspending ends their sessions and API tokens at once; their teams keep running.")))
					(card_content(&html! {
						div class="flex flex-wrap gap-2" {
							@if suspended {
								button type="button" class=(BUTTON_OUTLINE) "data-on:click"=(format!("@post({})", js_string(&format!("{at}/unsuspend")))) { "Lift suspension" }
							} @else {
								(open_button("suspend-user", BUTTON_OUTLINE, "Suspend", "lock"))
							}
							@if !suspended {
								(open_button("transfer-admin", BUTTON_OUTLINE, "Make administrator", "key-round"))
							}
							@if u.two_factor {
								(open_button("reset-second-factor", BUTTON_OUTLINE, "Remove second factors", "key-round"))
							}
							(open_button("delete-user", &button_class(Variant::Destructive, Size::Md), "Delete", "trash-2"))
						}
					}))
				}))
				(confirm_dialog("suspend-user", "Suspend this person?",
					"They are signed out now and cannot sign in until you lift it. Their teams keep running.",
					&u.email, &format!("{at}/suspend"), "Suspend", &html! {}))
				@if u.two_factor {
					(reset_dialog(&u.email, &at))
				}
				(confirm_dialog("delete-user", "Delete this person?",
					"Their account, sessions, API tokens, two-step verification and memberships go. It is refused while they are the only Owner of a team.",
					&u.email, &format!("{at}/delete"), "Delete person", &html! {}))
				@if !suspended {
					(confirm_dialog("transfer-admin", "Make this person the administrator?",
						"You lose the administrator console at once and cannot take it back yourself. Confirm with your own password.",
						&u.email, &format!("{at}/transfer"), "Hand over the role",
						&html! {
							label class=(LABEL) { "Your password"
								input class=(INPUT) type="password" autocomplete="current-password" "data-bind:password"; }
							label class=(LABEL) { "Authenticator or recovery code (when you use two-step verification)"
								input class=(INPUT) type="text" autocomplete="one-time-code" "data-bind:code"; }
						}))
				}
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
				html! { a class=(BUTTON_OUTLINE) href={ (me) "/" (t.id) } { "View" } },
			]
		})
		.collect();
	let body = html! {
		(tabs(&ctx, "teams"))
		(card(&html! {
			(card_heading("Teams", Some("Every team on this podkit and what it reserves against its limits.")))
			(card_content(&html! {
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
			(card(&html! {
				(card_heading(&t.name, Some(&t.slug)))
				(card_content(&html! {
					dl class="grid grid-cols-2 gap-2 text-sm" {
						dt { "Status" } dd { (team_status(t)) }
						dt { "Created" } dd { (fmt::utc(t.created_at)) }
						dt { "Owners" } dd { (t.owners.join(", ")) }
						dt { "Servers" } dd { (t.servers) }
						@if !detail.borrowers.is_empty() {
							dt { "Used by other teams" }
							dd { (detail.borrowers.iter().map(|b| format!("{} ({})", b.name, b.count)).collect::<Vec<_>>().join(", ")) }
						}
						@if let Some(at) = t.suspended_at { dt { "Suspended" } dd { (fmt::utc(at)) } }
					}
				}))
			}))
			(card(&html! {
				(card_heading("Usage", Some("What the team reserves, against the limits it has.")))
				(card_content(&table("admin-team-usage", "Usage of this team", &["", "Used", "Limit"], &usage)))
			}))
			(card(&html! {
				(card_heading("Members", None))
				(card_content(&table("admin-team-members", "Members of this team", &["Name", "Email", "Role"], &members)))
			}))
			(card(&html! {
				(card_heading("Actions", Some("A suspended team can be read but not deployed to or changed. Backups keep running.")))
				(card_content(&html! {
					div class="flex flex-wrap gap-2" {
						@if suspended {
							button type="button" class=(BUTTON_OUTLINE) "data-on:click"=(format!("@post({})", js_string(&format!("{at}/unsuspend")))) { "Lift suspension" }
						}
						(open_button("suspend-team", BUTTON_OUTLINE, if suspended { "Suspend and stop everything" } else { "Suspend" }, "lock"))
						(open_button("delete-team", &button_class(Variant::Destructive, Size::Md), "Delete", "trash-2"))
					}
				}))
			}))
			(confirm_dialog("suspend-team", "Suspend this team?",
				"Deploys, creates, restarts and changes are refused. What runs keeps running unless you stop it here.",
				&t.slug, &format!("{at}/suspend"), "Suspend",
				&html! {
					label class="flex items-center gap-2 text-sm" {
						input type="checkbox" "data-bind:stop";
						"Also stop every running application, database, model and stack"
					}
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
