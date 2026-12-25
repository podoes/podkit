//! The page frame: the bare HTML document, and the signed-in shell (see `ui::shell`).

use maud::{DOCTYPE, Markup, Render, html};

use super::assets::{
	APPLE_TOUCH_ICON_HREF, FAVICON_PNG_HREF, FAVICON_SVG_HREF, FEEDBACK_JS_HREF, FONT_DISPLAY_HREF,
	FONT_MONO_HREF, FONT_SANS_HREF, NAV_JS_HREF, PAGE_JS_HREF, PODKIT_JS_HREF,
};
use super::components::{BUTTON_OUTLINE, icon, toast, toast_region, toast_region_with};
use super::components::{page_head_parts, signal_error};
use super::extract::TeamCtx;
use super::pages::project_url;
use super::{APP_CSS_HREF, DATASTAR_PATH, shell, theme};
use podkit_core::projects::Project;

/// One breadcrumb: a label and, for every crumb but the last, where it links.
pub type Crumb<'a> = (&'a str, Option<String>);

/// The snapshot signal that two save bars of `page` both use, if any. The second bar would
/// compare its fields with the first form's snapshot and always report changes.
#[cfg(debug_assertions)]
fn shared_snapshot(page: &str) -> Option<&str> {
	let mut seen = std::collections::HashSet::new();
	page.split("data-save-bar data-signals=\"{")
		.skip(1)
		.filter_map(|rest| rest.split_once(':').map(|(name, _)| name))
		.find(|name| !seen.insert(*name))
}

/// A complete HTML document with no chrome (login page, error fallback).
pub fn document(title: &str, body: &Markup) -> Markup {
	document_with_head(title, &html! {}, body)
}

/// A document with extra elements in `<head>`.
pub fn document_with_head(title: &str, head: &Markup, body: &Markup) -> Markup {
	// Every page passes here, so every page test checks that its save bars do not collide.
	#[cfg(debug_assertions)]
	if let Some(signal) = shared_snapshot(&body.0) {
		panic!("two save bars of one page share the snapshot signal {signal}: use save_bar_in");
	}
	let theme = theme::current();
	html! {
		(DOCTYPE)
		// `data-motion` is the person's own "Reduce motion": the stylesheet and nav.js read it.
		html lang="en" class=[theme.html_class()] data-motion=[crate::shell::reduce_motion().then_some("reduce")] {
			head {
				meta charset="utf-8";
				meta name="viewport" content="width=device-width, initial-scale=1";
				meta name="color-scheme" content=(theme.color_scheme());
				@if cfg!(debug_assertions) {
					// Lets `page.js` honor `?nofeature=` (forces its fallbacks) in a debug build only.
					meta name="podkit-debug" content="1";
				}
				title { (title) " · podkit" }
				link rel="icon" type="image/svg+xml" href=(*FAVICON_SVG_HREF);
				link rel="icon" type="image/png" sizes="32x32" href=(*FAVICON_PNG_HREF);
				link rel="apple-touch-icon" href=(*APPLE_TOUCH_ICON_HREF);
				link rel="preload" href=(FONT_SANS_HREF) "as"="font" type="font/woff2" crossorigin;
				link rel="preload" href=(FONT_MONO_HREF) "as"="font" type="font/woff2" crossorigin;
				link rel="preload" href=(FONT_DISPLAY_HREF) "as"="font" type="font/woff2" crossorigin;
				link rel="stylesheet" href=(*APP_CSS_HREF);
				(head)
				// Before Datastar: it wraps the `fetch` of Datastar's first requests.
				script type="module" src=(*FEEDBACK_JS_HREF) {}
				script type="module" src=(DATASTAR_PATH) {}
				script type="module" src=(*PODKIT_JS_HREF) {}
				script type="module" src=(*PAGE_JS_HREF) {}
				script type="module" src=(*NAV_JS_HREF) {}
			}
			body class="min-h-screen font-sans" {
				(body)
				@if let Some(flash) = flash_toast() {
					(toast_region_with(&flash))
				} @else {
					(toast_region())
				}
			}
		}
	}
}

