//! Application pages: an Operate surface, the resource page of one application.
//!
//! The overview has a header (name, status, public URL, Deploy / Roll back / Stop and a menu
//! with Restart, Promote and Delete); the other views are headed by their own name. The
//! application's pages are listed in the sidebar, which `place` builds. The create flows (a
//! Git repository or a Docker image) are one page with sections, `create`.
//!
//! Credentials are write-only. Nothing here puts a stored deploy key, token, registry
//! password, environment variable value or the webhook secret (after the create response)
//! into HTML or a signal.

use axum::Router;
use axum::extract::Path;
use axum::http::{HeaderMap, header as http_header};
use axum::response::{Redirect, Response};
use maud::{Markup, html};

use crate::components::{
	LogoSize, MENU_ITEM, Size, Variant, button_class, dropdown_menu, icon, logo, menu_label,
};
use crate::error;
use crate::extract::TeamCtx;
use crate::layout::Crumb;
use crate::shell::nav::{self, NavItem, PlaceGroup};
use crate::shell::{Place, place_page, state_mark};
use crate::sse;
use crate::sse::js_string;
use crate::status::Status as _;
use podkit_core::applications::SourceKind;
use podkit_core::applications::service::{self, ApplicationView};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::deployments::service as deployments;
use podkit_core::error::ServerError;
use podkit_core::ids::{ApplicationId, ProjectId, TeamId};
use podkit_core::projects::overview::{ResourceKind, application_mark};
use podkit_core::projects::{self, Project};
use podkit_core::state::AppState;

mod access;
mod advanced;
mod auto_update_card;
mod availability;
mod build_tab;
mod canary;
pub mod chrome;
mod create;
mod cron_tab;
mod deploy_diff;
mod deployments_tab;
pub(crate) mod domains;
mod edge;
mod env;
mod failover;
mod form;
mod general;
mod git_tab;
mod header;
mod health;
mod logs;
mod mcp_tab;
mod models_tab;
mod monitoring;
mod move_app;
mod networks_tab;
mod overview;
mod previews_card;
mod promote;
mod provider_source;
mod quadlet_tab;
mod replica_list;
mod replicas;
mod requests;
mod security;
mod sleep;
mod tailnet;
mod terminal_tab;
mod volumes;
pub(crate) use volumes::redeploy;
mod webhooks;

#[cfg(test)]
mod tests;

pub fn router() -> Router<AppState> {
	Router::new()
		.merge(create::router())
		.merge(general::router())
		.merge(build_tab::router())
		.merge(header::router())
		.merge(overview::router())
		.merge(deployments_tab::router())
		.merge(promote::router())
		.merge(move_app::router())
		.merge(logs::router())
		.merge(requests::router())
		.merge(terminal_tab::router())
		.merge(env::router())
		.merge(domains::router())
		.merge(edge::router())
		.merge(availability::router())
		.merge(failover::router())
		.merge(sleep::router())
		.merge(replicas::router())
		.merge(previews_card::router())
		.merge(canary::router())
		.merge(deploy_diff::router())
		.merge(access::router())
		.merge(tailnet::router())
		.merge(volumes::router())
		.merge(models_tab::router())
		.merge(mcp_tab::router())
		.merge(networks_tab::router())
		.merge(cron_tab::router())
		.merge(monitoring::router())
		.merge(security::router())
		.merge(git_tab::router())
		.merge(webhooks::router())
		.merge(quadlet_tab::router())
		.merge(auto_update_card::router())
		.merge(advanced::router())
}

pub fn project_url(team: TeamId, project: ProjectId) -> String {
	format!("/teams/{team}/projects/{project}")
}

pub fn app_url(team: TeamId, project: ProjectId, app: ApplicationId) -> String {
	format!("/teams/{team}/projects/{project}/apps/{app}")
}

/// Where the application answers: its generated hostname on the ingress port.
pub fn public_link(s: &AppState, host: &str) -> String {
	match s.config.ingress_port {
		80 => format!("http://{host}"),
		port => format!("http://{host}:{port}"),
	}
}

