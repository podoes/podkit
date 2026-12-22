//! The floating sidebar and the phone's tab bar.
//!
//! The sidebar holds one navigation at a time: the team's places, with the resources of the
//! project the page is in, or, inside an application or the settings, that place's own list
//! ([`Place`]). Above 760 px CSS shows the sidebar; below, the tab bar and the header's strip
//! (`header::phone_nav`). The hidden one is `display: none`, so a screen reader never meets
//! the places twice.

use maud::{Markup, html};
use podkit_core::ids::{ApplicationId, DatabaseId, ModelId};
use podkit_core::projects::nav::{NavProject, NavResource, NavState};
use podkit_core::projects::overview::ResourceKind;
use podkit_core::servers::AgentSummary;

use super::Place;
use super::nav::{self, NavItem, PlaceGroup};
use crate::charts::{Unit, format_value};
use crate::components::{
	LogoSize, MENU_ITEM, MarkSize, dropdown_menu, icon, kbd, logo, menu_label, menu_link,
	menu_separator, team_mark, user_avatar,
};
use crate::extract::TeamCtx;
use crate::pages::{apps, databases, models, stacks};
use crate::theme::{self, Theme};

const TEAM_TRIGGER: &str = "ui-team-trigger";
const USER_TRIGGER: &str = "ui-user-trigger";
/// How many projects the foot of the sidebar offers as letters; the current one always fits.
const LETTERS: usize = 4;

/// The podkit mark: the podoes peeker, two eyes lifting the lid of a container. Decoration:
/// the name beside it is the text. Each eye is two circles, so a light page can give it a
/// dark edge (the logo's `on-light` drawing) with colors alone.
fn brand_mark() -> Markup {
	html! {
		svg class="ui-brand-mark" viewBox="0 9 200 200" aria-hidden="true" focusable="false" {
			g class="ui-brand-eyes" {
				circle class="ui-brand-eye-edge" cx="76" cy="104" r="25" {}
				circle class="ui-brand-eye-edge" cx="124" cy="104" r="25" {}
				circle class="ui-brand-eye" cx="76" cy="104" r="20" {}
				circle class="ui-brand-eye" cx="124" cy="104" r="20" {}
				g class="ui-brand-pupils" {
					circle cx="84" cy="98" r="10" {}
					circle cx="132" cy="98" r="10" {}
				}
			}
			rect class="ui-brand-lid" x="26" y="58" width="148" height="22" rx="10" {}
			rect class="ui-brand-box" x="32" y="120" width="136" height="52" rx="12" {}
		}
	}
}

/// The brand: the mark and the name, as a link to `href`. Hovering plays the peek once; the
/// class stays until the animation ends, so it always runs to the end.
pub fn brand(href: &str) -> Markup {
	html! {
		a class="ui-brand" href=(href)
			"data-on:mouseenter"="el.classList.add('ui-brand-play')"
			"data-on:animationend"="el.classList.remove('ui-brand-play')" {
			(brand_mark())
			span class="ui-brand-name" { "podkit" }
		}
	}
}

/// Rail tooltips: every link of the sidebar gets one (they only open while it is folded).
struct Tips(usize);

impl Tips {
	fn next(&mut self) -> String {
		self.0 += 1;
		format!("nav-tip-{}", self.0 - 1)
	}
}

fn tip(id: &str, label: &str) -> Markup {
	html! { div id=(id) popover="hint" class="ui-tip ui-tip-side" { (label) } }
}

/// One place of the sidebar.
fn link(item: &NavItem, current: bool, tips: &mut Tips) -> Markup {
	let id = tips.next();
	html! {
		a href=(item.href) class="ui-nav-link" aria-current=[current.then_some("page")] interestfor=(id) {
			(icon(item.icon))
			span class="ui-nav-label" { (item.label) }
		}
		(tip(&id, item.label))
	}
}

