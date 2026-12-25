//! The command palette's results: `GET /teams/{team}/search?q=` answers with a Datastar
//! patch that replaces the palette's listbox.
//!
//! Everything shown is scoped to the team in the path and to what the caller may read
//! (the `search` service does both), pages and actions come from the same permission-aware
//! list as the sidebar, and every name goes through maud's escaping.
//!
//! The palette also renders this list for an empty query ([`defaults`]), so it is useful
//! before anything is typed.

use axum::Router;
use axum::extract::{Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use maud::{Markup, html};
use serde::Deserialize;

use crate::components::icon;
use crate::extract::TeamCtx;
use crate::pages::{databases, models};
use crate::shell::nav;
use crate::{error, sse};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::ids::{ApplicationId, BucketId, DatabaseId, ModelId, TeamId};
use podkit_core::search::{Hit, Kind};
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new().route("/teams/{team_id}/search", get(search))
}

/// The id of the listbox element the results replace.
pub const LIST_ID: &str = "palette-list";

/// One thing the palette can open.
struct Entry {
	icon: &'static str,
	label: String,
	/// What it is and where it lives ("Application · web-shop · production"), under the label.
	detail: Option<String>,
	href: String,
}

struct Group {
	heading: &'static str,
	entries: Vec<Entry>,
}

#[derive(Deserialize)]
struct SearchQuery {
	#[serde(default)]
	q: String,
}

async fn search(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Query(query): Query<SearchQuery>,
) -> Response {
	match podkit_core::search::service::search(&s.db, ctx.user.id, ctx.team.id, &query.q).await {
		Ok(hits) => sse::patch(&list(&groups(&ctx, &query.q, &hits), &query.q)).into_response(),
		Err(e) => error::action(&e),
	}
}

/// The palette before anything is typed: every page and action the user may use.
pub fn defaults(ctx: &TeamCtx) -> Markup {
	list(&groups(ctx, "", &[]), "")
}

fn contains(haystack: &str, needle: &str) -> bool {
	needle.is_empty() || haystack.to_lowercase().contains(&needle.to_lowercase())
}

/// Resources the query found, then the pages and actions that match it.
fn groups(ctx: &TeamCtx, q: &str, hits: &[Hit]) -> Vec<Group> {
	let q = q.trim();
	let team = ctx.team.id;
	let mut out = Vec::new();

	let resources: Vec<Entry> = [
		Kind::Project,
		Kind::Environment,
		Kind::Application,
		Kind::Database,
		Kind::Model,
		Kind::Stack,
		Kind::Volume,
		Kind::External,
		Kind::Bucket,
		Kind::Server,
	]
	.into_iter()
	.flat_map(|kind| hits.iter().filter(move |h| h.kind == kind))
	.map(|h| entry(team, h))
	.collect();
	if !resources.is_empty() {
		out.push(Group {
			heading: "Resources",
			entries: resources,
		});
	}

	let page = |detail: Option<&str>, i: nav::NavItem| Entry {
		icon: i.icon,
		label: i.label.to_owned(),
		detail: detail.map(str::to_owned),
		href: i.href,
	};
	let mut actions: Vec<Entry> = nav::places(ctx)
		.into_iter()
		.filter(|i| contains(i.label, q))
		.map(|i| page(None, i))
		.collect();
	// A settings page also matches its group's name, so "team" finds General.
	for group in nav::settings_groups(ctx) {
		let detail = format!("Settings · {}", group.label);
		let by_group = contains(group.label, q);
		actions.extend(
			group
				.items
				.into_iter()
				.filter(|i| by_group || contains(i.label, q))
				.map(|i| page(Some(&detail), i)),
		);
	}
	if !q.is_empty() && ctx.perms.can(Action::Create, Resource::Deployment) {
		actions.extend(
			hits.iter()
				.filter(|h| h.kind == Kind::Application)
				.map(|h| Entry {
					icon: "rocket",
					label: format!("Deploy {}", h.name),
					detail: Some("Opens the deployments tab".to_owned()),
					href: format!("{}?tab=deployments", entry(team, h).href),
				}),
		);
	}
	actions.extend(
		static_actions(ctx)
			.into_iter()
			.filter(|a| contains(&a.label, q)),
	);
	if !actions.is_empty() {
		out.push(Group {
			heading: "Pages and actions",
			entries: actions,
		});
	}
	out
}

fn static_actions(ctx: &TeamCtx) -> Vec<Entry> {
	let base = format!("/teams/{}", ctx.team.id);
	let can = |action, resource| ctx.perms.can(action, resource);
	let mut out = Vec::new();
	let mut action = |icon, label: &str, href: String| {
		out.push(Entry {
			icon,
			label: label.to_owned(),
			detail: None,
			href,
		});
	};
	if can(Action::Create, Resource::Project) {
		action("plus", "Create project", format!("{base}/projects"));
	}
	if can(Action::Create, Resource::Server) {
		action("plus", "Add server", format!("{base}/servers"));
	}
	if can(Action::Create, Resource::Backup) {
		action(
			"plus",
			"Add S3 destination",
			format!("{base}/backup-targets"),
		);
	}
	if can(Action::Read, Resource::Model) {
		action(
			"search",
			"Find a model in the catalog",
			format!("{base}/models/catalog"),
		);
	}
	if ctx.can_create_team {
		action("plus", "Create team", "/teams/new".to_owned());
	}
	out
}