/// The site the browser used, e.g. `https://podkit.example`: the proxy's forwarded host and
/// protocol when it sets them, else `Host` over plain HTTP.
fn origin(headers: &HeaderMap) -> String {
	let first = |name: &str| {
		headers
			.get(name)
			.and_then(|v| v.to_str().ok())
			.and_then(|v| v.split(',').next())
			.map(str::trim)
			.filter(|v| !v.is_empty())
	};
	let proto = match first("x-forwarded-proto") {
		Some("https") => "https",
		_ => "http",
	};
	let host = first("x-forwarded-host")
		.or_else(|| first(http_header::HOST.as_str()))
		.unwrap_or("localhost");
	format!("{proto}://{host}")
}

fn crumbs<'a>(ctx: &TeamCtx, project: &'a Project, last: &'a str) -> Vec<Crumb<'a>> {
	vec![
		("Projects", Some(format!("/teams/{}/projects", ctx.team.id))),
		(
			project.name.as_str(),
			Some(project_url(ctx.team.id, project.id)),
		),
		(last, None),
	]
}

// --- the tabs ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
	Overview,
	Deployments,
	Logs,
	Requests,
	Terminal,
	Env,
	Domains,
	Edge,
	Access,
	Replicas,
	Canary,
	Availability,
	Previews,
	Volumes,
	Models,
	Networks,
	Cron,
	Git,
	Webhooks,
	Monitoring,
	Security,
	Build,
	Quadlet,
	Settings,
	Advanced,
}

impl Tab {
	const fn label(self) -> &'static str {
		match self {
			Self::Overview => "Overview",
			Self::Deployments => "Deployments",
			Self::Logs => "Logs",
			Self::Requests => "Requests",
			Self::Terminal => "Terminal",
			Self::Env => "Variables",
			Self::Domains => "Domains",
			Self::Edge => "Edge",
			Self::Access => "Access",
			Self::Replicas => "Replicas",
			Self::Canary => "Canary",
			Self::Availability => "Failover & sleep",
			Self::Previews => "Previews",
			Self::Volumes => "Volumes",
			Self::Models => "Models & MCP",
			Self::Networks => "Networks",
			Self::Cron => "Cron",
			Self::Git => "Git",
			Self::Webhooks => "Webhooks",
			Self::Monitoring => "Monitoring",
			Self::Security => "Security",
			Self::Build => "Build",
			Self::Quadlet => "Quadlet",
			Self::Settings => "General",
			Self::Advanced => "Advanced",
		}
	}

	/// The path under the application's page, which itself is the overview.
	const fn path(self) -> &'static str {
		match self {
			Self::Overview => "",
			Self::Deployments => "/deployments",
			Self::Logs => "/logs",
			Self::Requests => "/requests",
			Self::Terminal => "/terminal",
			Self::Env => "/env",
			Self::Domains => "/domains",
			Self::Edge => "/edge",
			Self::Access => "/access",
			Self::Replicas => "/replicas",
			Self::Canary => "/canary",
			Self::Availability => "/availability",
			Self::Previews => "/previews",
			Self::Volumes => "/volumes",
			Self::Models => "/models",
			Self::Networks => "/networks",
			Self::Cron => "/cron",
			Self::Git => "/git",
			Self::Webhooks => "/webhooks",
			Self::Monitoring => "/monitoring",
			Self::Security => "/security",
			Self::Build => "/build",
			Self::Quadlet => "/quadlet",
			Self::Settings => "/settings",
			Self::Advanced => "/advanced",
		}
	}

	/// What a person must be allowed for the tab to be shown (and its page to open).
	fn allowed(self, ctx: &TeamCtx) -> bool {
		let can = |action, resource| ctx.perms.can(action, resource);
		match self {
			Self::Settings | Self::Logs => true,
			Self::Terminal => can(Action::Create, Resource::Terminal),
			Self::Env => can(Action::Read, Resource::EnvVar),
			Self::Domains | Self::Access => can(Action::Read, Resource::Domain),
			// The edge page reads the application's server and its access rules.
			Self::Edge => {
				can(Action::Read, Resource::Domain) && can(Action::Read, Resource::Application)
			}
			Self::Overview | Self::Deployments => can(Action::Read, Resource::Deployment),
			Self::Volumes => can(Action::Read, Resource::Volume),
			Self::Models => {
				can(Action::Read, Resource::Model) || can(Action::Read, Resource::Application)
			}
			Self::Requests
			| Self::Networks
			| Self::Monitoring
			| Self::Git
			| Self::Build
			| Self::Replicas
			| Self::Canary
			| Self::Availability
			| Self::Previews => can(Action::Read, Resource::Application),
			Self::Security => can(Action::Read, Resource::Scan),
			Self::Cron => can(Action::Read, Resource::Cron),
			Self::Quadlet => crate::pages::quadlet::tab_allowed(ctx, Resource::Application),
			Self::Webhooks => can(Action::Update, Resource::Application),
			Self::Advanced => {
				can(Action::Update, Resource::Application)
					|| can(Action::Delete, Resource::Application)
			}
		}
	}
}

