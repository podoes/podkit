//! **Upgrade** (a major version upgrade with a preflight): designed, with no backend yet. It
//! draws the finished layout with its controls off and no sample results. It loads and
//! authorizes the database like its siblings, so a later backend slots into the same checks.

use axum::Router;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::get;
use maud::{Markup, html};

use super::{Tab, database_url, engine_label, forbid_unless_allowed, load, page};
use crate::components::{
	BUTTON, BUTTON_OUTLINE, SELECT, card, card_content, card_section, icon, later_controls,
	later_empty, later_notice,
};
use crate::error;
use crate::extract::TeamCtx;
use podkit_core::databases::Database;
use podkit_core::databases::engines::spec;
use podkit_core::error::ServerError;
use podkit_core::ids::{DatabaseId, ProjectId, TeamId};
use podkit_core::state::AppState;

const DB: &str = "/teams/{team_id}/projects/{project_id}/databases/{database_id}";

pub fn router() -> Router<AppState> {
	Router::new().route(&format!("{DB}/upgrade"), get(upgrade_page))
}

/// The page of a designed tab. An engine the design does not give the tab has no such page.
async fn render(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	database: DatabaseId,
	tab: Tab,
	content: impl FnOnce(&Database, &str) -> Markup,
) -> Result<Markup, Response> {
	forbid_unless_allowed(ctx, tab)?;
	let (project, d) = load(s, ctx, project, database).await?;
	if !tab.applies(d.database.engine) {
		return Err(error::page(ctx, &ServerError::DatabaseNotFound));
	}
	let base = database_url(ctx.team.id, project.id, d.database.id);
	let content = content(&d.database, &base);
	Ok(page(s, ctx, &project, &d, tab, &content).await)
}

/// The versions above this one that podkit can run today. Real, not designed: an upgrade
/// could only offer these.
fn newer_versions(database: &Database) -> Vec<&'static str> {
	let current: u32 = database.version.parse().unwrap_or(u32::MAX);
	spec(database.engine())
		.versions
		.iter()
		.copied()
		.filter(|v| v.parse::<u32>().is_ok_and(|v| v > current))
		.collect()
}

fn check(title: &str, what: &str) -> Markup {
	html! {
		li {
			span class="ui-check-state" { "Not run" }
			span {
				b { (title) }
				span class="ui-hint" { (what) }
			}
		}
	}
}

fn upgrade_layout(database: &Database, _base: &str) -> Markup {
	let engine = engine_label(database.engine);
	let newer = newer_versions(database);
	html! {
		div class="flex flex-col gap-6" {
			(later_notice(
				"Move to a newer major version after a preflight against a copy, with a way back.",
				None,
			))
			(later_controls("upgrade", &html! {
				(card(&html! {
					(card_section("Major version upgrade", Some("The preflight runs against a copy. Nothing changes until you start."), None))
					(card_content(&html! {
						div class="ui-upgrade-path" {
							div {
								span class="ui-hint" { "From" }
								b { (engine) " " (database.version) }
							}
							(icon("chevron-right"))
							div {
								span class="ui-hint" { "To" }
								b {
									@if let Some(version) = newer.first() {
										(engine) " " (version)
									} @else {
										"No newer version yet"
									}
								}
							}
							select class=(SELECT) aria-label="Version to upgrade to" {
								@if newer.is_empty() {
									option { "None" }
								}
								@for version in &newer {
									option value=(version) { (version) }
								}
							}
						}
						ul class="ui-preflight" {
							(check("Enough disk for a copy", "The server needs room for the data directory."))
							(check("A fresh backup exists", "Taken and restore tested before anything changes."))
							(check("Extensions support the new version", "An extension with no build for it blocks the upgrade."))
							(check("Applications that connect", "They lose their connections while the upgrade runs."))
						}
						div class="flex flex-wrap justify-end gap-3" {
							button type="button" class=(BUTTON_OUTLINE) { (icon("refresh-cw")) "Run preflight" }
							button type="button" class=(BUTTON) { "Upgrade" }
						}
					}))
				}))
				(card(&html! {
					(card_section("Last upgrade", Some("After an upgrade the old data directory is kept for 7 days."), None))
					(card_content(&html! {
						(later_empty("rotate-ccw", "No upgrade yet", "Roll back will be available while the old data directory exists and nothing has written to the new one."))
					}))
				}))
			}))
		}
	}
}

type DbPath = Path<(TeamId, ProjectId, DatabaseId)>;

async fn upgrade_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, database)): DbPath,
) -> Result<Markup, Response> {
	render(&s, &ctx, project, database, Tab::Upgrade, upgrade_layout).await
}