/// The team's name as a button that lists the user's teams. Under the name, the team's
/// slug, so two teams with one name still tell apart.
fn team_menu(ctx: &TeamCtx) -> Markup {
	let trigger = html! {
		(team_mark(&ctx.team, MarkSize::Medium))
		span class="ui-team-name" {
			span class="ui-team-title" { (ctx.team.name) }
			span class="ui-team-sub" { "Workspace · " (ctx.team.slug) }
		}
		span class="ui-team-chev" { (icon("chevrons-up-down")) }
	};
	dropdown_menu(
		"side-team-menu",
		TEAM_TRIGGER,
		&format!("Team: {}. Switch team", ctx.team.name),
		&trigger,
		&team_items(ctx),
	)
}

/// The list inside a team switcher, shared by the sidebar, the breadcrumb and the account menu.
pub fn team_items(ctx: &TeamCtx) -> Markup {
	html! {
		(menu_label("Teams"))
		@for team in &ctx.teams {
			a href={ "/teams/" (team.id.0) "/projects" } class=(MENU_ITEM)
				aria-current=[(team.id == ctx.team.id).then_some("true")] {
				(team_mark(team, MarkSize::Small))
				span class="ui-menu-grow" { (team.name) }
				@if team.id == ctx.team.id { (icon("check")) }
			}
		}
		(menu_separator())
		(menu_link(&format!("/teams/{}/settings", ctx.team.id), &html! { (icon("settings")) "Team settings" }))
		@if ctx.can_create_team {
			(menu_link("/teams/new", &html! { (icon("plus")) "New team" }))
		}
	}
}

/// The signed-in person's avatar, opening their menu: the teams, Account, the theme and Sign
/// out. `id` tells the sidebar's apart from the phone header's.
pub fn user_menu(ctx: &TeamCtx, id: &str) -> Markup {
	let current = theme::current();
	let trigger = user_avatar(&ctx.user.name, ctx.user.id, ctx.user.avatar.as_deref());
	let theme_item = |choice: Theme, label: &str, icon_name: &str| {
		html! {
			button type="submit" name="theme" value=(choice.as_str()) class=(MENU_ITEM) {
				(icon(icon_name))
				span class="ui-menu-grow" { (label) }
				@if choice == current { (icon("check")) }
			}
		}
	};
	let items = html! {
		(menu_label(&ctx.user.name))
		(menu_link(&format!("/teams/{}/account", ctx.team.id), &html! { (icon("user")) "Profile" }))
		(menu_separator())
		(team_items(ctx))
		(menu_separator())
		(menu_label("Theme"))
		form method="post" action="/theme" class="contents" {
			(theme_item(Theme::System, "System", "monitor"))
			(theme_item(Theme::Light, "Light", "sun"))
			(theme_item(Theme::Dark, "Dark", "moon"))
		}
		(menu_separator())
		form method="post" action="/logout" class="contents" {
			button type="submit" class=(MENU_ITEM) {
				(icon("log-out"))
				span class="ui-menu-grow" { "Sign out" }
			}
		}
	};
	dropdown_menu(
		id,
		USER_TRIGGER,
		&format!("Account menu for {}", ctx.user.name),
		&trigger,
		&items,
	)
}

/// The fold toggle beside the brand. `[` does the same (the shell's `_side` signal). Its label
/// and tooltip name the action for the state it is in.
fn collapse_toggle(collapsed: bool) -> Markup {
	let name = if collapsed {
		"Expand sidebar"
	} else {
		"Collapse sidebar"
	};
	html! {
		button type="button" class="ui-side-toggle" data-side-toggle aria-label=(name) aria-keyshortcuts="["
			interestfor="side-toggle-tip" "data-on:click"="$_side = !$_side"
			"data-attr:aria-label"="$_side ? 'Expand sidebar' : 'Collapse sidebar'" {
			(icon("panel-left"))
		}
		div id="side-toggle-tip" popover="hint" class="ui-tip ui-tip-side" {
			span class="ui-when-open" { "Collapse sidebar" }
			span class="ui-when-collapsed" { "Expand sidebar" }
			" " (kbd("["))
		}
	}
}

