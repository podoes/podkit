//! The floating sidebar and the phone's tab bar.
//!
//! The sidebar holds one navigation at a time: the team's places, with the favourites above
//! them and the project in hand below (`resources`), or, inside an application or the
//! settings, that place's own list ([`Place`]). Above 760 px CSS shows it beside the page;
//! below, it is a drawer the header's menu button opens, so nothing is out of reach on a
//! phone, and the tab bar holds the main places.

use chadcn::{Attributes, Id, Label};
use chadcn_components::sidebar::{NavFolder, NavGroup, NavItem as Link, Sidebar};
use maud::{Markup, Render, html};
use podkit_core::projects::nav::NavState;
use podkit_core::projects::overview::ResourceKind;

use super::Place;
use super::nav::{self, NavItem, PlaceGroup};
use super::view::View;
use super::{foot, resources};
use crate::components::{
	MENU_ITEM, MarkSize, dropdown_menu, icon, kbd, menu_label, menu_link, menu_separator, soon_tag,
	team_mark, user_avatar,
};
use crate::extract::TeamCtx;
use crate::theme::{self, Theme};

const USER_TRIGGER: &str = "ui-user-trigger";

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

/// Rail tooltips: every entry of the sidebar gets one (they only open while it is folded).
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

/// The sprite's icon, unless the entry has none.
fn mark(name: &str) -> Markup {
	if name.is_empty() {
		html! {}
	} else {
		icon(name)
	}
}

/// One place of the sidebar; `extra` sits at its end (a count, or "Soon").
fn link<'a>(item: &'a NavItem, current: bool, tips: &mut Tips, extra: &Markup) -> Link<'a> {
	let id = tips.next();
	let link = Link::new(item.label, &item.href)
		.mark(mark(item.icon))
		.badge(html! {
			(extra)
			@if item.soon { (soon_tag()) }
		})
		.actions(tip(&id, item.label))
		.attr("interestfor", &id);
	if current { link.current() } else { link }
}

/// The teams, then "New team" and the team's settings.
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
		@if ctx.can_create_team {
			(menu_link("/teams/new", &html! { (icon("plus")) "New team" }))
		}
		(menu_link(&format!("/teams/{}/settings", ctx.team.id), &html! { (icon("settings")) "Team settings" }))
	}
}

/// The signed-in person's avatar, opening their menu: the teams, Profile, the theme and Sign
/// out. With more than one team the button also says which one this is.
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
		(team_items(ctx))
		(menu_separator())
		(menu_link(&format!("/teams/{}/account", ctx.team.id), &html! { (icon("user")) "Profile" }))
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
	let label = if ctx.teams.len() > 1 {
		format!(
			"Account menu for {}, in team {}",
			ctx.user.name, ctx.team.name
		)
	} else {
		format!("Account menu for {}", ctx.user.name)
	};
	dropdown_menu(id, USER_TRIGGER, &label, &trigger, &items)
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

/// A figure beside a place that wants attention, said in words to a screen reader.
fn badge(count: i64, what: &str) -> Markup {
	html! {
		@if count > 0 {
			span class="ui-side-badge" {
				(count)
				span class="ui-visually-hidden" { " " (what) }
			}
		}
	}
}

/// Projects, Servers and the rest. Servers counts the ones that do not answer, Monitoring
/// what is down or failed; its pages are listed under it, so each can be found by its name.
pub fn main_nav(ctx: &TeamCtx, view: &View) -> Markup {
	let mut tips = Tips(0);
	let items = nav::main_items(ctx);
	let page = nav::location_of(ctx, &view.at)
		.filter(|(_, settings)| !settings)
		.map(|(href, _)| href);
	let current = page.as_deref().map(|href| nav::main_entry(ctx, href));
	// Inside a project its own name marks the place, not Projects as well.
	let projects = format!("/teams/{}/projects", ctx.team.id);
	let inside = view.at != projects && view.current_project(ctx).is_some();
	let current = current.filter(|href| !(inside && *href == projects));
	let away = ctx.agents.as_ref().map_or(0, |a| a.total - a.connected);
	let monitoring = items
		.iter()
		.find(|i| i.label == "Monitoring")
		.map(|item| PlaceGroup {
			label: item.label,
			icon: item.icon,
			items: nav::monitoring_items(ctx),
		});
	let mut group = NavGroup::new().attr("id", "side-places");
	for item in &items {
		let extra = match item.label {
			"Servers" => badge(away, "need attention"),
			"Monitoring" => badge(ctx.wrong.total(), "things wrong"),
			_ => html! {},
		};
		group = match &monitoring {
			Some(of) if item.label == "Monitoring" => {
				place_group(group, of, page.as_deref(), &mut tips, &extra)
			}
			_ => group.item(link(
				item,
				current.as_deref() == Some(item.href.as_str()),
				&mut tips,
				&extra,
			)),
		};
	}
	group.render()
}

