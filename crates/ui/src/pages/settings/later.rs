//! Designed pages that have no backend yet: team policies, secret providers and volume
//! sources. They draw the finished layout with the coming-later kit, so people can see what is
//! planned and cannot take any of it for working: no handler, no link to an action, no sample
//! data. The routes check membership like their siblings do (`TeamCtx`).

use axum::Router;
use axum::response::Response;
use axum::routing::get;
use maud::{Markup, html};

use super::frame::{head, settings_body_with, settings_crumbs};
use crate::components::{
	BannerKind, INPUT, LABEL, SELECT, Size, Variant, button_class, card, card_content,
	card_heading, grid_main, icon, later_controls, later_notice, later_table, notice, radio_card,
	radio_cards, soon_tag,
};
use crate::error;
use crate::extract::TeamCtx;
use crate::layout::app_page;
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::error::ServerError;
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/teams/{team_id}/settings/policies", get(policies))
		.route(
			"/teams/{team_id}/settings/secret-providers",
			get(secret_providers),
		)
		.route("/teams/{team_id}/volume-sources", get(volume_sources))
}

fn page(ctx: &TeamCtx, actions: Option<&Markup>, content: &Markup) -> Markup {
	let (title, lede) = head(ctx);
	app_page(
		ctx,
		title,
		&settings_crumbs(ctx, title),
		&settings_body_with(title, &lede, actions, content),
	)
}

/// The page's main action, drawn and switched off.
fn later_action(label: &str) -> Markup {
	html! {
		button type="button" class=(button_class(Variant::Default, Size::Md)) disabled {
			(icon("plus")) span { (label) } (soon_tag())
		}
	}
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
	page(&ctx, None, &content)
}

async fn secret_providers(ctx: TeamCtx) -> Markup {
	let form = html! {
		(radio_cards("Kind", &html! {
			(radio_card("kind", "vault", "Vault", Some("KV v2, AppRole or token."), true, None))
			(radio_card("kind", "openbao", "OpenBao", Some("Same API as Vault."), false, None))
			(radio_card("kind", "infisical", "Infisical", Some("Machine identity."), false, None))
		}))
		label class=(LABEL) { "Address" input class=(INPUT) type="url" autocomplete="off"; }
		div class="ui-pair" {
			label class=(LABEL) { "Role ID" input class=(INPUT) type="text" autocomplete="off"; }
			label class=(LABEL) { "Secret ID" input class=(INPUT) type="password" autocomplete="off"; }
		}
		label class=(LABEL) { "Mount and prefix" input class=(INPUT) type="text" autocomplete="off"; }
		div class="ui-actions justify-end" {
			button type="button" class=(button_class(Variant::Outline, Size::Md)) { "Test" }
			button type="button" class=(button_class(Variant::Outline, Size::Md)) { "Add provider" }
		}
	};
	let content = html! {
		(later_notice(
			"Secrets kept in Vault, OpenBao or Infisical, fetched when you deploy.",
			Some(&html! { "keep them as environment variables, which podkit stores encrypted." }),
		))
		(card(&html! {
			(card_heading("Providers", None))
			(later_table("Secret providers", &["Provider", "Kind", "Address", "Auth", "Check", "Used by"], "No providers: this is not available yet."))
		}))
		(grid_main(&html! {
			(card(&html! {
				(card_heading("New provider", None))
				(card_content(&later_controls("secret-provider", &html! { div class="ui-pref-list" { (form) } })))
			}))
			(card(&html! {
				(card_heading("How you will use it", None))
				(card_content(&html! {
					p class="text-sm text-muted-foreground" { "A variable will point at a secret by name:" }
					div class="ui-code" { pre tabindex="0" aria-label="Planned secret reference" { "${{secret.vault.stripe}}" } }
					p class="ui-hint" { "The value is fetched at deploy. If it changes later, the app's environment page will say the deployed value is out of date." }
				}))
			}))
		}))
	};
	page(&ctx, Some(&later_action("Add provider")), &content)
}

async fn volume_sources(ctx: TeamCtx) -> Result<Markup, Response> {
	// The sidebar offers the page to whoever may read volumes, so the route asks the same.
	if !ctx.perms.can(Action::Read, Resource::Volume) {
		return Err(error::page(&ctx, &ServerError::Forbidden));
	}
	let form = html! {
		(radio_cards("Kind", &html! {
			(radio_card("source-kind", "nfs", "NFS", Some("A share on your network."), true, None))
			(radio_card("source-kind", "cifs", "CIFS / SMB", Some("A Windows or Samba share."), false, None))
			(radio_card("source-kind", "host", "Host path", Some("A folder on the server. Admins only."), false, None))
		}))
		div class="ui-pair" {
			label class=(LABEL) { "Server and export" input class=(INPUT) type="text" autocomplete="off"; }
			label class=(LABEL) { "Options" input class=(INPUT) type="text" autocomplete="off"; }
		}
		label class=(LABEL) { "Servers that can mount it" select class=(SELECT) { option { "Pick servers" } } }
		div class="ui-check-row" {
			input id="source-teams" type="checkbox" switch role="switch" class="ui-switch";
			div { label for="source-teams" class="ui-check-title" { "Teams may create volumes here" } }
		}
		div class="ui-actions justify-end" {
			button type="button" class=(button_class(Variant::Outline, Size::Md)) { "Test mount" }
			button type="button" class=(button_class(Variant::Outline, Size::Md)) { "Add source" }
		}
	};
	let team_view = html! {
		label class=(LABEL) { "Source" select class=(SELECT) { option { "Pick a source" } } }
		label class=(LABEL) { "Subpath" input class=(INPUT) type="text" autocomplete="off"; }
		p class="ui-hint" { "A team picks a folder under the source and cannot leave it. It never sees credentials." }
	};
	let content = html! {
		(later_notice(
			"Shared storage an admin registers once, for teams to make volumes on.",
			Some(&html! { "an application's Volumes tab makes volumes on its own server." }),
		))
		(card(&html! {
			(card_heading("Sources", None))
			(later_table("Volume sources", &["Source", "Kind", "Where", "Servers", "Free", "Used by"], "No sources: this is not available yet."))
		}))
		(grid_main(&html! {
			(card(&html! {
				(card_heading("New source", None))
				(card_content(&later_controls("volume-source", &html! { div class="ui-pref-list" { (form) } })))
			}))
			(card(&html! {
				(card_heading("Team's view", Some("What a team will see when it makes a volume.")))
				(card_content(&later_controls("volume-team-view", &html! { div class="ui-pref-list" { (team_view) } })))
			}))
		}))
	};
	Ok(page(&ctx, Some(&later_action("Add source")), &content))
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
		for path in [
			"settings/policies",
			"settings/secret-providers",
			"volume-sources",
		] {
			let url = format!("/teams/{team}/{path}");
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
}