/// One entry of an application's sidebar, when the person may open the page behind it.
fn entry(
	ctx: &TeamCtx,
	app: &ApplicationView,
	tab: Tab,
	label: &'static str,
	icon: &'static str,
) -> Option<NavItem> {
	let hidden = match tab {
		Tab::Git | Tab::Previews => app.source_kind != SourceKind::Git,
		Tab::Build => app.source_kind == SourceKind::Image,
		Tab::Webhooks => app.source_kind == SourceKind::Upload,
		_ => false,
	};
	if !tab.allowed(ctx) || hidden {
		return None;
	}
	let base = app_url(ctx.team.id, app.project_id, app.id);
	Some(nav::item(label, format!("{base}{}", tab.path()), icon))
}

/// The application's name and state, opening the other applications of its environment.
fn switcher(ctx: &TeamCtx, app: &ApplicationView) -> Markup {
	let siblings = ctx
		.nav
		.iter()
		.find(|p| p.id == app.project_id)
		.into_iter()
		.flat_map(|p| &p.resources)
		.filter(|r| r.kind == ResourceKind::Application && r.environment == app.environment_id);
	// A neutral tile with the kind of source: the state is the mark beside its word, not a colour.
	let source = match app.source_kind {
		SourceKind::Git => "git-branch",
		SourceKind::Image => "package",
		SourceKind::Upload => "upload",
	};
	let trigger = html! {
		span class="ui-side-tile" aria-hidden="true" { (icon(source)) }
		span class="ui-team-name" {
			span class="ui-team-title" { (app.name) }
			span class="ui-team-sub" {
				@if let Some(status) = app.latest {
					(chrome::dot(chrome::deployment_shape(status), status.label()))
				} @else { "Not deployed" }
			}
		}
		span class="ui-team-chev" { (icon("chevrons-up-down")) }
	};
	dropdown_menu(
		"side-app-menu",
		"ui-team-trigger",
		&format!("Application: {}. Switch application", app.name),
		&trigger,
		&html! {
			(menu_label("Applications"))
			@for r in siblings {
				a href=(app_url(ctx.team.id, app.project_id, ApplicationId(r.id))) class=(MENU_ITEM)
					aria-current=[(r.id == app.id.0).then_some("true")] {
					span class="ui-menu-grow" { (r.name) }
					(state_mark(r.kind, r.state))
				}
			}
		},
	)
}

/// The application's sidebar: what it does, then its pages by topic.
fn place(
	ctx: &TeamCtx,
	project: &Project,
	app: &ApplicationView,
	active: Tab,
	phone_head: Markup,
) -> Place {
	let base = app_url(ctx.team.id, app.project_id, app.id);
	let e = |tab, label| entry(ctx, app, tab, label, "");
	let top = [
		entry(ctx, app, Tab::Overview, "Overview", "house"),
		entry(ctx, app, Tab::Deployments, "Deployments", "rocket"),
		entry(ctx, app, Tab::Logs, "Logs", "scroll-text"),
		entry(ctx, app, Tab::Requests, "Requests", "globe"),
		entry(ctx, app, Tab::Monitoring, "Monitoring", "activity"),
		entry(ctx, app, Tab::Terminal, "Terminal", "terminal"),
	]
	.into_iter()
	.flatten()
	.collect();
	let groups = [
		(
			"Settings",
			"settings",
			vec![
				e(Tab::Settings, "General"),
				e(Tab::Env, "Variables"),
				e(Tab::Volumes, "Volumes"),
				e(Tab::Build, "Build"),
				e(Tab::Git, "Git"),
				e(Tab::Cron, "Cron"),
				e(Tab::Webhooks, "Webhooks"),
				e(Tab::Quadlet, "Quadlet"),
				e(Tab::Advanced, "Advanced"),
			],
		),
		(
			"Network",
			"network",
			vec![
				e(Tab::Domains, "Domains"),
				e(Tab::Networks, "Networks"),
				e(Tab::Edge, "Edge"),
				e(Tab::Access, "Access"),
			],
		),
		(
			"Scale",
			"layers",
			vec![
				e(Tab::Replicas, "Replicas"),
				e(Tab::Canary, "Canary"),
				e(Tab::Availability, "Failover & sleep"),
				e(Tab::Previews, "Previews"),
			],
		),
		// One page each, so the sidebar shows them as links.
		("Security", "shield", vec![e(Tab::Security, "Security")]),
		(
			"Models & MCP",
			"brain",
			vec![e(Tab::Models, "Models & MCP")],
		),
	]
	.into_iter()
	.map(|(label, icon, items)| PlaceGroup {
		label,
		icon,
		items: items.into_iter().flatten().collect(),
	})
	.filter(|g| !g.items.is_empty())
	.collect();
	Place {
		label: "Application sections",
		back: (project.name.clone(), project_url(ctx.team.id, project.id)),
		head: switcher(ctx, app),
		phone_head: Some(phone_head),
		top,
		groups,
		current: Some(format!("{base}{}", active.path())),
	}
}

