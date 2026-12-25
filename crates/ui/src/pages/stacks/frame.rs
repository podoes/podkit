//! A stack page's frame: header (logo, name, status, server, live figures, Edit compose, Stop,
//! Deploy, menu), the tab row and the actions of the header.

use crate::fmt;
use crate::pages::project_url;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use maud::{Markup, html};
use serde_json::json;

use super::stack_url;
use crate::components::{
	BUTTON, BUTTON_OUTLINE, BannerKind, LogoSize, MENU_ITEM, MENU_ITEM_DANGER, Priority, Size,
	TabItem, Tone, Variant, badge, banner, button_class, dropdown_menu, icon, image_logo,
	menu_link, menu_separator, tabs,
};
use crate::error;
use crate::extract::TeamCtx;
use crate::layout::{Crumb, app_page};
use crate::pages::apps::chrome;
use crate::pages::databases::resource_head;
use crate::pages::security;
use crate::sse::{self, js_string};
use crate::status::{Status, poll};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::error::ServerError;
use podkit_core::ids::{ProjectId, StackId, TeamId};
use podkit_core::metrics::service as metrics;
use podkit_core::metrics::{Range, ResourcePoint};
use podkit_core::projects::{self, Project};
use podkit_core::scanning::Subject;
use podkit_core::stacks::service::{self, StackDetail};
use podkit_core::stacks::{ServiceStatus, Stack, StackStatus};
use podkit_core::state::AppState;
use podkit_core::templates;
use podkit_core::templates::service::Origin;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Tab {
	Settings,
	Services,
	Compose,
	Environment,
	Domains,
	Volumes,
	Deployments,
	Logs,
	Terminal,
	Monitoring,
	Networks,
	Security,
	Quadlet,
	Advanced,
}

impl Tab {
	const fn label(self) -> &'static str {
		match self {
			Self::Services => "Services",
			Self::Compose => "Compose",
			Self::Environment => "Env",
			Self::Domains => "Domains",
			Self::Volumes => "Volumes",
			Self::Deployments => "Deployments",
			Self::Logs => "Logs",
			Self::Terminal => "Terminal",
			Self::Monitoring => "Monitoring",
			Self::Networks => "Networks",
			Self::Security => "Security",
			Self::Quadlet => "Quadlet",
			Self::Advanced => "Advanced",
			Self::Settings => "Settings",
		}
	}

	const fn path(self) -> &'static str {
		match self {
			Self::Services => "",
			Self::Compose => "/compose",
			Self::Environment => "/env",
			Self::Domains => "/domains",
			Self::Volumes => "/volumes",
			Self::Deployments => "/deployments",
			Self::Logs => "/logs",
			Self::Terminal => "/terminal",
			Self::Monitoring => "/monitoring",
			// The row links to the first of Settings' pages the role may open.
			Self::Networks | Self::Settings => "/networks",
			Self::Security => "/security",
			Self::Quadlet => "/quadlet",
			Self::Advanced => "/advanced",
		}
	}

	/// The tab row. Networks, security, the units, the terminal and removal are the pages of
	/// **Settings**, at the addresses they had.
	const ROW: [Self; 9] = [
		Self::Services,
		Self::Compose,
		Self::Environment,
		Self::Domains,
		Self::Volumes,
		Self::Deployments,
		Self::Logs,
		Self::Monitoring,
		Self::Settings,
	];

	const SETTINGS: [Self; 5] = [
		Self::Networks,
		Self::Security,
		Self::Quadlet,
		Self::Terminal,
		Self::Advanced,
	];

	fn allowed(self, ctx: &TeamCtx) -> bool {
		match self {
			Self::Advanced => ctx.perms.can(Action::Delete, Resource::Stack),
			Self::Security => ctx.perms.can(Action::Read, Resource::Scan),
			Self::Quadlet => crate::pages::quadlet::tab_allowed(ctx, Resource::Stack),
			Self::Volumes => ctx.perms.can(Action::Read, Resource::Backup),
			Self::Terminal => crate::pages::terminal::allowed(ctx),
			_ => true,
		}
	}
}

/// A stack with its project, loaded for a page.
pub(super) struct Loaded {
	pub project: Project,
	pub detail: StackDetail,
	/// The newest CPU and memory reading, for the figures under the head.
	pub usage: Option<ResourcePoint>,
	/// The security badge of the head; empty when nothing was scanned or it may not be read.
	pub security: Markup,
	/// The catalog template this stack was deployed from, if it was.
	pub origin: Option<Origin>,
}

impl Loaded {
	pub fn stack(&self) -> &Stack {
		&self.detail.stack
	}