// --- the team's places ------------------------------------------------------------------

/// Projects, Servers and the rest; Servers' own pages are listed under it while on one.
fn main_nav(ctx: &TeamCtx, tips: &mut Tips) -> Markup {
	let items = nav::main_items(ctx);
	let children = nav::server_items(ctx);
	let current = nav::location(ctx)
		.filter(|(_, settings)| !settings)
		.map(|(href, _)| href);
	// Inside a project its own name marks the place, not Projects as well.
	let in_project = ctx
		.scope
		.as_ref()
		.is_some_and(|s| ctx.nav.iter().any(|p| p.id == s.project.id));
	let projects = format!("/teams/{}/projects", ctx.team.id);
	let current = current
		.as_deref()
		.filter(|href| !(in_project && *href == projects));
	let is_current = |item: &NavItem| current == Some(item.href.as_str());
	html! {
		nav class="ui-nav" aria-label="Primary" {
			ul class="ui-nav-list" {
				@for item in &items {
					li {
						(link(item, is_current(item), tips))
						@if item.label == "Servers" && (is_current(item) || children.iter().any(&is_current)) {
							ul class="ui-nav-sub" aria-label="Servers" {
								@for child in &children {
									li { (link(child, is_current(child), tips)) }
								}
							}
						}
					}
				}
			}
		}
	}
}

fn resource_url(ctx: &TeamCtx, project: &NavProject, resource: &NavResource) -> String {
	let (team, project, id) = (ctx.team.id, project.id, resource.id);
	match resource.kind {
		ResourceKind::Application => apps::app_url(team, project, ApplicationId(id)),
		ResourceKind::Database => databases::database_url(team, project, DatabaseId(id)),
		ResourceKind::Model => models::model_url(team, project, ModelId(id)),
		ResourceKind::Stack => stacks::stack_url(team, project, id),
	}
}

/// The word beside a resource that wants attention; a quiet one has none.
pub fn state_word(kind: ResourceKind, state: NavState) -> Option<&'static str> {
	match (state, kind) {
		(NavState::Quiet, _) => None,
		(NavState::Failed, _) => Some("Failed"),
		(NavState::Busy, ResourceKind::Application | ResourceKind::Stack) => Some("Deploying"),
		(NavState::Busy, ResourceKind::Database | ResourceKind::Model) => Some("Starting"),
	}
}

/// The mark and word of a state: shape and text, never colour alone.
pub fn state_mark(kind: ResourceKind, state: NavState) -> Markup {
	let Some(word) = state_word(kind, state) else {
		return html! {};
	};
	let (dot, class) = if state == NavState::Failed {
		("ui-dot ui-dot-danger", "ui-side-state ui-side-failed")
	} else {
		("ui-dot ui-dot-progress", "ui-side-state ui-side-busy")
	};
	html! {
		span class=(class) {
			span class=(dot) aria-hidden="true" {}
			span class="ui-side-word" { (word) }
		}
	}
}