/// The application's tile: the mark of what it is built with, else its initials.
fn app_tile(app: &ApplicationView) -> Markup {
	let mark = application_mark(app.repo_url.as_deref(), app.build_strategy);
	logo(mark.unwrap_or(&app.name), LogoSize::Lg)
}

/// Which application this is, on a phone, where the sidebar is not shown. Polls patch it.
async fn phone_head(
	s: &AppState,
	app: &ApplicationView,
	rows: &[deployments::DeploymentView],
) -> Markup {
	let (word, shape) = header::state(s, app, rows).await;
	let (source, branch) = header::source_ref(app);
	html! {
		div id="app-phone-head" class="ui-phone-head" {
			(app_tile(app))
			div {
				p {
					b { (app.name) }
					(chrome::dot(shape, &word))
				}
				p class="ui-head-ref" {
					(source)
					@if let Some(branch) = branch { " @ " (branch) }
				}
			}
		}
	}
}

// --- loading and the frame -----------------------------------------------------------------

/// Sends the address a page used to have to the page it is part of now. It looks the
/// application up first, so a caller who may not see it is told it does not exist.
async fn moved_to(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	app: ApplicationId,
	page: &str,
) -> Result<Redirect, Response> {
	let (project, app) = load(s, ctx, project, app).await?;
	let base = app_url(ctx.team.id, project.id, app.id);
	Ok(Redirect::to(&format!("{base}/{page}")))
}

async fn load(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	app: ApplicationId,
) -> Result<(Project, ApplicationView), Response> {
	let fail = |e: ServerError| error::page(ctx, &e);
	let project = projects::service::find(&s.db, ctx.user.id, ctx.team.id, project)
		.await
		.map_err(fail)?;
	let app = service::get(&s.db, ctx.user.id, ctx.team.id, project.id, app)
		.await
		.map_err(fail)?;
	Ok((project, app))
}

/// What the header offers depends on the newest deployments (Rollback needs one).
async fn recent_deployments(
	s: &AppState,
	ctx: &TeamCtx,
	app: &ApplicationView,
) -> Vec<deployments::DeploymentView> {
	if !ctx.perms.can(Action::Read, Resource::Deployment) {
		return Vec::new();
	}
	deployments::list(&s.db, ctx.user.id, ctx.team.id, app.project_id, app.id)
		.await
		.unwrap_or_default()
}

/// The page frame of every view: its head, `content`, and the dialogs the head's actions
/// open. The dialogs sit outside the head, which polling re-renders.
async fn page(
	s: &AppState,
	ctx: &TeamCtx,
	project: &Project,
	app: &ApplicationView,
	active: Tab,
	content: &Markup,
) -> Markup {
	// The log of this application, on its overview, for people who may read it.
	let activity = if active == Tab::Overview {
		crate::pages::settings::activity(s, ctx, "application", app.id.0).await
	} else {
		None
	};
	let rows = recent_deployments(s, ctx, app).await;
	let head = match active {
		Tab::Overview => header::header(s, ctx, app, &rows).await,
		Tab::Deployments => header::deployments_header(ctx, app, &rows),
		_ => header::view_header(active.label()),
	};
	let body = html! {
		div class="flex flex-col gap-6" data-signals="{_action_error: '', _acting: false, _rb: '', _close: '', confirm: '', _delete_error: '', _force_offer: false, force: false}" {
			(head)
			(content)
			// The design's overview has no audit table, so it waits behind a disclosure.
			@if let Some((events, all)) = &activity {
				details class="ui-app-activity" {
					summary { "Activity: who changed this application, and when" }
					(crate::components::activity_card(ctx.team.id, events, all))
				}
			}
			(header::dialogs(ctx, app))
		}
	};
	let title = match active {
		Tab::Overview => app.name.clone(),
		tab => format!("{} · {}", tab.label(), app.name),
	};
	place_page(
		ctx,
		&title,
		&crumbs(ctx, project, &app.name),
		&place(ctx, project, app, active, phone_head(s, app, &rows).await),
		&body,
	)
}