/// The message an action left for this page, as a toast. `feedback.js` treats it as any other.
fn flash_toast() -> Option<Markup> {
	let flash = shell::pending_flash()?;
	Some(toast(flash.tone, &flash.message, None))
}

/// Shows the `_error` signal that action handlers patch on failure.
pub fn form_error() -> Markup {
	signal_error("_error")
}

/// The `_error` signal as a banner, for the sign-in and sign-up forms: the error sits above
/// the button, with the icon that says "error" without color.
pub fn form_banner() -> Markup {
	html! {
		div class="ui-banner" role="alert" "data-show"="$_error" style="display: none" {
			(icon("circle-alert"))
			span class="ui-banner-body" "data-text"="$_error" {}
		}
	}
}

/// A page on its own, with no sidebar: sign-in, sign-up, password reset. The brand and what
/// podkit is on one side, `card` on the other; a narrow screen keeps only the brand above the
/// card. `signals` is the page's initial Datastar signals, if it has a form.
pub fn auth_page(title: &str, signals: Option<&str>, card: &Markup) -> Markup {
	document(
		title,
		&html! {
			main id="main" class="ui-auth" data-signals=[signals] {
				div class="ui-auth-aside" {
					(shell::brand("/"))
					div class="ui-auth-pitch" {
						p class="ui-auth-claim" { "Your apps, on your own servers, on Podman." }
						p { "A small PaaS for homelabs and small servers. The control plane idles at about 13 MB." }
					}
					p class="ui-auth-by" { "podkit " (env!("CARGO_PKG_VERSION")) " · by podoes · AGPL" }
				}
				div class="ui-auth-side" {
					section class="ui-auth-card" aria-labelledby="auth-t" {
						(card)
					}
					div class="ui-auth-theme" { (shell::theme_flip()) }
				}
			}
		},
	)
}

fn sign_out() -> Markup {
	html! {
		form method="post" action="/logout" {
			button type="submit" class=(BUTTON_OUTLINE) { "Sign out" }
		}
	}
}

/// A signed-in page with no team: the brand, the user and Sign out above a page.
pub fn bare_page(user: Option<&str>, title: &str, body: &Markup) -> Markup {
	document(
		title,
		&html! {
			header class="ui-bar ui-bar-bare" {
				(shell::brand("/"))
				div class="ui-bar-actions" {
					@if let Some(name) = user {
						span class="ui-bar-user" { (name) }
					}
					(shell::theme_flip())
					@if user.is_some() { (sign_out()) }
				}
			}
			main id="main" tabindex="-1" class="ui-page ui-page-bare" { (body) }
		},
	)
}

/// A signed-in team page: the shell (sidebar, header, palette) around `body`.
/// `breadcrumbs` run from the section down to the current page.
pub fn app_page(ctx: &TeamCtx, title: &str, breadcrumbs: &[Crumb<'_>], body: &Markup) -> Markup {
	shell::app_page(ctx, title, breadcrumbs, body)
}

/// The trail of a page inside a project: Projects, the project, then `rest`, whose last
/// crumb is the current page and has no link.
pub fn crumbs<'a>(
	ctx: &TeamCtx,
	project: &'a Project,
	rest: impl IntoIterator<Item = Crumb<'a>>,
) -> Vec<Crumb<'a>> {
	let mut trail = vec![
		("Projects", Some(format!("/teams/{}/projects", ctx.team.id))),
		(
			project.name.as_str(),
			Some(project_url(ctx.team.id, project.id)),
		),
	];
	trail.extend(rest);
	trail
}

/// A team page that starts with a head: the title, the sentence under it and its actions,
/// then the body, inside the signed-in shell.
///
/// ```ignore
/// Ok(Page::new("Registries").description("…").actions(button).body(html! { … }).render(&ctx))
/// ```
#[must_use]
pub struct Page<'a> {
	title: &'a str,
	heading: Option<&'a str>,
	eyebrow: Option<Markup>,
	description: Option<Markup>,
	actions: Option<Markup>,
	lone_action: Option<Markup>,
	crumbs: Option<Vec<Crumb<'a>>>,
	class: &'static str,
	signals: Option<String>,
	on_close: Option<&'static str>,
	body: Markup,
}

