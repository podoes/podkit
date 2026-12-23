//! Designed pages that have no backend yet: team policies. They draw the finished layout with the coming-later kit, so people can see what is
//! planned and cannot take any of it for working: no handler, no link to an action, no sample
//! data. The routes check membership like their siblings do (`TeamCtx`).

use axum::Router;
use axum::routing::get;
use maud::{Markup, html};

use super::frame::{head, settings_body_with, settings_crumbs};
use crate::components::{
	BannerKind, card, card_content, card_heading, later_notice, notice, soon_tag,
};
use crate::extract::TeamCtx;
use crate::layout::app_page;
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new().route("/teams/{team_id}/settings/policies", get(policies))
}

fn page(ctx: &TeamCtx, content: &Markup) -> Markup {
	let (title, lede) = head(ctx);
	app_page(
		ctx,
		title,
		&settings_crumbs(ctx, title),
		&settings_body_with(title, &lede, None, content),
	)
}

/// What a rule will do, one row each. These are the planned rules, not the team's: nothing
/// here is enforced, and the state says so.
const RULES: [(&str, &str); 5] = [
	(
		"no_public_database_ports",
		"Databases are never published on a host port.",
	),
	("allowed_registries", "Images only from a list you keep."),
	(
		"require_access_rules_on_public_apps",
		"A public app needs an access rule or an IP list.",
	),
	("max_replicas", "No app above a number of replicas you set."),
	(
		"sandbox_full_egress",
		"Sandboxes may not have full egress without an Owner.",
	),
];

async fn policies(ctx: TeamCtx) -> Markup {
	let content = html! {
		(later_notice("Policies are rules every project in the team follows. None of these is enforced yet: nothing you do is blocked by them.", None))
		(card(&html! {
			(card_heading("Planned rules", None))
			div class="ui-table-wrap" {
				table class="ui-table" {
					caption class="ui-visually-hidden" { "Planned rules, none of them enforced" }
					thead { tr { th scope="col" { "Rule" } th scope="col" { "State" } } }
					tbody {
						@for (name, what) in RULES {
							tr {
								th scope="row" class="ui-rule" { code { (name) } small { (what) } }
								td data-label="State" { "Not enforced " (soon_tag()) }
							}
						}
					}
				}
			}
		}))
		(card(&html! {
			(card_heading("How a blocked deploy will read", Some("An example of the message, shown where you create the thing. It is not a real block.")))
			(card_content(&html! {
				(notice(
					BannerKind::Info,
					&html! {
						p { strong { "Can't deploy this image" } }
						p {
							"Blocked by team policy " strong { "allowed_registries" }
							": the image's registry is not on the list. Ask an Owner to add it, or push the image to a registry that is."
						}
					},
					None,
				))
				p class="ui-hint" {
					"A rule set by the podkit administrator will say so, and a team cannot loosen it."
				}
			}))
		}))
	};
	page(&ctx, &content)
}

#[cfg(test)]
mod tests {
	use axum::http::StatusCode;

	use crate::testing::{assert_contains, assert_not_contains, get_html, page_main, ui_session};
	use crate::tests::{PgPool, app, db_test};

	#[db_test(migrator = "podkit_core::db::MIGRATOR")]
	async fn the_planned_pages_are_for_members_and_offer_nothing_that_works(db: PgPool) {
		let app = app(db).await;
		let (alice, team) = ui_session(&app, "alice").await;
		let (bob, _) = ui_session(&app, "bob").await;
		let url = format!("/teams/{team}/settings/policies");
		let (status, _, body) = get_html(&app, &url, Some(&alice)).await;
		assert_eq!(status, StatusCode::OK, "{url}");
		let main = page_main(&body);
		assert_contains(main, "Coming later");
		// No form posts and no action is wired, so nothing can look as if it saved.
		assert_not_contains(main, "@post(");
		assert_not_contains(main, "method=\"post\"");

		let (status, _, _) = get_html(&app, &url, Some(&bob)).await;
		assert_eq!(status, StatusCode::NOT_FOUND, "another team's {url}");
		let (status, _, _) = get_html(&app, &url, None).await;
		assert_ne!(status, StatusCode::OK, "signed out {url}");
	}
}
