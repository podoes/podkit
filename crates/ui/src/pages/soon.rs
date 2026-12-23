//! The frame shared by the designed pages of features that have no backend yet (storage
//! buckets, external resources, sandboxes): the checks they make, their head and the sheet
//! that connects an application to a resource. None of them has a handler that changes
//! anything, and nothing on them is invented: names of variables and columns describe what
//! will be there, values do not appear.

use maud::{Markup, html};

use crate::components::{
	CHECKBOX, INPUT, LABEL, SELECT, Size, Variant, button_class, card, card_content, card_section,
	icon, later_controls, later_notice,
};
use crate::error;
use crate::extract::TeamCtx;
use crate::layout::{Crumb, app_page};
use axum::response::Response;
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::environments::{self, Environment};
use podkit_core::error::ServerError;
use podkit_core::ids::{ProjectId, TeamId};
use podkit_core::projects::{self, Project};
use podkit_core::state::AppState;

/// The project and environment a page is about.
pub struct InEnv {
	pub project: Project,
	pub env: Environment,
}

impl InEnv {
	/// The environment `slug` of the team's `project`, for a caller who may do `action` on
	/// `resource`. Anything of another team or project is not found.
	pub async fn load(
		s: &AppState,
		ctx: &TeamCtx,
		project: ProjectId,
		slug: &str,
		(action, resource): (Action, Resource),
	) -> Result<Self, Response> {
		let fail = |e: ServerError| error::page(ctx, &e);
		let project = projects::service::find(&s.db, ctx.user.id, ctx.team.id, project)
			.await
			.map_err(fail)?;
		let env = environments::service::list(&s.db, ctx.user.id, ctx.team.id, project.id)
			.await
			.map_err(fail)?
			.into_iter()
			.find(|e| e.slug == slug)
			.ok_or_else(|| fail(ServerError::EnvironmentNotFound))?;
		if !ctx.perms.can(action, resource) {
			return Err(fail(ServerError::Forbidden));
		}
		Ok(Self { project, env })
	}

	/// The environment's page.
	pub fn url(&self, team: TeamId) -> String {
		format!(
			"/teams/{team}/projects/{}/{}",
			self.project.id, self.env.slug
		)
	}

	/// `body` in the shell, under Projects / project / `last`.
	pub fn page(&self, ctx: &TeamCtx, title: &str, last: &str, body: &Markup) -> Markup {
		let crumbs: Vec<Crumb<'_>> = vec![
			("Projects", Some(format!("/teams/{}/projects", ctx.team.id))),
			(self.project.name.as_str(), Some(self.url(ctx.team.id))),
			(last, None),
		];
		app_page(ctx, title, &crumbs, body)
	}
}

/// A resource's head: its mark, what kind of thing it is, the name, a line about it and its
/// actions.
pub fn head(
	mark: &Markup,
	kind: &str,
	title: &str,
	sub: &Markup,
	actions: Option<&Markup>,
) -> Markup {
	html! {
		header class="ui-later-head" {
			span class="ui-later-mark" aria-hidden="true" { (mark) }
			div class="ui-later-head-id" {
				p class="ui-later-kind" { (kind) }
				h1 { (title) }
				p class="ui-later-sub" { (sub) }
			}
			@if let Some(actions) = actions { div class="ui-later-acts" { (actions) } }
		}
	}
}

/// A card with a heading and a body.
pub fn section(title: &str, sub: Option<&str>, body: &Markup) -> Markup {
	card(&html! {
		(card_section(title, sub, None))
		(card_content(body))
	})
}

/// The create forms of the design: one card in the middle of the page. `form` is inert;
/// `cancel` stays a working link beside the disabled `submit`.
pub fn create_sheet(
	icon_name: &str,
	title: &str,
	notice: &Markup,
	form: &Markup,
	cancel: &str,
	submit: &str,
	after: &Markup,
) -> Markup {
	html! {
		div class="ui-later-sheet" {
			(notice)
			(card(&html! {
				div class="ui-card-b" {
					div class="ui-later-title" {
						span class="ui-later-mark" aria-hidden="true" { (icon(icon_name)) }
						h1 { (title) }
					}
					(later_controls("create-form", form))
					div class="ui-later-foot" {
						a class=(button_class(Variant::Outline, Size::Md)) href=(cancel) { "Cancel" }
						(later_controls("create-submit", &html! {
							button type="button" class=(button_class(Variant::Default, Size::Md)) { (submit) }
						}))
					}
				}
			}))
			(after)
		}
	}
}

