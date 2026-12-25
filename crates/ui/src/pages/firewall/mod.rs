//! A server's Firewall tab: whether the root helper is there, the rules as one table (what is
//! always open, the explicit allows, the drop of the rest), the preview of a change as a diff
//! and the apply with its confirm window. `/infrastructure/firewall` shows the same table,
//! read only, for one server of the team at a time.
//!
//! Every action calls `firewall::service`, which authorizes, scopes and audits; nothing here
//! reads the database or decides who may do what. What the page prints from the helper or from
//! the team's input goes through maud's escaping.

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use podkit_firewall::protocol::PreviewInfo;
use serde::Deserialize;
use serde_json::json;

use super::infrastructure::{self, Tab};
use super::servers::{ServerTab, header as server_header};
use crate::components::{
	BUTTON_DANGER, BUTTON_OUTLINE, BannerKind, INPUT, LABEL, SELECT, Size, TEXTAREA, Tone, Variant,
	badge, banner, button_class, dialog, dialog_cancel, dialog_open_button, empty_state, icon,
	later_notice, link_button, save_bar, save_bar_saved, table,
};
use crate::extract::TeamCtx;
use crate::layout::{app_page, form_error};
use crate::sse::{self, js_string};
use crate::{error, pages::servers as server_pages};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::firewall::RuleInput;
use podkit_core::firewall::service::{self, CONFIRM_SECS, Helper, View};
use podkit_core::ids::{FirewallRuleId, ServerId, TeamId};
use podkit_core::servers::service as servers;
use podkit_core::state::AppState;

const OFF_DIALOG: &str = "firewall-off";
const APPLY_DIALOG: &str = "firewall-apply";
const INSTALL_DIALOG: &str = "firewall-install";
const PREVIEW_ID: &str = "firewall-preview";
const BODY_ID: &str = "firewall-body";

pub fn router() -> Router<AppState> {
	const S: &str = "/teams/{team_id}/servers/{server_id}/firewall";
	Router::new()
		.route("/teams/{team_id}/infrastructure/firewall", get(team_page))
		.route(S, get(page))
		.route(&format!("{S}/allow"), post(add))
		.route(&format!("{S}/allow/{{rule_id}}/delete"), post(remove))
		.route(&format!("{S}/ssh"), post(save_ssh))
		.route(&format!("{S}/preview"), post(preview))
		.route(&format!("{S}/apply"), post(apply))
		.route(&format!("{S}/off"), post(turn_off))
		.route(&format!("{S}/install"), post(install))
}

fn base_url(team: TeamId, server: ServerId) -> String {
	format!("/teams/{team}/servers/{server}/firewall")
}

fn post_to(url: &str) -> String {
	format!("@post({})", js_string(url))
}

/// The status line: is the helper there, is the firewall on, is a change waiting.
fn status(view: &View) -> Markup {
	match &view.helper {
		Helper::NotInstalled => html! {
			(badge(Tone::Neutral, "Helper not installed"))
		},
		Helper::Unreachable(_) => html! {
			(badge(Tone::Warning, "Helper not answering"))
		},
		Helper::Ready(s) if s.pending.is_some() => html! {
			(badge(Tone::Progress, "Waiting for confirmation"))
		},
		Helper::Ready(s) if s.enabled => html! { (badge(Tone::Success, "On")) },
		Helper::Ready(_) => html! { (badge(Tone::Neutral, "Off")) },
	}
}

/// The reason a helper gave, as a sentence of its own: the banner puts it after a full stop.
fn sentence(why: &str) -> String {
	if why.is_empty() {
		return String::new();
	}
	let mut chars = why.chars();
	let mut out: String = chars
		.next()
		.map(|c| c.to_uppercase().collect())
		.unwrap_or_default();
	out.push_str(chars.as_str());
	if !out.ends_with(['.', '!', '?']) {
		out.push('.');
	}
	out
}

/// Whether this viewer may change the machine's firewall: their role, and whose machine it is.
fn may_change(ctx: &TeamCtx, view: &View) -> bool {
	view.read_only.is_none() && ctx.perms.can(Action::Update, Resource::Server)
}

fn banners(view: &View, can_update: bool) -> Markup {
	html! {
		@if let Some(why) = view.read_only {
			(banner(BannerKind::Info, Some("You can only read this firewall."), why, None))
		}
		(helper_banner(view, can_update))
	}
}