/// The word beside a resource that wants attention; a quiet one has none.
pub fn state_word(kind: ResourceKind, state: NavState) -> Option<&'static str> {
	match (state, kind) {
		// A volume does not run: it is never busy.
		(NavState::Quiet, _)
		| (NavState::Busy, ResourceKind::Volume | ResourceKind::External | ResourceKind::Domain) => None,
		(NavState::Failed, _) => Some("Failed"),
		(NavState::Busy, ResourceKind::Application | ResourceKind::Stack) => Some("Deploying"),
		(NavState::Busy, ResourceKind::Database | ResourceKind::Model | ResourceKind::Bucket) => {
			Some("Starting")
		}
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

// --- a place of its own -----------------------------------------------------------------

/// The back link and what the place is about, above its list.
fn place_head(place: &Place, tips: &mut Tips) -> Markup {
	let id = tips.next();
	let (label, href) = &place.back;
	html! {
		(Link::new(label, href)
			.mark(icon("chevron-left"))
			.actions(tip(&id, label))
			.class("ui-side-back")
			.attr("interestfor", &id))
		div class="ui-side-head" { (place.head) }
	}
}

/// A group of pages added to `into`; `extra` sits beside its name. A group of one page is that
/// page's link: there is nothing to unfold. What the person opened stays open when the list is
/// patched. Folded to the rail, a group is one icon that opens its first page.
fn place_group<'a>(
	into: NavGroup<'a>,
	group: &'a PlaceGroup,
	current: Option<&str>,
	tips: &mut Tips,
	extra: &Markup,
) -> NavGroup<'a> {
	let is_current = |i: &NavItem| current == Some(i.href.as_str());
	let id = tips.next();
	match &group.items[..] {
		[] => into,
		[only] => {
			let link = Link::new(only.label, &only.href)
				.mark(icon(group.icon))
				.badge(html! {
					(extra)
					@if only.soon { (soon_tag()) }
				})
				.actions(tip(&id, only.label))
				.attr("interestfor", &id);
			into.item(if is_current(only) {
				link.current()
			} else {
				link
			})
		}
		[first, ..] => {
			let holds = group.items.iter().any(is_current);
			let rail = Link::new(group.label, &first.href)
				.mark(icon(group.icon))
				.badge(extra.clone())
				.actions(tip(&id, group.label))
				.class("ui-rail-only")
				.attr("interestfor", &id);
			let rail = if holds {
				rail.attr("aria-current", "true")
			} else {
				rail
			};
			let folder = group.items.iter().fold(
				NavFolder::new(Id::new(group.label), group.label)
					.mark(icon(group.icon))
					.badge(extra.clone())
					.uncounted()
					.listed_once()
					.open(holds)
					.class("ui-place-group")
					.attr("data-preserve-attr", "open"),
				|folder, item| {
					let link = Link::new(item.label, &item.href).badge(html! {
						@if item.soon { (soon_tag()) }
					});
					folder.item(if is_current(item) {
						link.current()
					} else {
						link
					})
				},
			);
			into.item(rail).folder(folder)
		}
	}
}

// --- the frame --------------------------------------------------------------------------

/// The sidebar. `place` replaces the team's places with an application's or the settings' own.
pub fn aside(ctx: &TeamCtx, place: Option<&Place>, view: &View) -> Markup {
	let collapsed = super::sidebar_collapsed();
	let settings = nav::settings_entry(ctx);
	let in_settings = nav::location(ctx).is_some_and(|(_, settings)| settings);
	let mut tips = Tips(0);
	let brand = brand(&format!("/teams/{}/projects", ctx.team.id));
	let header = html! {
		(brand)
		(collapse_toggle(collapsed))
	};
	let footer = html! {
		div class="ui-chrome-foot" {
			(foot::card(ctx, view))
			div class="ui-side-foot" {
				(user_menu(ctx, "side-user-menu"))
				@if place.is_none() { (foot::project_letters(ctx, view)) }
				a class="ui-icon-btn ui-side-settings" href=(settings.href) aria-label=(settings.label)
					title=(settings.label) aria-current=[in_settings.then_some("page")] {
					(icon(settings.icon))
				}
			}
		}
	};
	let Some(place) = place else {
		return Sidebar::new(Label("Primary"))
			.class("ui-sidebar ui-vt-chrome")
			.header(header)
			.lead(html! {
				(resources::favourites(ctx, view))
				(main_nav(ctx, view))
				(resources::project_section(ctx, view))
			})
			.footer(footer)
			.render();
	};
	let current = place.current.as_deref();
	let head = place_head(place, &mut tips);
	let mut sidebar = Sidebar::new(Label(place.label))
		.class("ui-sidebar ui-vt-chrome")
		.header(header)
		.lead(head)
		.footer(footer);
	if !place.top.is_empty() {
		sidebar = sidebar.group(place.top.iter().fold(NavGroup::new(), |group, item| {
			let is_current = current == Some(item.href.as_str());
			group.item(link(item, is_current, &mut tips, &html! {}))
		}));
	}
	let groups = place
		.groups
		.iter()
		.fold(NavGroup::new().class("ui-place-groups"), |list, group| {
			place_group(list, group, current, &mut tips, &html! {})
		});
	sidebar.group(groups).render()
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