/// What the sheet that connects an application to a resource offers.
pub struct Wiring<'a> {
	/// "bucket" or "external resource".
	/// The article that goes before `what`.
	pub article: &'a str,
	pub what: &'a str,
	/// Each variable the resource gives and the name the application gets by default.
	pub variables: &'a [(&'a str, &'a str)],
	/// What to show in the empty prefix field.
	pub prefix_example: &'a str,
}

/// The "connect an application" page of a later resource.
pub fn wiring(wiring: &Wiring<'_>, cancel: &str) -> Markup {
	let what = wiring.what;
	let form = html! {
		label class=(LABEL) {
			"Application"
			select class=(SELECT) {
				button type="button" { selectedcontent {} }
				option { "Choose an application" }
			}
		}
		label class=(LABEL) {
			"Prefix"
			input class={ (INPUT) " font-mono" } type="text" placeholder=(wiring.prefix_example);
			span class="ui-hint" { "Added to every name below." }
		}
		div class="ui-later-vars" role="group" aria-label="Variables to hand over" {
			div class="ui-later-var ui-later-var-head" aria-hidden="true" {
				span {}
				span { "From the " (what) }
				span { "Name in the application" }
			}
			@for (from, to) in wiring.variables {
				div class="ui-later-var" {
					input type="checkbox" class=(CHECKBOX) checked aria-label={ "Hand over " (from) };
					code { (from) }
					input class={ (INPUT) " font-mono" } type="text" value=(to) aria-label={ "Name of " (from) " in the application" };
				}
			}
		}
	};
	html! {
		div class="ui-later-sheet ui-later-sheet-wide" {
			header class="ui-page-head" {
				div class="ui-page-title" {
					h1 { "Connect an application" }
					p class="ui-lede" {
						"Pick what an application gets from the " (what) ". It redeploys when you apply."
					}
				}
			}
			(later_notice(
				&format!("You will connect an application to {} {what} here, and it will get the variables as live references instead of copies.", wiring.article),
				Some(&html! { "open the application's Variables page and add the values there." }),
			))
			(section("Variables", None, &html! {
				(later_controls("wire-form", &form))
				div class="ui-later-foot" {
					a class=(button_class(Variant::Outline, Size::Md)) href=(cancel) { "Cancel" }
					(later_controls("wire-apply", &html! {
						button type="button" class=(button_class(Variant::Default, Size::Md)) { "Apply now" }
					}))
				}
			}))
		}
	}
}

#[cfg(test)]
pub mod tests {
	//! What every page of a later feature has to hold.

	use crate::testing::page_main;

	/// The page says it is not there yet, has no action of any kind, and every control of it
	/// sits in a disabled fieldset.
	pub fn assert_inert(body: &str) {
		let main = page_main(body);
		assert!(main.contains("Coming later"), "{main}");
		for action in ["@post", "@put", "@patch", "@delete", "data-on:", "<form"] {
			assert!(!main.contains(action), "{action} in {main}");
		}
		let mut outside = String::new();
		let mut rest: &str = main;
		while let Some(open) = rest.find("<fieldset class=\"ui-later-set\"") {
			outside.push_str(&rest[..open]);
			let set = &rest[open..];
			assert!(
				set.split('>').next().unwrap().contains("disabled"),
				"{main}"
			);
			// Fieldsets nest (radio cards are one), so find the end that closes this one.
			let mut depth = 0;
			let end = set
				.match_indices("fieldset")
				.find_map(|(at, _)| {
					if set[..at].ends_with("</") {
						depth -= 1;
					} else if set[..at].ends_with('<') {
						depth += 1;
					}
					(depth == 0).then_some(at + "fieldset>".len())
				})
				.expect("closed");
			rest = &set[end..];
		}
		outside.push_str(rest);
		for control in ["<button", "<input", "<select", "<textarea"] {
			assert!(!outside.contains(control), "enabled {control} in {outside}");
		}
	}
}