fn helper_banner(view: &View, can_update: bool) -> Markup {
	match &view.helper {
		Helper::Ready(_) => html! {},
		Helper::Unreachable(why) => banner(
			BannerKind::Warning,
			Some("podkit cannot talk to the firewall helper."),
			&sentence(why),
			None,
		),
		Helper::NotInstalled => {
			let action = (can_update && !view.server.is_local).then(|| {
				html! {
					(dialog_open_button(INSTALL_DIALOG, &button_class(Variant::Default, Size::Md), &html! { "Install the helper" }))
				}
			});
			let text = if view.server.is_local {
				"The server firewall needs a small program that runs as root. On the podkit host you install it yourself: see docs/firewall.md."
			} else {
				"The server firewall needs a small program that runs as root. Nothing is blocked until you apply rules."
			};
			banner(
				BannerKind::Info,
				Some("The firewall helper is not installed on this server."),
				text,
				action.as_ref(),
			)
		}
	}
}

fn rule_row(
	port: &str,
	source: &Markup,
	target: &str,
	allow: bool,
	from: &str,
	remove: Markup,
) -> Vec<Markup> {
	vec![
		html! { span class="ui-mono" { (port) } },
		source.clone(),
		html! { (target) },
		html! {
			@if allow { (badge(Tone::Neutral, "Allow")) } @else { (badge(Tone::Danger, "Deny")) }
		},
		html! { (from) },
		remove,
	]
}

/// The whole ruleset as one table: what is always open, the team's explicit allows and the
/// drop of everything else. `remove` puts a remove button on the team's own rules.
fn rules_table(base: &str, view: &View, remove: bool) -> Markup {
	let anywhere = html! { "Anywhere" };
	let ssh = &view.settings.ssh_sources;
	let ssh_source = if ssh.is_empty() {
		anywhere.clone()
	} else {
		html! { span class="ui-mono" { (ssh.join(", ")) } }
	};
	let ssh_port = format!("{}/tcp", view.server.ssh_port);
	let mut rows = vec![
		rule_row("443/tcp", &anywhere, "ingress", true, "podkit", html! {}),
		rule_row("80/tcp", &anywhere, "ingress", true, "podkit", html! {}),
		rule_row(
			&ssh_port,
			&ssh_source,
			"SSH",
			true,
			if ssh.is_empty() { "podkit" } else { "you" },
			html! {},
		),
	];
	for rule in &view.rules {
		let delete = post_to(&format!("{base}/allow/{}/delete", rule.id));
		let source = html! {
			@if let Some(s) = &rule.source { span class="ui-mono" { (s) } } @else { "Anywhere" }
		};
		let target = if rule.note.is_empty() {
			"–"
		} else {
			&rule.note
		};
		rows.push(rule_row(
			&format!("{}/{}", rule.port, rule.proto),
			&source,
			target,
			true,
			"you",
			html! {
				@if remove {
					button type="button" class=(button_class(Variant::Ghost, Size::Icon)) "data-on:click"=(delete)
						"data-indicator:_busy" "data-attr:disabled"="$_busy" {
						(icon("trash-2")) span class="sr-only" { "Remove " (rule.summary()) }
					}
				}
			},
		));
	}
	rows.push(rule_row(
		"*",
		&anywhere,
		"everything else",
		false,
		"default",
		html! {},
	));
	table(
		"firewall-rules-table",
		"Firewall rules",
		&["Port", "Source", "Target", "Action", "Rule from", ""],
		&rows,
	)
}

/// What the table leaves out, and whether it is in force.
fn rules_note(view: &View) -> Markup {
	html! {
		p class="ui-infra-note" {
			@if matches!(&view.helper, Helper::Ready(s) if !s.enabled) {
				"The firewall is off: these rules are what turning it on would apply. "
			}
			"Always open besides these: replies to connections that are already open, loopback and ping. "
			"Everything else coming in is dropped, including ports that containers publish: they are filtered before Podman's forwarding. "
			"SSH sessions open when you apply stay open, podkit's own among them."
		}
	}
}