fn entry(team: TeamId, hit: &Hit) -> Entry {
	let kind = match hit.kind {
		Kind::Project => "Project",
		Kind::Environment => "Environment",
		Kind::Application => "Application",
		Kind::Database => "Database",
		Kind::Model => "Model",
		Kind::Stack => "Stack",
		Kind::Volume => "Volume",
		Kind::External => "External resource",
		Kind::Bucket => "Storage bucket",
		Kind::Server => "Server",
	};
	let mut detail = kind.to_owned();
	let project = hit.project.as_ref().map(|p| p.1.as_str());
	let environment = hit.environment.as_ref().map(|e| e.1.as_str());
	for place in [project, environment].into_iter().flatten() {
		detail.push_str(" · ");
		detail.push_str(place);
	}
	let (icon_name, href) = match (hit.kind, hit.project.as_ref().map(|(id, _)| *id)) {
		(Kind::Project, _) => ("folder", format!("/teams/{team}/projects/{}", hit.id)),
		(Kind::Environment, Some(project)) => (
			"layers",
			format!("/teams/{team}/projects/{project}?environment={}", hit.id),
		),
		(Kind::Application, Some(project)) => (
			"git-branch",
			crate::pages::apps::app_url(team, project, ApplicationId(hit.id)),
		),
		(Kind::Database, Some(project)) => (
			"database",
			databases::database_url(team, project, DatabaseId(hit.id)),
		),
		(Kind::Model, Some(project)) => {
			("brain", models::model_url(team, project, ModelId(hit.id)))
		}
		(Kind::Stack, Some(project)) => (
			"box",
			format!("/teams/{team}/projects/{project}/stacks/{}", hit.id),
		),
		(Kind::External, Some(project)) => (
			"link",
			format!("/teams/{team}/projects/{project}/external/{}", hit.id),
		),
		(Kind::Volume, Some(project)) => (
			"hard-drive",
			format!("/teams/{team}/projects/{project}/volumes/{}", hit.id),
		),
		(Kind::Bucket, Some(project)) => (
			"archive",
			crate::pages::buckets::url(team, project, BucketId(hit.id)),
		),
		(Kind::Server, _) => ("server", format!("/teams/{team}/servers/{}", hit.id)),
		// A resource always has its project; one that somehow does not goes to the team.
		_ => ("folder", format!("/teams/{team}/projects")),
	};
	Entry {
		icon: icon_name,
		label: hit.name.clone(),
		detail: Some(detail),
		href,
	}
}

/// `label` with the part matching the query in bold.
fn highlighted(label: &str, query: &str) -> Markup {
	// ASCII folding keeps every byte where it was, so the range cuts `label` too.
	let found = (!query.is_empty())
		.then(|| label.to_ascii_lowercase().find(&query.to_ascii_lowercase()))
		.flatten();
	if let Some(at) = found {
		let end = at + query.len();
		html! { (&label[..at]) b { (&label[at..end]) } (&label[end..]) }
	} else {
		html! { (label) }
	}
}

/// The listbox. The first option is selected and named by the input's
/// `aria-activedescendant`; `podkit.js` moves the selection with the arrow keys.
fn list(groups: &[Group], query: &str) -> Markup {
	let query = query.trim();
	let starts: Vec<usize> = groups
		.iter()
		.scan(0, |total, g| {
			let start = *total;
			*total += g.entries.len();
			Some(start)
		})
		.collect();
	html! {
		div id=(LIST_ID) role="listbox" aria-label="Results" class="ui-palette-list" data-palette-list {
			@if groups.is_empty() {
				div role="option" aria-disabled="true" aria-selected="false" class="ui-palette-empty" {
					@if query.is_empty() { "Nothing to show." } @else { "No results for “" (query) "”." }
				}
			}
			@for (group, start) in groups.iter().zip(starts) {
				div role="group" aria-label=(group.heading) {
					div class="ui-palette-heading" aria-hidden="true" { (group.heading) }
					@for (i, e) in group.entries.iter().enumerate() {
						@let n = start + i;
						a id={ "palette-opt-" (n) } href=(e.href) role="option" aria-selected=(if n == 0 { "true" } else { "false" }) tabindex="-1" class="ui-palette-option" {
							(icon(e.icon))
							span class="ui-palette-text" {
								span class="ui-palette-name truncate" { (highlighted(&e.label, query)) }
								@if let Some(detail) = &e.detail {
									span class="ui-palette-detail truncate" { (detail) }
								}
							}
						}
					}
				}
			}
		}
	}
}
