//! The command palette's results: `GET /teams/{team}/search?q=` answers with a Datastar
//! patch that replaces the palette's results.
//!
//! Everything shown is scoped to the team in the path and to what the caller may read
//! (the `search` service does both), pages and actions come from the same permission-aware
//! list as the sidebar, and every name goes through maud's escaping.
//!
//! The palette also renders these for an empty query ([`results`]), so it is useful
//! before anything is typed.

use axum::Router;
use axum::extract::{Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use chadcn::Id;
use chadcn_components::command_menu::{CommandItem, CommandResults};
use maud::{Markup, Render};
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

/// The id of the palette's window; its results are `{MENU}-results`.
pub const MENU: &str = "palette";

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
		Ok(hits) => sse::patch(&listed(&groups(&ctx, &query.q, &hits), &query.q, |r| {
			r.render()
		}))
		.into_response(),
		Err(e) => error::action(&e),
	}
}

/// The palette before anything is typed: every page and action the user may use, handed to
/// `draw` as the results of its window.
pub fn results(ctx: &TeamCtx, draw: impl FnOnce(CommandResults<'_>) -> Markup) -> Markup {
	listed(&groups(ctx, "", &[]), "", draw)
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

/// The groups as the results of the palette, with what matches `query` in bold.
fn listed(
	groups: &[Group],
	query: &str,
	draw: impl FnOnce(CommandResults<'_>) -> Markup,
) -> Markup {
	let query = query.trim();
	let nothing = if query.is_empty() {
		"Nothing to show.".to_owned()
	} else {
		format!("No results for “{query}”.")
	};
	let results = groups.iter().fold(
		CommandResults::new(Id::new(MENU))
			.highlight(query)
			.empty(&nothing),
		|results, group| {
			group
				.entries
				.iter()
				.fold(results.group(group.heading), |results, e| {
					let item = CommandItem::link(&e.label, &e.href).mark(icon(e.icon));
					results.item(match &e.detail {
						Some(detail) => item.detail(detail),
						None => item,
					})
				})
		},
	);
	draw(results)
}