fn rules_section(base: &str, view: &View, can_update: bool, pick: Option<&Markup>) -> Markup {
	html! {
		section id="firewall-rules" class="cn-card cn-card-flush" aria-labelledby="fw-rules-title" {
			div class="cn-card-head" {
				h2 id="fw-rules-title" class="cn-card-title" { (view.server.name) " rules" }
				div class="ui-card-action" {
					(status(view))
					@if let Some(pick) = pick { (pick) }
				}
			}
			div class="cn-card-body" {
				(rules_note(view))
				(rules_table(base, view, can_update))
			}
		}
	}
}

/// The rules of one server, read only, under the Infrastructure tabs. Changing them is on the
/// server's own page.
async fn team_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Query(query): Query<ServerQuery>,
) -> Result<Markup, Response> {
	let list = servers::list(&s.db, ctx.user.id, ctx.team.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let chosen = query.server.or_else(|| list.first().map(|s| s.id));
	let view = match chosen {
		Some(id) => Some(
			load(&s, &ctx, id)
				.await
				.map_err(|e| error::page(&ctx, &e))?,
		),
		None => None,
	};
	let here = format!("{}/firewall", infrastructure::overview_url(ctx.team.id));
	let pick = view.as_ref().filter(|_| list.len() > 1).map(|view| {
		html! {
			nav class="ui-srv-pick" aria-label="Server" {
				@for server in &list {
					a class="ui-chip" href={ (here) "?server=" (server.id) }
						aria-current=[(server.id == view.server.id).then_some("true")] { (server.name) }
				}
			}
		}
	});
	let body = html! {
		div class="ui-page-body" {
			header class="ui-page-head" {
				div class="ui-page-title" {
					h1 { "Firewall" }
					p class="ui-lede" { "What reaches each server from outside. podkit writes nftables rules on the server." }
				}
				@if let Some(view) = view.as_ref().filter(|v| may_change(&ctx, v)) {
					div class="ui-page-actions" {
						(link_button(
							Variant::Default,
							Size::Md,
							&format!("{}#firewall-add", base_url(ctx.team.id, view.server.id)),
							&html! { (icon("plus")) "Add rule" },
						))
					}
				}
			}
			(infrastructure::tabs(ctx.team.id, Tab::Firewall))
			@if let Some(view) = &view {
				(banners(view, false))
				(rules_section(&base_url(ctx.team.id, view.server.id), view, false, pick.as_ref()))
				(later_notice("Team policies that add rules to every server, such as no public database ports.", None))
				p {
					a class="underline underline-offset-4" href=(base_url(ctx.team.id, view.server.id)) {
						"Manage the firewall of " (view.server.name)
					}
				}
			} @else {
				(empty_state("shield", "No servers yet", Some("The firewall belongs to a server. Add a server first."), None))
			}
		}
	};
	let mut crumbs = vec![(
		"Infrastructure",
		Some(infrastructure::overview_url(ctx.team.id)),
	)];
	crumbs.push(("Firewall", None));
	Ok(app_page(&ctx, "Firewall", &crumbs, &body))
}

#[derive(Deserialize)]
struct ServerQuery {
	server: Option<ServerId>,
}

fn add_form(base: &str) -> Markup {
	let add = format!(
		"evt.preventDefault(); {}",
		post_to(&format!("{base}/allow"))
	);
	html! {
		form id="firewall-add" class="ui-fw-form" "data-on:submit"=(add) {
			div class="cn-field" {
				label for="fw-proto" class=(LABEL) { "Protocol" }
				select id="fw-proto" class=(SELECT) "data-bind:fw_proto" {
					option value="tcp" { "TCP" }
					option value="udp" { "UDP" }
				}
			}
			div class="cn-field" {
				label for="fw-port" class=(LABEL) { "Port" }
				input id="fw-port" class=(INPUT) type="number" inputmode="numeric" min="1" max="65535" "data-bind:fw_port";
			}
			div class="cn-field" {
				label for="fw-source" class=(LABEL) { "From (optional)" }
				input id="fw-source" class=(INPUT) type="text" autocomplete="off" spellcheck="false" placeholder="Anywhere, or 10.0.0.0/24" "data-bind:fw_source";
			}
			div class="cn-field" {
				label for="fw-note" class=(LABEL) { "Note" }
				input id="fw-note" class=(INPUT) type="text" maxlength="80" autocomplete="off" "data-bind:fw_note";
			}
			button type="submit" class=(button_class(Variant::Outline, Size::Md))
				"data-indicator:_busy" "data-attr:disabled"="$_busy" { (icon("plus")) "Add allow" }
		}
	}
}

fn ssh_form(base: &str, can_update: bool) -> Markup {
	let save = format!("evt.preventDefault(); {}", post_to(&format!("{base}/ssh")));
	html! {
		form id="firewall-ssh" class="ui-stack" "data-on:submit"=(save) {
			div class="cn-field" {
				label for="fw-ssh" class=(LABEL) { "Limit SSH to these ranges" }
				textarea id="fw-ssh" class=(TEXTAREA) rows="2" spellcheck="false" disabled[!can_update]
					aria-describedby="fw-ssh-help" "data-bind:fw_ssh" {}
				small id="fw-ssh-help" class="text-xs text-muted-foreground" {
					"One per line or separated by commas. Empty means anywhere. The source of every SSH session open when you apply is allowed too, so a typo cannot lock you out; it stays allowed until the next apply, and the preview lists those sources."
				}
			}
			@if can_update { (save_bar(&["fw_ssh"])) }
		}
	}
}

/// What a preview shows: the diff, `+` and `-` marked in text as well as colour.
pub(crate) fn diff_view(p: &PreviewInfo) -> Markup {
	let changed = p.diff.iter().any(|l| l.op != ' ');
	html! {
		div id=(PREVIEW_ID) class="ui-stack" aria-live="polite" {
			@if !changed {
				p class="ui-lede" { "Nothing would change: the ruleset in force is the one you want." }
			} @else {
				p class="ui-lede" { "Lines starting with + are added, with - removed." }
			}
			@if !p.keep_sources.is_empty() {
				p class="text-sm text-muted-foreground" {
					"SSH stays open for the sessions open now, from " (p.keep_sources.join(", ")) ". Those sources are written into the ruleset and stay allowed until the next apply."
				}
			}
			pre class="ui-fw-diff" tabindex="0" aria-label="Changes to the firewall ruleset" {
				@for l in &p.diff {
					span class={ "ui-fw-line ui-fw-" (match l.op { '+' => "plus", '-' => "minus", _ => "same" }) } {
						(l.op) " " (l.text) "\n"
					}
				}
			}
		}
	}
}

fn apply_dialog(base: &str, has_pending: bool) -> Markup {
	let go = post_to(&format!("{base}/apply"));
	dialog(
		APPLY_DIALOG,
		"Apply the firewall?",
		Some(
			"The helper applies the rules, podkit reaches the server again, and only then are they kept.",
		),
		&html! {
			div class="flex flex-col gap-3" {
				p { "If podkit cannot reach the server within " (CONFIRM_SECS) " seconds of applying, the helper puts the old rules back by itself." }
				@if has_pending { p class="text-sm text-destructive" { "A change is already waiting for confirmation. Try again in a minute." } }
				(form_error())
			}
		},
		&html! {
			(dialog_cancel(&button_class(Variant::Outline, Size::Md), &html! { "Cancel" }))
			button type="button" class=(button_class(Variant::Default, Size::Md)) "data-on:click"=(go)
				"data-indicator:_busy" "data-attr:disabled"="$_busy" { "Apply" }
		},
	)
}

fn off_dialog(base: &str) -> Markup {
	let go = post_to(&format!("{base}/off"));
	dialog(
		OFF_DIALOG,
		"Turn the firewall off?",
		None,
		&html! {
			div class="flex flex-col gap-3" {
				p { "podkit's table is removed from the server. Your rules here stay, so you can apply them again. Published container ports are open to anyone who can reach the server." }
				(form_error())
			}
		},
		&html! {
			(dialog_cancel(&button_class(Variant::Outline, Size::Md), &html! { "Cancel" }))
			button type="button" class=(BUTTON_DANGER) "data-on:click"=(go)
				"data-indicator:_busy" "data-attr:disabled"="$_busy" { "Turn off" }
		},
	)
}

fn install_dialog(base: &str) -> Markup {
	let go = post_to(&format!("{base}/install"));
	dialog(
		INSTALL_DIALOG,
		"Install the firewall helper?",
		Some("A small program that runs as root and owns one nftables table."),
		&html! {
			div class="flex flex-col gap-3" {
				p { "podkit re-runs the server's bootstrap. It uploads " code { "podkit-firewall" } " to " code { "/usr/local/lib/podkit" } ", owned by root, and starts it as a systemd service, using " code { "sudo" } " over the SSH login (or directly when that login is root)." }
				p class="text-sm text-muted-foreground" { "The login needs passwordless sudo. If it fails, the bootstrap log on the Overview page says why. Nothing is blocked until you apply rules." }
				(form_error())
			}
		},
		&html! {
			form method="dialog" { button class=(BUTTON_OUTLINE) autofocus { "Cancel" } }
			button type="button" class=(button_class(Variant::Default, Size::Md)) "data-on:click"=(go)
				"data-indicator:_busy" "data-attr:disabled"="$_busy" { "Install" }
		},
	)
}

fn actions(view: &View, can_update: bool) -> Markup {
	let ready = matches!(view.helper, Helper::Ready(_));
	let on = matches!(&view.helper, Helper::Ready(s) if s.enabled);
	html! {
		@if can_update && ready {
			@if on {
				(dialog_open_button(OFF_DIALOG, &button_class(Variant::Outline, Size::Md), &html! { "Turn off" }))
			}
			(dialog_open_button(APPLY_DIALOG, &button_class(Variant::Default, Size::Md), &html! { (icon("shield")) @if on { "Apply" } @else { "Turn on" } }))
		}
	}
}

/// Everything the page and its actions redraw.
fn body(ctx: &TeamCtx, view: &View) -> Markup {
	let base = base_url(ctx.team.id, view.server.id);
	let can_update = may_change(ctx, view);
	let ready = matches!(view.helper, Helper::Ready(_));
	let pending = matches!(&view.helper, Helper::Ready(s) if s.pending.is_some());
	html! {
		div id=(BODY_ID) class="ui-stack" {
			(banners(view, can_update))
			(rules_section(&base, view, can_update, None))
			@if can_update {
				section class="cn-card cn-card-flush" aria-labelledby="fw-add-title" {
					div class="cn-card-head" { h2 id="fw-add-title" class="cn-card-title" { "Add an allow" } }
					div class="cn-card-body" { (add_form(&base)) }
				}
			}
			section class="cn-card cn-card-flush" aria-labelledby="fw-ssh-title" {
				div class="cn-card-head" { h2 id="fw-ssh-title" class="cn-card-title" { "SSH sources" } }
				div class="cn-card-body" { (ssh_form(&base, can_update)) }
			}
			@if can_update && ready {
				section class="cn-card cn-card-flush" aria-labelledby="fw-preview-title" {
					div class="cn-card-head" {
						h2 id="fw-preview-title" class="cn-card-title" { "Preview" }
						div class="ui-card-action" {
							button type="button" class=(button_class(Variant::Outline, Size::Md)) "data-on:click"=(post_to(&format!("{base}/preview")))
								"data-indicator:_busy" "data-attr:disabled"="$_busy" { "Preview changes" }
						}
					}
					div class="cn-card-body" {
						div id=(PREVIEW_ID) { p class="ui-lede" { "See what applying would change before you apply it." } }
					}
				}
				(apply_dialog(&base, pending))
				(off_dialog(&base))
			}
			@if can_update && !ready { (install_dialog(&base)) }
		}
	}
}

async fn load(
	s: &AppState,
	ctx: &TeamCtx,
	server: ServerId,
) -> Result<View, podkit_core::error::ServerError> {
	service::get(s, ctx.user.id, ctx.team.id, server).await
}

async fn page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, id)): Path<(TeamId, ServerId)>,
) -> Result<Markup, Response> {
	let view = load(&s, &ctx, id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let can_update = may_change(&ctx, &view);
	let mut crumbs = server_pages::crumbs(&ctx);
	crumbs.push((
		view.server.name.as_str(),
		Some(server_pages::detail_url(ctx.team.id, id)),
	));
	crumbs.push(("Firewall", None));
	let signals = json!({
		"fw_proto": "tcp", "fw_port": "", "fw_source": "", "fw_note": "",
		"fw_ssh": view.settings.ssh_sources.join("\n"),
		"_busy": false, "_error": "",
	});
	let content = html! {
		div class="ui-page-body" data-signals=(signals.to_string()) {
			(server_header(ctx.team.id, &view.server, ServerTab::Firewall, &actions(&view, can_update)))
			(body(&ctx, &view))
		}
	};
	Ok(app_page(
		&ctx,
		&format!("{} · Firewall", view.server.name),
		&crumbs,
		&content,
	))
}

/// The page body after a change, the dialogs closed and the add form cleared.
async fn refreshed(s: &AppState, ctx: &TeamCtx, server: ServerId) -> Response {
	let view = match load(s, ctx, server).await {
		Ok(v) => v,
		Err(e) => return error::action(&e),
	};
	sse::patch(&body(ctx, &view))
		.and(sse::signals(&json!({
			"fw_proto": "tcp", "fw_port": "", "fw_source": "", "fw_note": "",
			"fw_ssh": view.settings.ssh_sources.join("\n"), "_error": "",
		})))
		.and(save_bar_saved())
		.and(sse::toast("Firewall settings saved"))
		.and(sse::script(
			"document.querySelectorAll('dialog[open]').forEach((d) => d.close())",
		))
		.into_response()
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct AddSignals {
	#[serde(rename = "fw_proto")]
	proto: String,
	#[serde(rename = "fw_port")]
	port: String,
	#[serde(rename = "fw_source")]
	source: String,
	#[serde(rename = "fw_note")]
	note: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SshSignals {
	fw_ssh: String,
}

async fn add(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, server)): Path<(TeamId, ServerId)>,
	ReadSignals(sig): ReadSignals<AddSignals>,
) -> Response {
	let input = RuleInput {
		proto: sig.proto,
		port: sig.port,
		source: sig.source,
		note: sig.note,
	};
	match service::add(&s, ctx.user.id, ctx.team.id, server, &input).await {
		Ok(_) => refreshed(&s, &ctx, server).await,
		Err(e) => sse::toast_error(&error::message(&e)).into_response(),
	}
}

async fn remove(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, server, rule)): Path<(TeamId, ServerId, FirewallRuleId)>,
) -> Response {
	match service::remove(&s, ctx.user.id, ctx.team.id, server, rule).await {
		Ok(()) => refreshed(&s, &ctx, server).await,
		Err(e) => sse::toast_error(&error::message(&e)).into_response(),
	}
}