/// The project the page is in: its name, then the resources of the environment in view.
fn project_section(ctx: &TeamCtx, tips: &mut Tips) -> Markup {
	let Some((scope, project)) = ctx.scope.as_ref().and_then(|scope| {
		let project = ctx.nav.iter().find(|p| p.id == scope.project.id)?;
		Some((scope, project))
	}) else {
		return html! {};
	};
	let url = apps::project_url(ctx.team.id, project.id);
	let resources: Vec<(&NavResource, String)> = project
		.resources
		.iter()
		.filter(|r| r.environment == scope.environment.id)
		.map(|r| (r, resource_url(ctx, project, r)))
		.collect();
	let on_resource = resources.iter().any(|(_, url)| nav::is_on(&ctx.path, url));
	let on_project = !on_resource && nav::is_on(&ctx.path, &url);
	let title_tip = tips.next();
	html! {
		nav class="ui-side-project" aria-label={ "Project " (project.name) } {
			a href=(url) class="ui-nav-link ui-side-project-name" aria-current=[on_project.then_some("page")] interestfor=(title_tip) {
				(icon("folder"))
				span class="ui-nav-label" { (project.name) }
			}
			(tip(&title_tip, &project.name))
			ul class="ui-nav-list" aria-label={ "Resources in " (scope.environment.name) } {
				@for (resource, url) in &resources {
					@let id = tips.next();
					li {
						a href=(url) class="ui-nav-link ui-side-res" aria-current=[nav::is_on(&ctx.path, url).then_some("page")] interestfor=(id) {
							(logo(&resource.name, LogoSize::Sm))
							span class="ui-nav-label" { (resource.name) }
							(state_mark(resource.kind, resource.state))
						}
						(tip(&id, &resource.name))
					}
				}
			}
		}
	}
}

// --- a place of its own -----------------------------------------------------------------

/// The back link and what the place is about, above its list.
fn place_head(place: &Place, tips: &mut Tips) -> Markup {
	let id = tips.next();
	let (label, href) = &place.back;
	html! {
		a class="ui-nav-link ui-side-back" href=(href) interestfor=(id) {
			(icon("chevron-left"))
			span class="ui-nav-label" { (label) }
		}
		(tip(&id, label))
		div class="ui-side-head" { (place.head) }
	}
}

/// The place's pages, then its groups as disclosures; the group holding the current page is
/// open. Folded to the rail, a group is one icon that opens its first page.
fn place_nav(place: &Place, tips: &mut Tips) -> Markup {
	let current = place.current.as_deref();
	let is_current = |item: &NavItem| current == Some(item.href.as_str());
	html! {
		nav class="ui-nav" aria-label=(place.label) {
			@if !place.top.is_empty() {
				ul class="ui-nav-list" {
					@for item in &place.top {
						li { (link(item, is_current(item), tips)) }
					}
				}
			}
			ul class="ui-nav-list ui-place-groups" {
				@for group in &place.groups {
					li { (place_group(group, current, tips)) }
				}
			}
		}
	}
}

fn place_group(group: &PlaceGroup, current: Option<&str>, tips: &mut Tips) -> Markup {
	let holds = group.items.iter().any(|i| current == Some(i.href.as_str()));
	let id = tips.next();
	html! {
		@if let Some(first) = group.items.first() {
			a class="ui-nav-link ui-rail-only" href=(first.href) aria-current=[holds.then_some("true")]
				aria-label=(group.label) interestfor=(id) {
				(icon(group.icon))
			}
			(tip(&id, group.label))
		}
		details class="ui-place-group" open[holds] {
			summary class="ui-nav-link" {
				(icon(group.icon))
				span class="ui-nav-label" { (group.label) }
				span class="ui-place-chev" { (icon("chevron-right")) }
			}
			ul class="ui-nav-sub" {
				@for item in &group.items {
					li {
						a href=(item.href) class="ui-nav-link" aria-current=[(current == Some(item.href.as_str())).then_some("page")] {
							span class="ui-nav-label" { (item.label) }
						}
					}
				}
			}
		}
	}
}

// --- the foot ---------------------------------------------------------------------------

/// The colour of the card's dot: every server answers, some do, none does, or there is none.
fn agent_dot(summary: &AgentSummary) -> &'static str {
	match (summary.connected, summary.total) {
		(_, 0) => "ui-dot ui-dot-neutral",
		(c, t) if c >= t => "ui-dot ui-dot-success",
		(0, _) => "ui-dot ui-dot-danger",
		_ => "ui-dot ui-dot-warning",
	}
}