	pub fn base(&self, team: TeamId) -> String {
		stack_url(team, self.project.id, self.stack().id.0)
	}
}

pub(super) async fn load(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	id: StackId,
) -> Result<Loaded, Response> {
	let fail = |e: ServerError| error::page(ctx, &e);
	let project = projects::service::find(&s.db, ctx.user.id, ctx.team.id, project)
		.await
		.map_err(fail)?;
	let detail = service::detail(s, ctx.user.id, ctx.team.id, project.id, id)
		.await
		.map_err(fail)?;
	let usage = metrics::stack(&s.db, ctx.user.id, ctx.team.id, project.id, id, Range::Hour)
		.await
		.ok()
		.and_then(|points| points.last().cloned());
	let security =
		security::header_badge(s, ctx, project.id, Subject::Stack(detail.stack.id)).await;
	let origin = templates::service::origin(&s.db, templates::service::Kind::Stack, id.0)
		.await
		.ok()
		.flatten();
	Ok(Loaded {
		project,
		detail,
		usage,
		security,
		origin,
	})
}

fn mark(origin: Option<&Origin>, size: LogoSize) -> Markup {
	match origin {
		Some(o) => image_logo(
			&podkit_core::logos::template_url(&o.template),
			size,
			Priority::Normal,
		),
		None => {
			html! { span class="ui-pick-icon" data-logo="docker" aria-hidden="true" { (icon("layers")) } }
		}
	}
}

/// Where the stack came from, when that was not a pasted compose file.
fn source_line(stack: &Stack, origin: Option<&Origin>) -> Markup {
	html! {
		@if let Some(o) = origin {
			span { "From the " (o.template.template.name) " template" }
		} @else if stack.source.starts_with("import:") {
			// Somebody handed the files in: it is not the catalog's, whatever its id says.
			span class="inline-flex items-center gap-2" { "From an imported template file " (badge(Tone::Warning, "Unofficial")) }
		}
	}
}

pub(super) fn crumbs<'a>(ctx: &TeamCtx, project: &'a Project, last: &'a str) -> Vec<Crumb<'a>> {
	vec![
		("Projects", Some(format!("/teams/{}/projects", ctx.team.id))),
		(
			project.name.as_str(),
			Some(project_url(ctx.team.id, project.id)),
		),
		(last, None),
	]
}

#[allow(
	clippy::too_many_lines,
	reason = "one markup block: the header is read top to bottom like the page it draws"
)]
fn header(ctx: &TeamCtx, l: &Loaded, tab: Tab) -> Markup {
	let stack = l.stack();
	let base = l.base(ctx.team.id);
	let can_update = ctx.perms.can(Action::Update, Resource::Stack);
	let can_delete = ctx.perms.can(Action::Delete, Resource::Stack);
	let status = stack.status;
	let busy = matches!(status, StackStatus::Deploying | StackStatus::Deleting);
	let poll_url = format!(
		"{base}/status{}",
		match tab {
			Tab::Services => "?tab=services",
			Tab::Deployments => "?tab=deployments",
			_ => "",
		}
	);
	let post = |action: &str| format!("@post({})", js_string(&format!("{base}{action}")));
	let services = l
		.detail
		.services
		.iter()
		.filter(|svc| svc.status != ServiceStatus::Removing)
		.count();
	let usage = l.usage.as_ref().filter(|_| status == StackStatus::Running);
	html! {
		div id="stack-header" class="flex flex-col gap-5" "data-signals"="{_action_error: '', _acting: false}" {
			(poll(&poll_url, status.in_flight()))
			(resource_head(
				&mark(l.origin.as_ref(), LogoSize::Lg),
				&html! { "Compose stack" },
				&stack.name,
				&html! {
					(chrome::dot(chrome::stack_shape(status), status.label()))
					(l.security)
				},
				&html! {
					span { (services) @if services == 1 { " service" } @else { " services" } }
					span { (l.detail.server_name) }
					(source_line(stack, l.origin.as_ref()))
					@if let Some(point) = usage {
						@if let Some(cpu) = point.cpu {
							span { "CPU " (format!("{cpu:.1}%")) }
						}
						span { (fmt::decimal_size(point.mem)) " memory" }
					}
				},
				None,
				&html! {
					div class="ui-app-actions" {
						@if can_update {
							@if tab != Tab::Compose {
								a class={ (BUTTON_OUTLINE) " ui-app-secondary" } href={ (base) "/compose" } { (icon("file-text")) "Edit compose" }
							}
							button type="button" class=(BUTTON) disabled[busy]
								"data-on:click"=(post("/deploy")) data-busy-label="Deploying\u{2026}" "data-indicator:_acting" "data-attr:disabled"="$_acting" {
								(icon("rocket")) "Deploy"
							}
						}
						@if can_update || can_delete {
							(dropdown_menu(
								"stack-menu",
								&button_class(Variant::Outline, Size::Icon),
								&format!("More actions for {}", stack.name),
								&icon("ellipsis"),
								&html! {
									(menu_link(&format!("{base}/compose"), &html! { (icon("file-text")) "Compose file" }))
									(menu_link(&format!("{base}/logs"), &html! { (icon("terminal")) "Logs" }))
									(menu_link(&format!("{base}/env"), &html! { (icon("key-round")) "Environment" }))
									@if can_update {
										button type="button" class=(MENU_ITEM) disabled[busy || status != StackStatus::Running]
											"data-on:click"=(post("/stop")) "data-attr:disabled"="$_acting" {
											(icon("square")) "Stop"
										}
									}
									@if can_delete {
										(menu_separator())
										a href={ (base) "/advanced" } class=(MENU_ITEM_DANGER) { (icon("trash-2")) "Remove stack" }
									}
								},
							))
						}
					}
				},
			))
			@if let Some(o) = l.origin.as_ref().filter(|o| o.newer) {
				(crate::pages::templates::newer_banner(ctx.team.id, &o.template))
			}
			@if stack.status == StackStatus::Failed {
				@if let Some(message) = &stack.status_message {
					div data-status-message { (banner(BannerKind::Error, Some("This stack failed."), message, None)) }
				}
			}
			p class="text-sm text-destructive" role="alert" "data-show"="$_action_error" "data-text"="$_action_error" style="display: none" {}
		}
	}
}