async fn save_ssh(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, server)): Path<(TeamId, ServerId)>,
	ReadSignals(sig): ReadSignals<SshSignals>,
) -> Response {
	match service::save_ssh_sources(&s, ctx.user.id, ctx.team.id, server, &sig.fw_ssh).await {
		Ok(()) => refreshed(&s, &ctx, server).await,
		Err(e) => sse::toast_error(&error::message(&e)).into_response(),
	}
}

async fn preview(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, server)): Path<(TeamId, ServerId)>,
) -> Response {
	match service::preview(&s, ctx.user.id, ctx.team.id, server).await {
		Ok(p) => sse::patch(&diff_view(&p)).into_response(),
		Err(e) => sse::toast_error(&error::message(&e)).into_response(),
	}
}

async fn apply(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, server)): Path<(TeamId, ServerId)>,
) -> Response {
	match service::apply(&s, ctx.user.id, ctx.team.id, server).await {
		Ok(_) => sse::reload().into_response(),
		Err(e) => error::action(&e),
	}
}

async fn turn_off(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, server)): Path<(TeamId, ServerId)>,
) -> Response {
	match service::disable(&s, ctx.user.id, ctx.team.id, server).await {
		Ok(()) => sse::reload().into_response(),
		Err(e) => error::action(&e),
	}
}

async fn install(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, server)): Path<(TeamId, ServerId)>,
) -> Response {
	match service::install_helper(&s, ctx.user.id, ctx.team.id, server).await {
		Ok(()) => {
			sse::toast("Installing the helper: follow the bootstrap log on the Overview page.")
				.and(sse::script(
					"document.querySelectorAll('dialog[open]').forEach((d) => d.close())",
				))
				.into_response()
		}
		Err(e) => error::action(&e),
	}
}

#[cfg(test)]
mod tests {
	use super::sentence;

	#[test]
	fn a_reason_is_shown_as_a_sentence() {
		assert_eq!(
			sentence("the agent did not answer"),
			"The agent did not answer."
		);
		assert_eq!(sentence("Already a sentence."), "Already a sentence.");
		assert_eq!(sentence(""), "");
	}
}
