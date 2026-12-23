//! The strip above the page: search, the bell and, on a phone, the way back, the page's name
//! and the menu button that opens the sidebar as a drawer. Under it, where a page sits deeper
//! than the sidebar says, a short trail.
//!
//! The trail is decided here from the caller's breadcrumbs, so pages pass them as they are:
//! a top-level page, an application and a settings page show none; a page inside a project
//! shows "Projects / project / environment"; a server shows the way back to Servers; any
//! other deeper page shows the crumbs it passed.

use maud::{Markup, html};

use super::Place;
use super::foot;
use super::nav::{self, NavItem};
use super::view::{self, View};
use crate::components::{
	MENU_ITEM, MarkSize, bell, dialog_open_button, dropdown_menu, icon, kbd, soon_tag, team_mark,
};
use crate::extract::TeamCtx;
use crate::layout::Crumb;

const SEARCH_BUTTON: &str = "ui-search";

/// A step of the trail: its label and, unless it is where the page is, its address.
type Step = (String, Option<String>);

fn projects_url(ctx: &TeamCtx) -> String {
	format!("/teams/{}/projects", ctx.team.id)
}

/// The steps to show over the page; none when the sidebar already says where one is.
fn trail(ctx: &TeamCtx, crumbs: &[Crumb<'_>], place: Option<&Place>) -> Vec<Step> {
	let given = || -> Vec<Step> {
		if crumbs.len() < 2 {
			return Vec::new();
		}
		crumbs
			.iter()
			.map(|(label, href)| ((*label).to_owned(), href.clone()))
			.collect()
	};
	if let Some(place) = place {
		// A settings page is in the sidebar; only a page below one needs the way back up.
		let below = place.label == "Settings sections"
			&& place.current.as_deref() != Some(ctx.path.as_str());
		return if below { given() } else { Vec::new() };
	}
	let servers = format!("/teams/{}/servers", ctx.team.id);
	if ctx
		.path
		.strip_prefix(&servers)
		.and_then(|rest| rest.strip_prefix('/'))
		.is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
	{
		return vec![("Servers".to_owned(), Some(servers))];
	}
	let Some(scope) = &ctx.scope else {
		// A tab of its section, which the tab row already places.
		if [
			"/models/mcp",
			"/infrastructure/networks",
			"/infrastructure/firewall",
		]
		.iter()
		.any(|tab| ctx.path.ends_with(tab))
		{
			return Vec::new();
		}
		return given();
	};
	let project = format!("{}/{}", projects_url(ctx), scope.project.id);
	let environment = format!("{project}/{}", scope.environment.slug);
	// The project page names itself, and switches environment in its own head.
	let own = ctx.path == project
		|| ctx.path == format!("{project}/canvas")
		|| scope
			.environments
			.iter()
			.any(|e| ctx.path == format!("{project}/{}", e.slug));
	if own {
		return Vec::new();
	}
	vec![
		("Projects".to_owned(), Some(projects_url(ctx))),
		(scope.project.name.clone(), Some(project)),
		(scope.environment.name.clone(), Some(environment)),
	]
}

/// The trail under the header. A single step is a way back and says so with a chevron.
pub fn crumb_row(ctx: &TeamCtx, crumbs: &[Crumb<'_>], place: Option<&Place>) -> Markup {
	let steps = trail(ctx, crumbs, place);
	let back = steps.len() == 1;
	html! {
		@if !steps.is_empty() {
			div class="ui-crumbrow" {
				nav aria-label="Breadcrumb" class="ui-crumbs" {
					ol {
						@for (label, href) in &steps {
							li class="ui-crumb" {
								@if let Some(href) = href {
									a href=(href) class="ui-crumb-link" {
										@if back { (icon("chevron-left")) }
										(label)
									}
								} @else {
									span class="ui-crumb-current" aria-current="page" { (label) }
								}
							}
						}
					}
				}
			}
		}
	}
}

/// The header: search and the bell; on a phone also the way back (or the team's mark), the
/// page's name and the menu button.
pub fn bar(ctx: &TeamCtx, crumbs: &[Crumb<'_>]) -> Markup {
	// The page above this one, for the phone's back button.
	let up = crumbs.iter().rev().find_map(|(label, href)| {
		// A crumb that names the page itself leads nowhere.
		Some((*label, href.as_deref().filter(|h| *h != ctx.path)?))
	});
	let title = crumbs
		.last()
		.map_or(ctx.team.name.as_str(), |(label, _)| label);
	html! {
		header class="ui-bar ui-vt-header" {
			@if let Some((label, href)) = up {
				a class="ui-icon-btn ui-bar-back" href=(href) aria-label={ "Back to " (label) } { (icon("chevron-left")) }
			} @else {
				a class="ui-bar-back" href=(projects_url(ctx)) aria-label={ (ctx.team.name) " projects" } {
					(team_mark(&ctx.team, MarkSize::Medium))
				}
			}
			p class="ui-bar-title" aria-hidden="true" { (title) }
			(dialog_open_button("palette", SEARCH_BUTTON, &html! {
				(icon("search"))
				span class="ui-search-label" { "Search apps, logs, settings" }
				span class="ui-search-kbd" aria-hidden="true" { (kbd("Ctrl K")) }
			}))
			div class="ui-bar-actions" {
				(bell(ctx.team.id.0, ctx.unread))
				button type="button" class="ui-icon-btn ui-bar-menu" aria-label="Menu" command="toggle-popover" commandfor="side" {
					(icon("menu"))
				}
			}
		}
	}
}

/// What a phone shows over Projects, Templates and Sandboxes from the sidebar it has no room
/// for: those three places, the favourites and the deployment in flight. Elsewhere it is
/// empty, and all of it is in the drawer.
pub fn phone_strip(ctx: &TeamCtx, view: &View) -> Markup {
	let base = format!("/teams/{}", ctx.team.id);
	// Only their own front pages: a page deeper in has its own header to show.
	let front = ["projects", "templates", "presets", "sandboxes"]
		.iter()
		.any(|p| view.at == format!("{base}/{p}"));
	let pills: Vec<NavItem> = nav::main_items(ctx)
		.into_iter()
		.filter(|i| ["Projects", "Templates", "Sandboxes"].contains(&i.label))
		.collect();
	let index = view::index(ctx);
	let favourites: Vec<_> = ctx
		.side
		.favourites
		.iter()
		.filter_map(|r| index.get(r))
		.collect();
	html! {
		div id="side-phone" class="ui-side-phone" {
			@if !view.place && front {
				nav class="ui-phone-places" aria-label="Places" {
					@for item in &pills {
						a class="ui-pill" href=(item.href) aria-current=[nav::is_on(&view.at, &item.href).then_some("page")] {
							(item.label)
							@if item.soon { (soon_tag()) }
						}
					}
				}
				@if !favourites.is_empty() {
					ul class="ui-phone-favs" aria-label="Favourites" {
						@for (project, resource) in &favourites {
							li {
								a href=(view::resource_url(ctx, project, resource)) {
									(resource.name)
									(super::sidebar::state_mark(resource.kind, resource.state))
								}
							}
						}
					}
				}
				@if let Some(deploy) = &ctx.live {
					(foot::deploy_card(ctx, view, deploy))
				}
			}
		}
	}
}

/// The phone's version of a place's sidebar: a row of group pills, then the pages of the group
/// being shown, as a row or (see [`Place::phone_head`]) a menu.
pub fn phone_nav(place: Option<&Place>) -> Markup {
	let Some(place) = place else {
		return html! {};
	};
	let (top, groups, current) = (&place.top[..], &place.groups[..], place.current.as_deref());
	let holds = |items: &[NavItem]| items.iter().any(|i| current == Some(i.href.as_str()));
	let shown = groups.iter().find(|g| holds(&g.items));
	let items = shown.map_or(top, |g| &g.items[..]);
	let head = place.phone_head.as_ref();
	let is_current = |i: &NavItem| current == Some(i.href.as_str());
	html! {
		nav class="ui-placenav" aria-label=(place.label) {
			@if let Some(head) = head { (head) }
			@if !groups.is_empty() {
				ul {
					@if let Some(first) = top.first() {
						li { a class="ui-pill" href=(first.href) aria-current=[shown.is_none().then_some("true")] { "Run" } }
					}
					@for group in groups {
						@if let Some(first) = group.items.first() {
							li {
								a class="ui-pill" href=(first.href) aria-current=[shown.is_some_and(|g| g.label == group.label).then_some("true")] {
									// The phone frame's word for an application's settings.
									@if head.is_some() && group.label == "Settings" { "Configure" } @else { (group.label) }
								}
							}
						}
					}
				}
			}
			@if head.is_some() {
				(dropdown_menu(
					"phone-pages",
					"ui-placenav-select",
					"Page of this application",
					&html! {
						span { (items.iter().find(|i| is_current(i)).map_or("Pages", |i| i.label)) }
						(icon("chevron-down"))
					},
					&html! {
						@for item in items {
							a href=(item.href) class=(MENU_ITEM) aria-current=[is_current(item).then_some("page")] { (item.label) }
						}
					},
				))
			} @else {
				ul class="ui-placenav-links" {
					@for item in items {
						li {
							a href=(item.href) aria-current=[is_current(item).then_some("page")] { (item.label) }
						}
					}
				}
			}
		}
	}
}

/// One button that turns the theme to the other one, on the pages with no account menu. A
/// form posting to `/theme`, so it works without script. Both buttons are in the page and CSS
/// shows the one that applies: the sun (go light) while the page is dark, the moon (go dark)
/// while it is light, whether the page follows the system or the user chose.
pub fn theme_flip() -> Markup {
	html! {
		form method="post" action="/theme" class="contents" {
			button type="submit" name="theme" value="light" class="ui-icon-btn ui-only-dark" aria-label="Switch to the light theme" {
				(icon("sun"))
			}
			button type="submit" name="theme" value="dark" class="ui-icon-btn ui-only-light" aria-label="Switch to the dark theme" {
				(icon("moon"))
			}
		}
	}
}