fn tab_row(ctx: &TeamCtx, l: &Loaded, active: Tab) -> Markup {
	let base = l.base(ctx.team.id);
	let in_settings = Tab::SETTINGS.contains(&active);
	let pages: Vec<Tab> = Tab::SETTINGS
		.into_iter()
		.filter(|t| t.allowed(ctx))
		.collect();
	let hrefs: Vec<(Tab, String)> = Tab::ROW
		.into_iter()
		.filter(|t| t.allowed(ctx))
		.filter_map(|t| {
			let path = match t {
				Tab::Settings => pages.first()?.path(),
				t => t.path(),
			};
			Some((t, format!("{base}{path}")))
		})
		.collect();
	let items: Vec<TabItem<'_>> = hrefs
		.iter()
		.map(|(t, href)| TabItem {
			label: t.label(),
			href,
			current: *t == active || (in_settings && *t == Tab::Settings),
		})
		.collect();
	html! {
		(tabs("Stack sections", &items))
		@if in_settings {
			nav class="ui-range ui-subnav" aria-label="Stack settings" {
				@for tab in &pages {
					a class="ui-range-link" href={ (base) (tab.path()) }
						aria-current=[(*tab == active).then_some("page")] { (tab.label()) }
				}
			}
		}
	}
}

/// The page: header, tabs, then the tab's own content.
pub(super) fn page(ctx: &TeamCtx, l: &Loaded, tab: Tab, content: &Markup) -> Markup {
	let stack = l.stack();
	let body = html! {
		div class="flex flex-col gap-6" {
			(header(ctx, l, tab))
			(tab_row(ctx, l, tab))
			(content)
		}
	};
	let title = if tab == Tab::Services {
		stack.name.clone()
	} else {
		format!("{} · {}", tab.label(), stack.name)
	};
	app_page(ctx, &title, &crumbs(ctx, &l.project, &stack.name), &body)
}

/// A header patch for the status poll.
pub(super) fn header_patch(ctx: &TeamCtx, l: &Loaded, tab: Tab) -> sse::Events {
	sse::patch(&header(ctx, l, tab))
}

fn action_error(e: &ServerError) -> Response {
	sse::signals(&json!({ "_action_error": error::message(e) })).into_response()
}

pub(super) async fn deploy(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, id)): Path<(TeamId, ProjectId, StackId)>,
) -> Response {
	match service::deploy(&s, ctx.user.id, ctx.team.id, project, id).await {
		Ok((stack, _)) => sse::redirect(&format!(
			"{}/deployments",
			stack_url(ctx.team.id, project, stack.id.0)
		))
		.into_response(),
		Err(e) => action_error(&e),
	}
}

pub(super) async fn stop(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, id)): Path<(TeamId, ProjectId, StackId)>,
) -> Response {
	match service::stop(&s, ctx.user.id, ctx.team.id, project, id).await {
		Ok(_) => sse::reload().into_response(),
		Err(e) => action_error(&e),
	}
}

pub(super) fn fail_action(e: &ServerError) -> Response {
	action_error(e)
}
