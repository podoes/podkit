//! The signed-in frame around every team page: sidebar, header (search, bell, breadcrumbs),
//! the command palette, the phone's bars and flash messages. `layout::app_page` is the entry
//! point pages use; a page with a sidebar of its own uses [`place_page`].
//!
//! - `nav`: the list of places (one source for the sidebar, the phone's bars and the palette);
//! - `sidebar`: brand, navigation, the account menu and the tab bar; `resources` (favourites,
//!   the project in hand, recents) and `foot` (the live card, the project letters) are its
//!   parts that change by themselves, drawn for a `view` and re-rendered by `actions`;
//! - `header`: the search button, the bell, the short trail and the phone's strips;
//! - `palette`: the search dialog (results come from `pages::search`);
//! - `prefs`: the cookie the frame reads (flash).

use maud::{Markup, html};

use super::assets::SIDE_JS_HREF;
use super::components::discard_confirm;
use super::extract::TeamCtx;
use super::layout::{self, Crumb};

mod actions;
mod foot;
mod header;
pub mod nav;
mod palette;
mod prefs;
mod resources;
mod sidebar;
#[cfg(test)]
mod tests;
pub(crate) mod view;

pub use actions::router;
pub use header::theme_flip;
pub(super) use prefs::dismissed_deploy;
pub(super) use prefs::pending_flash;
pub(crate) use prefs::{MOTION, reduce_motion, sidebar_collapsed};
pub use prefs::{flash, scope};
pub use sidebar::{brand, state_mark};

/// A part of the site with a sidebar of its own (an application, the settings): the team's
/// places give way to this list, so there is one navigation at a time.
pub struct Place {
	/// The navigation's accessible name.
	pub label: &'static str,
	/// The way out: its label and address.
	pub back: (String, String),
	/// What the list is about, above it.
	pub head: Markup,
	/// On a phone, who the place is about, above its group pills. A place with one also lists
	/// the shown group's pages as one menu instead of a second row.
	pub phone_head: Option<Markup>,
	/// The pages listed directly.
	pub top: Vec<nav::NavItem>,
	/// The pages behind disclosures.
	pub groups: Vec<nav::PlaceGroup>,
	/// The address of the page the request is on.
	pub current: Option<String>,
}

/// The settings' sidebar, when the request is on a settings page.
fn settings_place(ctx: &TeamCtx) -> Option<Place> {
	let (current, true) = nav::location(ctx)? else {
		return None;
	};
	Some(Place {
		label: "Settings sections",
		back: (
			"Back to podkit".to_owned(),
			format!("/teams/{}/projects", ctx.team.id),
		),
		head: html! { p class="ui-side-title" { "Settings" } },
		phone_head: None,
		top: Vec::new(),
		groups: nav::settings_groups(ctx),
		current: Some(current),
	})
}

/// The page head additions for a shell page: hold the first paint until `<main>` is parsed,
/// so the cross-document view transition never fades to a half-built page.
fn head_extra() -> Markup {
	html! {
		link rel="expect" href="#main" blocking="render";
		script type="module" src=(*SIDE_JS_HREF) {}
	}
}

/// The sidebar's fold state is the client-only `_side` signal: the toggle and the `[` key flip
/// it, `data-class` puts the class on the shell (the server renders the same class from the
/// cookie, so nothing moves on load) and the effect keeps the cookie the server reads.
const SIDE_KEY: &str = "evt.key === '[' && !evt.ctrlKey && !evt.metaKey && !evt.altKey \
	&& !evt.target.closest('input,textarea,select,[contenteditable]') \
	&& !document.querySelector('dialog[open]') && ($_side = !$_side)";
const SIDE_COOKIE: &str = "document.cookie = 'sidebar=' + ($_side ? 'collapsed' : 'open') + '; path=/; max-age=31536000; samesite=lax'";

/// A team page: the frame around `body`. `breadcrumbs` run from the section down to the
/// current page; the shell adds the team (and, on a project's pages, the environment).
pub fn app_page(ctx: &TeamCtx, title: &str, breadcrumbs: &[Crumb<'_>], body: &Markup) -> Markup {
	frame(ctx, title, breadcrumbs, settings_place(ctx).as_ref(), body)
}

/// An application's Requests page sits after its Logs, wherever the caller's list has those.
fn with_requests(place: &Place) -> Option<Place> {
	if place.label != "Application sections" {
		return None;
	}
	let at = place.top.iter().position(|i| i.label == "Logs")?;
	let href = format!("{}/requests", place.top[at].href.strip_suffix("/logs")?);
	if place.top.iter().any(|i| i.href == href) {
		return None;
	}
	let mut top = place.top.clone();
	let mut requests = nav::item("Requests", href, "globe");
	requests.soon = true;
	top.insert(at + 1, requests);
	Some(Place {
		label: place.label,
		back: place.back.clone(),
		head: place.head.clone(),
		phone_head: place.phone_head.clone(),
		top,
		groups: place.groups.clone(),
		current: place.current.clone(),
	})
}

/// A team page inside `place`: the sidebar lists the place's pages.
pub fn place_page(
	ctx: &TeamCtx,
	title: &str,
	breadcrumbs: &[Crumb<'_>],
	place: &Place,
	body: &Markup,
) -> Markup {
	frame(ctx, title, breadcrumbs, Some(place), body)
}

fn frame(
	ctx: &TeamCtx,
	title: &str,
	breadcrumbs: &[Crumb<'_>],
	place: Option<&Place>,
	body: &Markup,
) -> Markup {
	let collapsed = sidebar_collapsed();
	let extended = place.and_then(with_requests);
	let place = extended.as_ref().or(place);
	let view = view::View::of_page(ctx, place.is_some());
	layout::document_with_head(
		title,
		&head_extra(),
		&html! {
			div class={ "ui-shell" @if collapsed { " ui-shell-collapsed" } }
				"data-signals"={ "{_side: " (collapsed) "}" } "data-class:ui-shell-collapsed"="$_side"
				"data-effect"=(SIDE_COOKIE) "data-on:keydown__window"=(SIDE_KEY) {
				a href="#main" class="ui-skip" { "Skip to content" }
				(sidebar::aside(ctx, place, &view))
				div class="ui-shell-main" {
					(header::bar(ctx, breadcrumbs))
					(header::crumb_row(ctx, breadcrumbs, place))
					(header::phone_nav(place))
					(header::phone_strip(ctx, &view))
					main id="main" tabindex="-1" class="ui-page" { (body) }
				}
				(foot::poll(ctx, &view))
				(sidebar::tab_bar(ctx))
				(palette::dialog(ctx))
				(discard_confirm())
			}
		},
	)
}