/// "3 servers", or "2 of 3 servers connected" when not all answer.
fn agent_count(summary: &AgentSummary) -> String {
	let noun = if summary.total == 1 {
		"server"
	} else {
		"servers"
	};
	if summary.total == 0 {
		"No servers yet".to_owned()
	} else if summary.connected >= summary.total {
		format!("{} {noun}", summary.total)
	} else {
		format!(
			"{} of {} {noun} connected",
			summary.connected, summary.total
		)
	}
}

#[allow(clippy::cast_precision_loss, reason = "a figure to read")]
fn gigabytes(bytes: i64) -> String {
	format_value(Unit::Bytes, bytes as f64)
}

/// The team's servers at a glance, as a link to the servers page: how many answer, the memory
/// in use on them and the Podman they run. Only for someone who may read servers
/// (`ctx.agents` is `None` otherwise). Folded to the rail it is the dot alone, with the figures
/// in its tooltip.
fn server_card(ctx: &TeamCtx) -> Markup {
	let Some(summary) = &ctx.agents else {
		return html! {};
	};
	let podman = match (summary.podman_label(), summary.mode()) {
		(Some(version), Some(mode)) => Some(format!("{version} · {mode}")),
		(Some(version), None) => Some(version),
		(None, Some(mode)) => Some(format!("Podman · {mode}")),
		(None, None) => None,
	};
	let count = agent_count(summary);
	let memory = ctx
		.memory
		.map(|(used, total)| format!("{} of {}", gigabytes(used), gigabytes(total)));
	html! {
		a class="ui-agent-card" href={ "/teams/" (ctx.team.id) "/servers" } interestfor="agent-card-tip" {
			span class=(agent_dot(summary)) aria-hidden="true" {}
			span class="ui-agent-text" {
				span class="ui-agent-row" {
					span class="ui-agent-title" { (count) }
					@if let Some(memory) = &memory {
						span class="ui-agent-mem" { (memory) }
						span class="ui-visually-hidden" { " memory in use" }
					}
				}
				@if let Some((used, total)) = ctx.memory {
					progress class="ui-agent-bar" max=(total) value=(used) aria-hidden="true" {}
				}
				@if let Some(podman) = &podman {
					span class="ui-agent-line" { (podman) }
				}
			}
		}
		div id="agent-card-tip" popover="hint" class="ui-tip ui-tip-side" {
			(count)
			@if let Some(memory) = &memory { " · " (memory) " memory" }
			@if let Some(podman) = &podman { " · " (podman) }
		}
	}
}

/// `cw` for `chiko-web`, `bl` for `blog`.
fn letters(name: &str) -> String {
	let mut words = name
		.split(|c: char| !c.is_alphanumeric())
		.filter(|w| !w.is_empty());
	let out: String = match (words.next(), words.next()) {
		(Some(a), Some(b)) => a.chars().take(1).chain(b.chars().take(1)).collect(),
		(Some(a), None) => a.chars().take(2).collect(),
		_ => "?".to_owned(),
	};
	out.to_lowercase()
}

/// The worst state of a project's resources.
fn project_state(project: &NavProject) -> NavState {
	let has = |state| project.resources.iter().any(|r| r.state == state);
	if has(NavState::Failed) {
		NavState::Failed
	} else if has(NavState::Busy) {
		NavState::Busy
	} else {
		NavState::Quiet
	}
}