impl<'a> Page<'a> {
	/// `title` names the browser tab, the `<h1>` and, without [`Page::crumbs`], the trail.
	pub fn new(title: &'a str) -> Self {
		Self {
			title,
			heading: None,
			eyebrow: None,
			description: None,
			actions: None,
			lone_action: None,
			crumbs: None,
			class: "ui-page-body",
			signals: None,
			on_close: None,
			body: html! {},
		}
	}

	/// The `<h1>`, when it says more than the title.
	pub fn heading(mut self, heading: &'a str) -> Self {
		self.heading = Some(heading);
		self
	}

	/// The small line above the `<h1>`: what the page belongs to.
	pub fn eyebrow(mut self, eyebrow: impl Render) -> Self {
		self.eyebrow = Some(eyebrow.render());
		self
	}

	/// The sentence under the `<h1>`.
	pub fn description(mut self, description: impl Render) -> Self {
		self.description = Some(description.render());
		self
	}

	/// The buttons on the title's line; `None` for a person who may do nothing here.
	pub fn actions(mut self, actions: impl Into<Option<Markup>>) -> Self {
		self.actions = actions.into();
		self
	}

	/// One button placed in the head as it is, without the row that holds several.
	pub fn lone_action(mut self, action: impl Into<Option<Markup>>) -> Self {
		self.lone_action = action.into();
		self
	}

	/// The trail, when it is more than the title; see [`crumbs`].
	pub fn crumbs(mut self, crumbs: Vec<Crumb<'a>>) -> Self {
		self.crumbs = Some(crumbs);
		self
	}

	/// The classes of the page's frame, instead of `ui-page-body`.
	pub fn class(mut self, class: &'static str) -> Self {
		self.class = class;
		self
	}

	/// The page's initial Datastar signals.
	pub fn signals(mut self, signals: impl Into<String>) -> Self {
		self.signals = Some(signals.into());
		self
	}

	/// What runs when a dialog of the page closes, e.g. forgetting a typed password.
	pub fn on_close(mut self, js: &'static str) -> Self {
		self.on_close = Some(js);
		self
	}

	/// What comes after the head.
	pub fn body(mut self, body: Markup) -> Self {
		self.body = body;
		self
	}

	pub fn render(self, ctx: &TeamCtx) -> Markup {
		let head = page_head_parts(
			self.eyebrow.as_ref(),
			self.heading.unwrap_or(self.title),
			self.description.as_ref(),
			self.actions.as_ref(),
			self.lone_action.as_ref(),
		);
		let body = html! {
			div class=(self.class) "data-signals"=[self.signals] "data-on:close__capture"=[self.on_close] {
				(head)
				(self.body)
			}
		};
		let trail = self.crumbs.unwrap_or_else(|| vec![(self.title, None)]);
		app_page(ctx, self.title, &trail, &body)
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::components::{save_bar, save_bar_in};

	#[test]
	fn two_bars_with_one_snapshot_are_found() {
		let two = |a: Markup, b: Markup| [a.into_string(), b.into_string()].concat();
		assert_eq!(
			shared_snapshot(&two(save_bar(&["a"]), save_bar(&["b"]))),
			Some("_initial")
		);
		assert_eq!(
			shared_snapshot(&two(save_bar_in("x", &["a"]), save_bar_in("y", &["b"]))),
			None
		);
		assert_eq!(shared_snapshot(&save_bar(&["a"]).into_string()), None);
	}

	#[test]
	#[should_panic(expected = "share the snapshot")]
	fn a_page_with_two_such_bars_does_not_render() {
		let _ = document("x", &html! { (save_bar(&["a"])) (save_bar(&["b"])) });
	}
}
