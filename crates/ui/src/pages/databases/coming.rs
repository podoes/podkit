//! **Data** (a table browser with read-only SQL): designed, with no backend yet. It draws the
//! finished layout with its controls off and no sample rows or results. It loads and
//! authorizes the database like its siblings, so a later backend slots into the same checks.

use axum::Router;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::get;
use maud::{Markup, html};

use super::{Tab, database_url, forbid_unless_allowed, load, page};
use crate::components::{
	BUTTON, BUTTON_OUTLINE, TEXTAREA, card, card_content, card_section, icon, later_controls,
	later_empty, later_notice, search_field,
};
use crate::error;
use crate::extract::TeamCtx;
use podkit_core::databases::Database;
use podkit_core::error::ServerError;
use podkit_core::ids::{DatabaseId, ProjectId, TeamId};
use podkit_core::state::AppState;

const DB: &str = "/teams/{team_id}/projects/{project_id}/databases/{database_id}";

pub fn router() -> Router<AppState> {
	Router::new().route(&format!("{DB}/data"), get(data_page))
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

fn data_layout(database: &Database, base: &str) -> Markup {
	let console = html! {
		"query it from " a class="ui-link" href={ (base) "/terminal" } { "the console" } "."
	};
	html! {
		div class="flex flex-col gap-6" {
			(later_notice(
				"Browse the tables of this database and run read-only queries against it.",
				Some(&console),
			))
			(later_controls("data-browser", &html! {
				div class="ui-data" {
					(card(&html! {
						(card_section("Tables", None, None))
						(card_content(&html! {
							(search_field("find-table", "table", "Find a table", None))
							(later_empty("database", "No tables listed", "Schemas and tables, with their row counts, will be listed here."))
						}))
					}))
					div class="ui-data-main" {
						(card(&html! {
							(card_section("Rows", None, Some(&html! {
								button type="button" class=(BUTTON_OUTLINE) { (icon("download")) "Export CSV" }
							})))
							(card_content(&html! {
								(later_empty("file-text", "No rows to show", "Pick a table to see its rows, 50 at a time."))
								div class="flex justify-end gap-2" {
									button type="button" class=(BUTTON_OUTLINE) { "Previous" }
									button type="button" class=(BUTTON_OUTLINE) { "Next" }
								}
							}))
						}))
						(card(&html! {
							(card_section("SQL", None, None))
							(card_content(&html! {
								textarea class=(TEXTAREA) rows="5" aria-label="SQL query" placeholder="select 1;" {}
								div class="flex flex-wrap items-center gap-3" {
									button type="button" class=(BUTTON) { (icon("play")) "Run" }
									p class="ui-hint" {
										"Read only: a query will run in a read-only transaction with a 10 s timeout, 1,000 rows at most."
										@if database.engine == podkit_core::databases::EngineKind::Postgres {
											" Use the console for writes."
										}
									}
								}
							}))
						}))
					}
				}
			}))
		}
	}
}

type DbPath = Path<(TeamId, ProjectId, DatabaseId)>;

async fn data_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, database)): DbPath,
) -> Result<Markup, Response> {
	render(&s, &ctx, project, database, Tab::Data, data_layout).await
}