/// A letter per project to jump between them, marked when one needs a look, then "new
/// project" for someone who may create one.
fn project_letters(ctx: &TeamCtx) -> Markup {
	let here = ctx.scope.as_ref().map(|s| s.project.id);
	let mut shown: Vec<&NavProject> = ctx.nav.iter().take(LETTERS).collect();
	if let Some(mine) = ctx.nav.iter().find(|p| Some(p.id) == here)
		&& !shown.iter().any(|p| p.id == mine.id)
		&& let Some(last) = shown.last_mut()
	{
		*last = mine;
	}
	let can_create = ctx.perms.can(
		podkit_core::auth::permission::Action::Create,
		podkit_core::auth::permission::Resource::Project,
	);
	html! {
		ul class="ui-side-letters" aria-label="Projects" {
			@for project in shown {
				@let state = project_state(project);
				@let label = match state {
					NavState::Quiet => project.name.clone(),
					NavState::Busy => format!("{}, something is deploying", project.name),
					NavState::Failed => format!("{}, something failed", project.name),
				};
				li {
					a class="ui-side-letter" href=(apps::project_url(ctx.team.id, project.id)) title=(label)
						aria-label=(label) aria-current=[(Some(project.id) == here).then_some("true")] {
						(letters(&project.name))
						@if state == NavState::Failed {
							span class="ui-dot ui-dot-danger ui-side-letter-mark" aria-hidden="true" {}
						}
						@if state == NavState::Busy {
							span class="ui-dot ui-dot-progress ui-side-letter-mark" aria-hidden="true" {}
						}
					}
				}
			}
			@if can_create {
				li {
					a class="ui-side-letter ui-side-new" href={ "/teams/" (ctx.team.id) "/projects?new" } aria-label="New project" title="New project" {
						(icon("plus"))
					}
				}
			}
		}
	}
}

/// The sidebar. `place` replaces the team's places with an application's or the settings' own.
pub fn aside(ctx: &TeamCtx, place: Option<&Place>) -> Markup {
	let collapsed = super::sidebar_collapsed();
	let settings = nav::settings_entry(ctx);
	let in_settings = nav::location(ctx).is_some_and(|(_, settings)| settings);
	let mut tips = Tips(0);
	html! {
		aside id="side" class="ui-sidebar ui-vt-chrome" aria-label="Application" {
			div class="ui-side-top" {
				(brand(&format!("/teams/{}/projects", ctx.team.id)))
				(collapse_toggle(collapsed))
			}
			div class="ui-side-scroll" {
				@if let Some(place) = place {
					(place_head(place, &mut tips))
					(place_nav(place, &mut tips))
				} @else {
					(team_menu(ctx))
					(main_nav(ctx, &mut tips))
					(project_section(ctx, &mut tips))
				}
			}
			div class="ui-chrome-foot" {
				(server_card(ctx))
				div class="ui-side-foot" {
					(user_menu(ctx, "side-user-menu"))
					@if place.is_none() { (project_letters(ctx)) }
					a class="ui-icon-btn ui-side-settings" href=(settings.href) aria-label=(settings.label)
						title=(settings.label) aria-current=[in_settings.then_some("page")] {
						(icon(settings.icon))
					}
				}
			}
		}
	}
}

/// The bottom tab bar of a small screen.
pub fn tab_bar(ctx: &TeamCtx) -> Markup {
	let items = nav::tab_items(ctx);
	let current = nav::tab_current(ctx);
	html! {
		nav class="ui-tabbar" aria-label="Tabs" {
			ul class="ui-nav-list" {
				@for item in &items {
					li {
						a href=(item.href) class="ui-nav-link" aria-current=[(current.as_deref() == Some(item.href.as_str())).then_some("page")] {
							(icon(item.icon))
							span class="ui-nav-label" { (item.label) }
						}
					}
				}
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_project_gets_two_letters() {
		assert_eq!(letters("chiko-web"), "cw");
		assert_eq!(letters("Internal tools"), "it");
		assert_eq!(letters("blog"), "bl");
		assert_eq!(letters("--"), "?");
	}

	#[test]
	fn only_trouble_and_work_get_a_word() {
		assert_eq!(state_word(ResourceKind::Application, NavState::Quiet), None);
		assert_eq!(
			state_word(ResourceKind::Database, NavState::Busy),
			Some("Starting")
		);
		assert_eq!(
			state_word(ResourceKind::Stack, NavState::Busy),
			Some("Deploying")
		);
		assert_eq!(
			state_word(ResourceKind::Model, NavState::Failed),
			Some("Failed")
		);
	}
}