/// A tab's page that needs `tab.allowed` before anything is read.
fn forbid_unless_allowed(ctx: &TeamCtx, tab: Tab) -> Result<(), Response> {
	if tab.allowed(ctx) {
		Ok(())
	} else {
		Err(error::page(ctx, &ServerError::Forbidden))
	}
}

/// The standard extraction for tab pages: `/teams/{t}/projects/{p}/apps/{a}`.
type AppPath = Path<(TeamId, ProjectId, ApplicationId)>;

// --- feedback shared by the tabs ----------------------------------------------------------------

/// What a change to the application's configuration says: nothing happens until the next
/// deploy.
const SAVED: &str = "Saved. Changes apply on the next deploy.";

/// The slot the "Saved" banner is patched into: empty until a change lands, then the message
/// and, for someone who may deploy, a button that does it now.
fn saved_slot(ctx: &TeamCtx, base: &str, saved: bool) -> Markup {
	let can_deploy = ctx.perms.can(Action::Create, Resource::Deployment);
	let deploy = format!("@post({})", js_string(&format!("{base}/deploy")));
	html! {
		div id="saved" {
			@if saved {
				div class="flex flex-wrap items-center justify-between gap-3 rounded-[length:var(--r-md)] border border-success/30 bg-success/15 px-4 py-3 text-sm" role="status" {
					span { (SAVED) }
					@if can_deploy {
						button type="button" class=(button_class(Variant::Outline, Size::Sm)) "data-on:click"=(deploy) { "Redeploy now" }
					}
				}
			}
		}
	}
}

/// An on/off setting bound to `signal`: title and help, with the switch at the end of the row.
fn switch_row(id: &str, signal: &str, title: &str, help: Option<&str>, disabled: bool) -> Markup {
	html! {
		div class="ui-check-row" {
			input id=(id) type="checkbox" switch role="switch" class="ui-switch" "data-bind"=(signal) disabled[disabled];
			div class="min-w-0" {
				label for=(id) class="ui-check-title" { (title) }
				@if let Some(help) = help { small { (help) } }
			}
		}
	}
}

/// One option of a radio group bound to `signal`, drawn as a card. Put the cards in a
/// `.ui-choice-grid` fieldset.
fn choice_card(signal: &str, value: &str, checked: bool, title: &str, help: &str) -> Markup {
	html! {
		label class="ui-choice" {
			input type="radio" name=(signal) value=(value) "data-bind"=(signal) checked[checked];
			span class="font-medium" { (title) }
			span class="ui-hint" { (help) }
		}
	}
}

/// Why a setting cannot be turned on yet.
fn refusals(title: &str, why: &[String]) -> Markup {
	html! {
		@if !why.is_empty() {
			div class="ui-banner ui-banner-warn" role="status" {
				(icon("triangle-alert"))
				div class="ui-banner-body" {
					b { (title) }
					ul class="m-0 list-disc pl-5" {
						@for reason in why { li { (reason) } }
					}
				}
			}
		}
	}
}

/// A success toast, appended to the page's toast region.
fn toast_ok(message: &str) -> sse::Events {
	sse::toast(message)
}

/// Put inside a dialog: it closes that dialog when the server sets the `_close` signal to the
/// dialog's id (`close_dialog`), so an action can close the form it came from.
fn closer(id: &str) -> Markup {
	let effect = format!(
		"if ($_close === {}) {{ el.closest('dialog').close(); $_close = '' }}",
		js_string(id)
	);
	html! { span hidden "data-effect"=(effect) {} }
}

fn close_dialog(id: &str) -> sse::Events {
	sse::signals(&serde_json::json!({ "_close": id }))
}
