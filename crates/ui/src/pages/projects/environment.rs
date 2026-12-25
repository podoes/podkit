//! A project's environment: a menu of its environments, what is deploying, the last day's
//! requests and the memory in use, a card per application and stack, a row per database and
//! model, a type filter and search, what happened lately, and the create-resource picker page.
//!
//! An Operate surface: the person is here to open or act on a resource, and its one primary
//! action is "Create". `/projects/{p}` shows the default environment;
//! `/projects/{p}/{env_slug}` a named one.

use crate::pages::project_url;
use crate::pages::public_link;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chadcn::{Attributes, Id, Label};
use chadcn_components::button::{Button, Variant};
use chadcn_components::card::Card;
use chadcn_components::dialog::Dialog;
use chadcn_components::field::{Input, SelectField};
use chadcn_components::icon as icons;
use chadcn_components::menu::{Item, Menu};
use chadcn_components::search_field::SearchField;
use datastar::axum::ReadSignals;
use maud::{Markup, Render, html};
use serde::Deserialize;
use serde_json::json;
use time::OffsetDateTime;
use tower_cookies::Cookies;

use super::cards::{
	card_logo, in_flight, in_flight_badge, in_flight_key, relative_time, status_badge, status_data,
};
use super::list::submit_button;
use super::{activity, picker};
use crate::charts::{sparkline, trend};
use crate::components::{
	Current, Tone, empty_state, glyph, icon, security_badge, skeleton_row, stepper,
};
use crate::extract::TeamCtx;
use crate::layout::{Crumb, app_page, form_error};
use crate::pages::apps::app_url;
use crate::pages::security;
use crate::sse::js_string;
use crate::status::poll;
use crate::{error, shell, sse};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::buckets::Bucket;
use podkit_core::buckets::service as buckets;
use podkit_core::deployments::DeploymentStatus;
use podkit_core::deployments::stages::{self, Stages};
use podkit_core::environments;
use podkit_core::external_resources::service as external_resources;
use podkit_core::ids::{EnvironmentId, ProjectId, TeamId};
use podkit_core::predeploy;
use podkit_core::projects::overview::{
	self, DeployWeek, DeploymentRecord, EnvironmentView, Pick, ResourceCard, ResourceKind,
	ResourceStatus,
};
use podkit_core::projects::trends::{self, Trends};
use podkit_core::scanning::{Badge, BadgeState, Subject};
use podkit_core::state::AppState;
use podkit_core::volumes::service::{self as volumes, Summary};

const CREATE_ENV: Id<'static> = Id::new("environment-create");
const RENAME_ENV: Id<'static> = Id::new("environment-rename");
const DELETE_ENV: Id<'static> = Id::new("environment-delete");

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/teams/{team_id}/projects/{project_id}", get(default_page))
		.route(
			"/teams/{team_id}/projects/{project_id}/{env_slug}",
			get(env_page),
		)
		.route(
			"/teams/{team_id}/projects/{project_id}/{env_slug}/resources",
			get(resources),
		)
		.route(
			"/teams/{team_id}/projects/{project_id}/{env_slug}/create",
			get(create_page),
		)
		.route(
			"/teams/{team_id}/projects/{project_id}/environments",
			post(create_environment),
		)
		.route(
			"/teams/{team_id}/projects/{project_id}/environments/rename",
			post(rename_environment),
		)
		.route(
			"/teams/{team_id}/projects/{project_id}/environments/delete",
			post(delete_environment),
		)
}

fn env_url(team: TeamId, project: ProjectId, slug: &str) -> String {
	format!("{}/{slug}", project_url(team, project))
}

fn crumbs<'a>(ctx: &TeamCtx, view: &'a EnvironmentView) -> Vec<Crumb<'a>> {
	vec![
		("Projects", Some(format!("/teams/{}/projects", ctx.team.id))),
		(view.project.name.as_str(), None),
	]
}

// --- the filter ----------------------------------------------------------------------

/// The search text and type filter, from the query string of a page load or the signals
/// of a Datastar request.
#[derive(Debug, Default, Clone)]
struct Filter {
	q: String,
	kind: Option<ResourceKind>,
}

impl Filter {
	fn new(q: &str, kind: &str) -> Self {
		Self {
			q: q.trim().to_owned(),
			kind: ResourceKind::from_slug(kind),
		}
	}

	fn is_active(&self) -> bool {
		!self.q.is_empty() || self.kind.is_some()
	}

	fn keeps(&self, card: &ResourceCard) -> bool {
		let q = self.q.to_lowercase();
		self.kind.is_none_or(|k| k == card.kind)
			&& (q.is_empty()
				|| card.name.to_lowercase().contains(&q)
				|| card.detail.to_lowercase().contains(&q))
	}
}

#[derive(Debug, Default, Deserialize)]
struct PageQuery {
	#[serde(default)]
	environment: Option<i64>,
	#[serde(default)]
	q: String,
	#[serde(default, rename = "type")]
	kind: String,
}

#[derive(Debug, Default, Deserialize)]
struct FilterSignals {
	#[serde(default)]
	q: String,
	#[serde(default, rename = "type")]
	kind: String,
	/// What the page last showed (`kind:id=status` pairs), to tell which statuses moved.
	#[serde(default)]
	seen: String,
}

/// "Private network podkit-env-7 on this server": where the environment's resources can
/// reach each other and nothing else. Nothing until a resource of it has been deployed.
fn network_line(team: TeamId, networks: &[podkit_core::networks::service::NetworkView]) -> Markup {
	html! {
		@for view in networks {
			p class="ui-lede" {
				"Private network " code class="font-mono" { (view.network.podman_name) } " · "
				a class="hover:underline" href={ "/teams/" (team) "/servers/" (view.network.server_id) "/networks" } {
					(view.members.len()) @if view.members.len() == 1 { " resource" } @else { " resources" }
				}
			}
		}
	}
}

/// The status keys a resource counts under: its own, and that of a deployment on its way on
/// top of it (an application that runs while its next release builds counts as both).
fn keys_of(card: &ResourceCard) -> (&'static str, Option<&'static str>) {
	(
		status_data(card.status),
		card.deployment.as_ref().map(in_flight_key),
	)
}

/// Whether a resource will change by itself, so the page keeps polling.
fn busy(card: &ResourceCard) -> bool {
	in_flight(card.status) || card.deployment.is_some()
}

/// "6 resources in production · 4 running · 1 building": the environment at a glance. A
/// running application with a build on its way counts as running and as building.
fn summary_line(view: &EnvironmentView) -> String {
	let n = view.resources.len();
	let mut line = format!(
		"{n} {} in {}",
		if n == 1 { "resource" } else { "resources" },
		view.environment.name
	);
	for key in [
		"running",
		"building",
		"deploying",
		"failed",
		"stopped",
		"pending",
	] {
		let count = view
			.resources
			.iter()
			.filter(|c| {
				let (own, next) = keys_of(c);
				own == key || next == Some(key)
			})
			.count();
		if count > 0 {
			let _ = write!(line, " · {count} {key}");
		}
	}
	line
}

/// What went wrong this week, when anything did.
pub(super) fn week_sub(week: DeployWeek) -> Option<String> {
	let parts: Vec<String> = [(week.failed, "failed"), (week.rolled_back, "rolled back")]
		.into_iter()
		.filter(|(n, _)| *n > 0)
		.map(|(n, word)| format!("{n} {word}"))
		.collect();
	(!parts.is_empty()).then(|| parts.join(" · "))
}

/// The summary line under the title, with the id the poll patches it by.
fn summary_lede(view: &EnvironmentView) -> Markup {
	html! { p id="env-summary" class="ui-lede" { (summary_line(view)) } }
}

/// "4 deploys this week · 2 failed · 1 rolled back".
pub(super) fn week_line(week: DeployWeek) -> String {
	let mut line = format!(
		"{} {} this week",
		week.total,
		if week.total == 1 { "deploy" } else { "deploys" }
	);
	if let Some(sub) = week_sub(week) {
		let _ = write!(line, " · {sub}");
	}
	line
}

/// The deployments of this week, for someone who may read them; `None` hides the line.
async fn week_of(s: &AppState, ctx: &TeamCtx, view: &EnvironmentView) -> Option<DeployWeek> {
	if !(ctx.perms.can(Action::Read, Resource::Application)
		&& ctx.perms.can(Action::Read, Resource::Deployment))
	{
		return None;
	}
	overview::deploy_week(&s.db, ctx.user.id, ctx.team.id, view.environment.id)
		.await
		.ok()
}

/// The environment's deployments that moved last, for someone who may read them; `None` hides
/// what is made of them.
async fn records_of(
	s: &AppState,
	ctx: &TeamCtx,
	view: &EnvironmentView,
) -> Option<Vec<DeploymentRecord>> {
	if !(ctx.perms.can(Action::Read, Resource::Application)
		&& ctx.perms.can(Action::Read, Resource::Deployment))
	{
		return None;
	}
	Some(
		overview::recent_deployments(&s.db, ctx.user.id, ctx.team.id, view.environment.id, 50)
			.await
			.unwrap_or_default(),
	)
}

// --- the list ------------------------------------------------------------------------

fn resource_href(team: TeamId, project: ProjectId, card: &ResourceCard) -> String {
	match card.kind {
		ResourceKind::Application => {
			app_url(team, project, podkit_core::ids::ApplicationId(card.id))
		}
		ResourceKind::Database => format!("{}/databases/{}", project_url(team, project), card.id),
		ResourceKind::Model => format!("{}/models/{}", project_url(team, project), card.id),
		ResourceKind::Stack => format!("{}/stacks/{}", project_url(team, project), card.id),
		ResourceKind::Volume => format!("{}/volumes/{}", project_url(team, project), card.id),
		ResourceKind::External => {
			format!("{}/external/{}", project_url(team, project), card.id)
		}
		ResourceKind::Bucket => format!("{}/buckets/{}", project_url(team, project), card.id),
		// An environment's cards hold no domains.
		ResourceKind::Domain => project_url(team, project),
	}
}

/// `412 MB`, `1.1 GB`: resident memory the way a person reads it.
fn format_memory(bytes: i64) -> String {
	const MB: f64 = 1024.0 * 1024.0;
	#[allow(clippy::cast_precision_loss)]
	let mb = bytes.max(0) as f64 / MB;
	if mb >= 1024.0 {
		format!("{:.1} GB", mb / 1024.0)
	} else {
		format!("{mb:.0} MB")
	}
}

/// The CPU and memory figures of a resource, in words for a screen reader. A resource with
/// no recent sample shows dashes.
fn metrics(card: &ResourceCard) -> Markup {
	let (cpu, mem) = card.usage.map_or_else(
		|| ("—".to_owned(), "—".to_owned()),
		|u| {
			(
				u.cpu.map_or_else(|| "—".to_owned(), |c| format!("{c:.1}%")),
				format_memory(u.mem),
			)
		},
	);
	html! {
		dl class="ui-res-metrics" {
			div { dt { "CPU" } dd { (cpu) } }
			div { dt { "Mem" } dd { (mem) } }
		}
	}
}

/// What a card shows of its state: its status key, then `+` and the key of a deployment on
/// its way (`running+building`).
fn seen_key(card: &ResourceCard) -> String {
	match keys_of(card) {
		(own, Some(next)) => format!("{own}+{next}"),
		(own, None) => own.to_owned(),
	}
}

/// What the page last showed of each resource, as `kind:id=status` pairs. The poll sends it
/// back so the server can say which statuses changed since.
fn seen_of(cards: &[ResourceCard]) -> String {
	cards
		.iter()
		.map(|c| format!("{}:{}={}", c.kind.slug(), c.id, seen_key(c)))
		.collect::<Vec<_>>()
		.join(";")
}

/// Whether a card's status differs from the one the page last showed, a deployment on its
/// way included: a new release going live plays the change too. A card the page has not
/// seen yet, or a first render, is not a change.
fn changed_since(seen: Option<&str>, card: &ResourceCard) -> bool {
	let Some(seen) = seen.filter(|s| !s.is_empty()) else {
		return false;
	};
	let key = format!("{}:{}=", card.kind.slug(), card.id);
	seen.split(';')
		.find_map(|pair| pair.strip_prefix(&key))
		.is_some_and(|before| before != seen_key(card))
}

/// The security badge of each resource the list shows, by what it is. A resource never
/// scanned is not in it.
type Badges = HashMap<Subject, Badge>;

/// The thing a security badge is about: a resource card is one of the four kinds scanning
/// covers.
/// What the image scan is asked about; a volume runs no image.
const fn subject_of(card: &ResourceCard) -> Option<Subject> {
	Some(match card.kind {
		ResourceKind::Application => Subject::Application(podkit_core::ids::ApplicationId(card.id)),
		ResourceKind::Database => Subject::Database(podkit_core::ids::DatabaseId(card.id)),
		ResourceKind::Model => Subject::Model(podkit_core::ids::ModelId(card.id)),
		ResourceKind::Stack => Subject::Stack(podkit_core::ids::StackId(card.id)),
		ResourceKind::Volume
		| ResourceKind::External
		| ResourceKind::Bucket
		| ResourceKind::Domain => return None,
	})
}

/// One query for the whole list. Empty without `read scan`, so the rows carry no badge.
async fn badges_of(s: &AppState, ctx: &TeamCtx, view: &EnvironmentView) -> Badges {
	let subjects: Vec<Subject> = view.resources.iter().filter_map(subject_of).collect();
	security::row_badges(s, ctx, &subjects)
		.await
		.into_iter()
		.filter(|(_, badge)| badge.state != BadgeState::None)
		.collect()
}

/// The last day of the environment; nothing when it cannot be read.
async fn trends_of(s: &AppState, ctx: &TeamCtx, view: &EnvironmentView) -> Trends {
	trends::load(&s.db, ctx.user.id, ctx.team.id, view.environment.id)
		.await
		.unwrap_or_default()
}

/// What the list of resources is drawn from.
struct Listing<'a> {
	s: &'a AppState,
	ctx: &'a TeamCtx,
	view: &'a EnvironmentView,
	now: OffsetDateTime,
	/// What the page last showed (see [`seen_of`]); `None` on a first render.
	seen: Option<&'a str>,
	badges: &'a Badges,
	trends: &'a Trends,
	beside: &'a Beside,
}

/// What an environment holds beside the resources that run.
struct Beside {
	volumes: Vec<Summary>,
	external: Vec<external_resources::Summary>,
	buckets: Vec<Bucket>,
}

/// The environment's volumes, external resources and buckets, for someone who may read them.
async fn beside_of(s: &AppState, ctx: &TeamCtx, view: &EnvironmentView) -> Beside {
	let (user, team, project) = (ctx.user.id, ctx.team.id, view.project.id);
	let environment = Some(view.environment.id);
	Beside {
		volumes: volumes::list_in_project(&s.db, user, team, project, environment)
			.await
			.unwrap_or_default(),
		external: external_resources::list_in_project(s, user, team, project, environment)
			.await
			.unwrap_or_default(),
		buckets: buckets::list_in_project(s, user, team, project, environment)
			.await
			.unwrap_or_default(),
	}
}

/// The environment's external resources, hidden by the type filter like the volumes.
fn external_panel(list: &Listing<'_>, filter: &Filter) -> Markup {
	let q = filter.q.to_lowercase();
	let shown: Vec<_> = list
		.beside
		.external
		.iter()
		.filter(|x| filter.kind.is_none() && x.resource.name.to_lowercase().contains(&q))
		.collect();
	crate::pages::external::panel(list.ctx.team.id, list.view.project.id, &shown)
}

/// The environment's volumes, by the search box: the type filter picks among the other
/// resources, so it hides them.
fn volumes_panel(list: &Listing<'_>, filter: &Filter) -> Markup {
	let q = filter.q.to_lowercase();
	let shown: Vec<&Summary> = list
		.beside
		.volumes
		.iter()
		.filter(|v| filter.kind.is_none() && v.volume.label.to_lowercase().contains(&q))
		.collect();
	let base = project_url(list.ctx.team.id, list.view.project.id);
	html! {
		@if !shown.is_empty() {
			(region_card("ui-res-panel", "aria-label", "Volumes", html! {
				div class="ui-res-panel-h" { h2 class="cn-card-title" { "Volumes" } }
				ul class="ui-res-rows" {
					@for v in shown {
						@let (word, tile) = crate::pages::backups::volume_kind(v.volume.kind, v.volume.source_id.is_some());
						li class="ui-res ui-res-row" data-kind="volume" data-resource=(v.volume.id) {
							div class="ui-res-logo" {
								span class="ui-res-tile" aria-hidden="true" {
									(icon(tile))
								}
							}
							div class="ui-res-main" {
								h3 class="ui-res-name" {
									a href=(format!("{base}/volumes/{}", v.volume.id)) class="ui-res-link" { (v.volume.label) }
								}
								span class="ui-res-kind" { span class="ui-visually-hidden" { "Volume" } }
							}
							p class="ui-res-sub" {
								span {
									@match word {
										"file" => "File",
										"tmpfs" => "tmpfs",
										"folder" => "Source folder",
										_ => "Data volume",
									} " \u{b7} "
									(v.mounted_by.len()) (if v.mounted_by.len() == 1 { " app" } else { " apps" })
								}
							}
						}
					}
				}
			}))
		}
	}
}

/// The memory of a resource over the last day, as a small line under its card.
fn memory_line(list: &Listing<'_>, card: &ResourceCard) -> Markup {
	let Some(points) = list
		.trends
		.memory
		.get(&(card.kind, card.id))
		.filter(|p| p.len() > 1)
	else {
		return html! {};
	};
	let (xs, values): (Vec<i64>, Vec<Option<f64>>) =
		points.iter().map(|&(at, v)| (at, Some(v))).unzip();
	let from = (list.now - trends::WINDOW).unix_timestamp();
	html! {
		div class="ui-res-spark" title="Memory, last 24 hours" {
			(sparkline(&xs, &values, from, list.now.unix_timestamp(), None))
		}
	}
}

/// The tile of an application card: where its code comes from. A git application's detail
/// is "repository · branch"; an image application's is the image.
fn card_tile(card: &ResourceCard) -> Markup {
	let name = match card.kind {
		ResourceKind::Application if card.detail.contains(" \u{b7} ") => "git-branch",
		ResourceKind::Application => "package",
		_ => return card_logo(card),
	};
	html! { span class="ui-res-tile" data-source=(name) aria-hidden="true" { (icon(name)) } }
}

/// One resource: a card for an application or a stack, a row (`row`) for a database or a
/// model.
fn resource(list: &Listing<'_>, card: &ResourceCard, index: usize, row: bool) -> Markup {
	let (s, ctx, project) = (list.s, list.ctx, list.view.project.id);
	let href = resource_href(ctx.team.id, project, card);
	let subject = subject_of(card);
	let badge = subject.and_then(|subject| {
		list.badges
			.get(&subject)
			.map(|b| security_badge(b, Some(&security::tab_url(ctx.team.id, project, subject))))
	});
	let when = match (card.kind, card.changed_at) {
		(ResourceKind::Application, Some(at)) => Some(("Deployed ", at)),
		(ResourceKind::Model | ResourceKind::Stack, Some(at)) => Some(("Updated ", at)),
		_ => None,
	};
	let unprotected = card.kind == ResourceKind::Database
		&& list
			.trends
			.backups
			.as_ref()
			.is_some_and(|b| !b.contains_key(&podkit_core::ids::DatabaseId(card.id)));
	html! {
		li class=(if row { "ui-res ui-res-row" } else { "ui-res" }) data-kind=(card.kind.slug()) data-resource=(card.id)
			data-status=(status_data(card.status)) data-changing[busy(card)] style=(format!("--i:{index}")) {
			div class="ui-res-logo" { @if row { (card_logo(card)) } @else { (card_tile(card)) } }
			div class="ui-res-main" {
				h3 class="ui-res-name" {
					a href=(href) class="ui-res-link" { (card.name) }
				}
				span class="ui-res-kind" {
					span class="ui-visually-hidden" { (card.kind.label()) }
					@if let Some(b) = &badge { (b) }
				}
			}
			div class="ui-res-status" {
				(status_badge(card.status, changed_since(list.seen, card)))
				@if let Some(d) = &card.deployment { (in_flight_badge(d)) }
			}
			@if !row {
				div class="ui-res-meta" {
					@if let Some(host) = &card.host {
						a href=(public_link(s, host)) class="ui-res-url" target="_blank" rel="noopener noreferrer" {
							span { (host) }
							(icon("external-link"))
						}
					} @else {
						span class="ui-res-none" { "No public address" }
					}
				}
			}
			p class="ui-res-sub" {
				span { (card.detail) @if unprotected { ", no backups" } }
				@if let Some((verb, at)) = when {
					span class="ui-res-when" { (verb) (relative_time(at, list.now)) }
				}
			}
			@if card.usage.is_some() { (metrics(card)) }
			@if !row { (memory_line(list, card)) }
		}
	}
}

/// What the cards look like while the list is being fetched again, so the page does not jump
/// when they arrive.
fn skeleton_rows() -> Markup {
	html! {
		div class="ui-res-skel" data-show="$_filtering" style="display: none" aria-hidden="true" {
			@for _ in 0..4 { (skeleton_row()) }
		}
	}
}

/// The buckets the search box keeps; the type filter picks among the other resources.
fn shown_buckets<'a>(list: &Listing<'a>, filter: &Filter) -> Vec<&'a Bucket> {
	let q = filter.q.to_lowercase();
	list.beside
		.buckets
		.iter()
		.filter(|b| filter.kind.is_none() && b.name.contains(&q))
		.collect()
}

/// A panel of rows: the databases and buckets, or the models. `extra` is rows of its own.
fn rows_panel(
	list: &Listing<'_>,
	title: &str,
	note: Option<&Markup>,
	cards: &[(usize, &ResourceCard)],
	extra: Option<&Markup>,
) -> Markup {
	html! {
		@if !cards.is_empty() || extra.is_some() {
			(region_card("ui-res-panel", "aria-label", title, html! {
				div class="ui-res-panel-h" {
					h2 class="cn-card-title" { (title) }
					@if let Some(note) = note { p { (note) } }
				}
				ul class="ui-res-rows" {
					@for (i, card) in cards {
						(resource(list, card, *i, true))
					}
					@if let Some(extra) = extra { (extra) }
				}
			}))
		}
	}
}

/// "Backed up 3 h ago": the newest backup of the databases shown, for someone who may read
/// backups.
fn backup_note(list: &Listing<'_>, databases: &[(usize, &ResourceCard)]) -> Option<Markup> {
	let backups = list.trends.backups.as_ref()?;
	let newest = databases
		.iter()
		.filter_map(|(_, c)| backups.get(&podkit_core::ids::DatabaseId(c.id)))
		.max();
	Some(html! {
		@if let Some(at) = newest { "Backed up " (relative_time(*at, list.now)) } @else { "No backup yet" }
	})
}

/// The region that polling and the filter re-render: the resources, or what stands in for
/// them.
fn grid(list: &Listing<'_>, filter: &Filter) -> Markup {
	let (ctx, view) = (list.ctx, list.view);
	let shown: Vec<&ResourceCard> = view.resources.iter().filter(|c| filter.keeps(c)).collect();
	let polling = shown.iter().any(|c| busy(c));
	let fragment = fragment_url(ctx.team.id, view.project.id, &view.environment.slug);
	let create = create_url(ctx.team.id, view.project.id, &view.environment.slug);
	let of = |kinds: &[ResourceKind]| -> Vec<(usize, &ResourceCard)> {
		shown
			.iter()
			.copied()
			.enumerate()
			.filter(|(_, c)| kinds.contains(&c.kind))
			.collect()
	};
	let cards = of(&[ResourceKind::Application, ResourceKind::Stack]);
	let databases = of(&[ResourceKind::Database]);
	let models = of(&[ResourceKind::Model]);
	html! {
		div id="resource-grid" class="ui-res-region" {
			(poll(&fragment, polling))
			@if view.resources.is_empty() {
				(empty_state(
					"rocket",
					&format!("Nothing in {} yet", view.environment.name),
					Some("Create an application, a database or a model. Each one shows up here with its status."),
					picker::can_create_any(ctx).then(|| picker::open_button(&create)).as_ref(),
				))
			} @else if shown.is_empty() {
				(empty_state(
					"search",
					"Nothing matches",
					Some("No resource in this environment fits the search and the type you picked."),
					Some(&html! {
						(Button::new("Clear the filter")
							.attr("data-on:click", format_args!("$q = ''; $type = 'all'; @get({})", js_string(&fragment))))
					}),
				))
			} @else {
				p class=(if filter.is_active() { "ui-res-count" } else { "ui-visually-hidden" }) aria-live="polite" {
					(shown.len()) @if shown.len() == 1 { " resource" } @else { " resources" }
					@if filter.is_active() { " match" }
				}
				(skeleton_rows())
				div class="ui-res-body" data-show="!$_filtering" {
					@if !cards.is_empty() {
						ul class="ui-res-list" aria-label="Applications" {
							@for (i, card) in &cards {
								(resource(list, card, *i, false))
							}
						}
					}
					// A filtered list shows only what matched; otherwise both panels stand,
					// so what is coming is where it will be.
					@let shown_buckets = shown_buckets(list, filter);
					@if !databases.is_empty() || !models.is_empty() || !shown_buckets.is_empty() {
						div class="ui-res-panels" {
							@let bucket_rows = (!shown_buckets.is_empty())
								.then(|| crate::pages::buckets::rows(ctx.team.id, view.project.id, &shown_buckets));
							(rows_panel(list, "Data", backup_note(list, &databases).as_ref(), &databases, bucket_rows.as_ref()))
							(rows_panel(list, "Models", None, &models, None))
						}
					}
				}
			}
			(volumes_panel(list, filter))
			(external_panel(list, filter))
		}
	}
}

// --- what is deploying, and the last day ------------------------------------------------

/// The newest deployment on its way, above everything else. The wrapper is always there, and
/// its id and the section's are stable, so the poll can fill, move and empty it without a
/// flicker.
fn deploy_banner(
	list: &Listing<'_>,
	records: &[DeploymentRecord],
	title: Option<&str>,
	shape: (bool, bool, Option<predeploy::State>),
) -> Markup {
	let mut flying = records
		.iter()
		.filter(|d| overview::deployment_in_flight(d.status));
	let newest = flying.next();
	let more = flying.count();
	html! {
		div id="env-deploy" class="contents" {
			@if let Some(d) = newest {
				@let href = format!(
					"{}/deployments/{}",
					app_url(list.ctx.team.id, list.view.project.id, d.application),
					d.id
				);
				@let serving = list.view.resources.iter().any(|c| {
					c.kind == ResourceKind::Application && c.id == d.application.0
						&& c.status == ResourceStatus::Deployment(DeploymentStatus::Running)
				});
				section id="env-deploy-banner" class="ui-res-deploy" aria-label="Deploying" {
					div class="ui-res-deploy-h" {
						h2 {
							a href=(href) { (d.name) }
							" is deploying"
							@if let Some(title) = title {
								" \u{201c}" (title) "\u{201d}"
							} @else if let Some(sha) = &d.commit {
								" " code { (overview::short_sha(sha)) }
							}
						}
						p {
							@if d.status == DeploymentStatus::Queued { "Queued. " }
							"Started " (relative_time(d.created_at, list.now))
							@if serving { ". The old version is still serving" }
							@if more > 0 { ". " (more) " more on the way" }
							"."
						}
					}
					@let (git, gated, predeploy) = shape;
					@let steps = Stages::new(git, gated, d.status, d.gate, predeploy);
					(stepper("Deployment steps", &steps.names, &Current::At(steps.number())))
				}
			}
		}
	}
}

/// What decides the steps of the deployment the banner names.
async fn shape_of(
	s: &AppState,
	records: &[DeploymentRecord],
) -> (bool, bool, Option<predeploy::State>) {
	let newest = records
		.iter()
		.find(|d| overview::deployment_in_flight(d.status));
	match newest {
		Some(d) => stages::shape(&s.db, d.application, d.id)
			.await
			.unwrap_or_default(),
		None => (false, false, None),
	}
}

/// The commit title of the deployment the banner names, when a push queued it.
async fn title_of(s: &AppState, ctx: &TeamCtx, records: &[DeploymentRecord]) -> Option<String> {
	let newest = records
		.iter()
		.find(|d| overview::deployment_in_flight(d.status))?;
	overview::commit_title(&s.db, ctx.user.id, ctx.team.id, newest.id)
		.await
		.ok()
		.flatten()
}

/// `61.4k`, `1.2M`, `950`.
fn compact(n: f64) -> String {
	if n >= 999_950.0 {
		format!("{:.1}M", n / 1e6)
	} else if n >= 1000.0 {
		format!("{:.1}k", n / 1e3)
	} else {
		format!("{n:.0}")
	}
}

/// Requests to the environment's applications over the last day, with a line where each
/// deployment started. An empty card when no proxy has reported any, never a flat line.
fn requests_card(list: &Listing<'_>, records: &[DeploymentRecord]) -> Markup {
	let requests = &list.trends.requests;
	if requests.is_empty() {
		return region_card(
			"ui-res-chart",
			"aria-label",
			"Requests",
			html! {
				h2 class="cn-card-title" { "Requests" }
				p class="ui-res-nodata" { "No requests recorded in the last 24 hours. They appear once a public address is visited." }
			},
		);
	}
	let total = compact(trends::request_total(requests, list.now));
	let (xs, values): (Vec<i64>, Vec<Option<f64>>) =
		requests.iter().map(|&(at, v)| (at, Some(v))).unzip();
	let to = list.now.unix_timestamp();
	let from = (list.now - trends::WINDOW).unix_timestamp();
	let marks: Vec<i64> = records
		.iter()
		.map(|d| d.created_at.unix_timestamp())
		.filter(|at| (from..=to).contains(at))
		.collect();
	let clock = |at: OffsetDateTime| format!("{:02}:{:02}", at.hour(), at.minute());
	region_card(
		"ui-res-chart",
		"aria-label",
		"Requests",
		html! {
				div class="ui-res-chart-h" {
					h2 class="cn-card-title" { (total) " requests in the last 24 hours" }
					@if !marks.is_empty() {
						p class="ui-res-deploys" { span aria-hidden="true" {} "Deploys" }
					}
				}
				(trend(&xs, &values, from, to, &marks))
				p class="ui-res-axis" aria-hidden="true" {
					span { "yesterday " (clock(list.now - trends::WINDOW)) }
					span { (clock(list.now - trends::WINDOW / 2)) }
					span { "now" }
				}
				p class="ui-visually-hidden" {
					"Requests over the last 24 hours, times in UTC. Deployments started in that time: "
					(marks.len()) "."
				}
		},
	)
}

/// Who holds the memory right now: one bar cut by resource, largest first, and the figures.
fn memory_card(list: &Listing<'_>) -> Markup {
	let mut parts: Vec<(&str, i64)> = list
		.view
		.resources
		.iter()
		.filter_map(|c| Some((c.name.as_str(), c.usage?.mem)))
		.filter(|(_, mem)| *mem > 0)
		.collect();
	if parts.is_empty() {
		return region_card(
			"ui-res-mem",
			"aria-label",
			"Memory",
			html! {
				h2 class="cn-card-title" { "Memory" }
				p class="ui-res-nodata" { "No memory readings yet. podkit samples what is running every 30 seconds." }
			},
		);
	}
	parts.sort_unstable_by_key(|p| std::cmp::Reverse(p.1));
	if parts.len() > 5 {
		let rest = parts.drain(4..).map(|p| p.1).sum();
		parts.push(("everything else", rest));
	}
	let used = parts.iter().map(|p| p.1).sum();
	region_card(
		"ui-res-mem",
		"aria-labelledby",
		"env-mem-h",
		html! {
				div class="ui-res-mem-h" {
					h2 id="env-mem-h" class="cn-card-title" { (format_memory(used)) " in use" }
					@if !list.trends.servers.is_empty() {
						p { "on " (list.trends.servers.join(", ")) }
					}
				}
				div class="ui-mem-bar" aria-hidden="true" {
					@for (i, (name, bytes)) in parts.iter().enumerate() {
						span data-n=(i + 1) style={ "flex-grow:" (bytes) } title={ (name) " " (format_memory(*bytes)) } {
							@if i < 3 { (name) }
						}
					}
				}
				ul class="ui-res-legend" {
					@for (i, (name, bytes)) in parts.iter().enumerate() {
						li {
							span class="ui-res-key" data-n=(i + 1) aria-hidden="true" {}
							span { (name) }
							span { (format_memory(*bytes)) }
						}
					}
				}
		},
	)
}

/// A card that is a landmark: `attr` names it (`aria-label` or `aria-labelledby`) and `class`
/// lays out what is in it.
fn region_card(class: &str, attr: &'static str, name: &str, body: Markup) -> Markup {
	Card::new()
		.flush()
		.class(class)
		.attr("role", "region")
		.attr(attr, name)
		.body(body)
		.render()
}

fn fragment_url(team: TeamId, project: ProjectId, slug: &str) -> String {
	format!("/teams/{team}/projects/{project}/{slug}/resources")
}

fn create_url(team: TeamId, project: ProjectId, slug: &str) -> String {
	format!("{}/create", env_url(team, project, slug))
}

fn filter_bar(view: &EnvironmentView, ctx: &TeamCtx, filter: &Filter) -> Markup {
	let page = env_url(ctx.team.id, view.project.id, &view.environment.slug);
	let fragment = fragment_url(ctx.team.id, view.project.id, &view.environment.slug);
	let get = format!("@get({})", js_string(&fragment));
	let kind = filter.kind.map_or("all", ResourceKind::slug);
	let type_select = [
		("all", "All types"),
		("application", "Applications"),
		("database", "Databases"),
		("model", "Models"),
		("stack", "Stacks"),
	]
	.into_iter()
	.fold(
		SelectField::new(Label("Filter by type"), "type").id("resource-type"),
		|select, (value, label)| select.option(value, label),
	);
	html! {
		details class="ui-res-find" open[filter.is_active()] {
		summary { (icon("search")) "Search and filter" }
		form method="get" action=(page) role="search" class="ui-res-filter"
			"data-on:submit"=(format!("evt.preventDefault(); {get}")) {
			(SearchField::new(Label("Search resources"), "q")
				.value(&filter.q)
				.placeholder("Search resources")
				.attr("autocomplete", "off")
				.flag("data-bind:q")
				.flag("data-indicator:_filtering")
				.attr("data-on:input__debounce.250ms", &get))
			div class="ui-res-type" {
				(type_select
					.selected(kind)
					.flag("data-bind:type")
					.flag("data-indicator:_filtering")
					.attr("data-on:change", &get))
			}
			noscript { (Button::new("Filter").submit()) }
		}
		}
	}
}

// --- menus, dialogs -------------------------------------------------------------------

/// A menu item that opens the dialog `id`.
fn dialog_item(label: &'static str, id: Id<'static>) -> Item<'static> {
	let open = format!(
		"$_error = ''; el.commandForElement || document.getElementById({}).showModal()",
		js_string(id.as_str())
	);
	Item::button(label).opens(id).attr("data-on:click", open)
}

/// The environment in view, beside the project's name: a menu of the project's environments
/// (a preview of a pull request is marked) and what can be done with them.
fn env_menu(ctx: &TeamCtx, view: &EnvironmentView, previews: &HashSet<EnvironmentId>) -> Markup {
	let can_create = ctx.perms.can(Action::Create, Resource::Project);
	let can_update = ctx.perms.can(Action::Update, Resource::Project);
	let can_delete = ctx.perms.can(Action::Delete, Resource::Project);
	let environments: Vec<(String, String, bool)> = view
		.environments
		.iter()
		.map(|e| {
			let name = if previews.contains(&e.id) {
				format!("preview · {}", e.name)
			} else {
				e.name.clone()
			};
			let href = env_url(ctx.team.id, view.project.id, &e.slug);
			(name, href, e.id == view.environment.id)
		})
		.collect();
	let label = format!("Environment: {}. Switch or change", view.environment.name);
	// The button draws the label it is given; its accessible name says what it does.
	let mut menu = Menu::new(Id::new("environment-menu"), Label(&view.environment.name))
		.attr("aria-label", label)
		.heading("Environments");
	for (name, href, current) in &environments {
		let mut item = Item::link(name, href);
		if *current {
			item = item.icon(icons::CHECK).attr("aria-current", "page");
		}
		menu = menu.item(item);
	}
	if can_create || can_update || can_delete {
		menu = menu.separator();
	}
	if can_create {
		menu = menu
			.item(dialog_item("New environment", CREATE_ENV).icon(icons::PLUS))
			.item(super::clone::menu_item());
	}
	if can_update {
		menu = menu.item(dialog_item("Rename", RENAME_ENV).icon(glyph("pencil")));
	}
	if can_delete {
		menu = menu.item(
			dialog_item("Delete", DELETE_ENV)
				.danger()
				.icon(icons::TRASH),
		);
	}
	menu.render()
}

/// The project's other pages.
fn project_menu(ctx: &TeamCtx, view: &EnvironmentView) -> Markup {
	let base = project_url(ctx.team.id, view.project.id);
	let label = format!("More for {}", view.project.name);
	let cron = format!("{base}/cron");
	let variables = format!("{base}/shared-variables");
	let iac = format!("{base}/iac");
	let bundle = format!("{base}/iac/bundle");
	let quadlet = crate::pages::quadlet::export_url(ctx.team.id, view.project.id);
	let mut menu = Menu::new(Id::new("project-menu"), Label(&label))
		.icon_only(icons::ELLIPSIS)
		.heading("Project");
	if ctx.perms.can(Action::Read, Resource::Cron) {
		menu = menu.item(Item::link("Scheduled tasks", &cron).icon(glyph("clock")));
	}
	if ctx.perms.can(Action::Read, Resource::EnvVar) {
		menu = menu.item(Item::link("Shared variables", &variables).icon(glyph("layers")));
	}
	menu.item(Item::link("Infrastructure as code", &iac).icon(glyph("file-text")))
		.item(Item::link("Export and import", &bundle).icon(glyph("download")))
		.item(Item::link("Eject to Quadlet", &quadlet).icon(glyph("package")))
		.render()
}

fn actions_url(team: TeamId, project: ProjectId, action: &str) -> String {
	format!("{}/environments{action}", project_url(team, project))
}

fn create_env_dialog(team: TeamId, project: ProjectId) -> Markup {
	let post = format!(
		"evt.preventDefault(); @post({})",
		js_string(&actions_url(team, project, ""))
	);
	Dialog::new(CREATE_ENV, "New environment")
		.description(
			"An environment holds its own applications, databases and models, such as staging next to production.",
		)
		.body(html! {
			form id="environment-create-form" class="flex flex-col gap-4" method="post" "data-on:submit"=(post) {
				(Input::new(Label("Name"), "newName")
					.required()
					.autocomplete("off")
					.placeholder("e.g. Staging")
					.attr("maxlength", 60)
					.flag("autofocus")
					.attr("data-bind", "newName")
					.attr("data-on:input", "$newSlug = $newName.toLowerCase().replace(/[^a-z0-9]+/g, '-').replace(/^-+|-+$/g, '').slice(0, 60)"))
				(Input::new(Label("Slug"), "newSlug")
					.required()
					.autocomplete("off")
					.placeholder("e.g. staging")
					.class("font-mono")
					.attr("maxlength", 60)
					.attr("data-bind", "newSlug"))
				(form_error())
			}
		})
		.footer(html! {
			(Button::new("Cancel").closes(CREATE_ENV))
			(submit_button("Create environment", "Creating\u{2026}", "environment-create-form"))
		})
		.render()
}

fn rename_env_dialog(team: TeamId, project: ProjectId) -> Markup {
	let post = format!(
		"evt.preventDefault(); @post({})",
		js_string(&actions_url(team, project, "/rename"))
	);
	Dialog::new(RENAME_ENV, "Rename environment")
		.description("Its slug and the links to it stay the same.")
		.body(html! {
			form id="environment-rename-form" class="flex flex-col gap-4" method="post" "data-on:submit"=(post) {
				(Input::new(Label("Name"), "envName")
					.required()
					.autocomplete("off")
					.attr("maxlength", 60)
					.flag("autofocus")
					.attr("data-bind", "envName"))
				(form_error())
			}
		})
		.footer(html! {
			(Button::new("Cancel").closes(RENAME_ENV))
			(submit_button("Save name", "Saving\u{2026}", "environment-rename-form"))
		})
		.render()
}

fn delete_env_dialog(team: TeamId, project: ProjectId, name: &str) -> Markup {
	let post = format!(
		"evt.preventDefault(); @post({})",
		js_string(&actions_url(team, project, "/delete"))
	);
	Dialog::new(DELETE_ENV, "Delete environment")
		.body(html! {
			form id="environment-delete-form" class="flex flex-col gap-4" method="post" "data-on:submit"=(post) {
				p {
					"Delete the " strong { (name) } " environment? An environment can only be deleted once it is empty, and a project keeps at least one."
				}
				(form_error())
			}
		})
		.footer(html! {
			(Button::new("Cancel").closes(DELETE_ENV).flag("autofocus"))
			(Button::new("Delete environment")
				.variant(Variant::Danger)
				.submit()
				.attr("form", "environment-delete-form")
				.attr("data-busy-label", "Deleting\u{2026}")
				.flag("data-indicator:_busy")
				.attr("data-attr:disabled", "$_busy"))
		})
		.render()
}

// --- pages ---------------------------------------------------------------------------

/// The project's name beside its environment menu, and the page's actions.
fn page_head(ctx: &TeamCtx, view: &EnvironmentView, previews: &HashSet<EnvironmentId>) -> Markup {
	let page = env_url(ctx.team.id, view.project.id, &view.environment.slug);
	let canvas = format!(
		"{}/canvas?env={}",
		project_url(ctx.team.id, view.project.id),
		view.environment.slug
	);
	html! {
		header class="ui-page-head" {
			div class="ui-page-title" {
				div class="ui-res-titlebar" {
					h1 { (view.project.name) }
					(env_menu(ctx, view, previews))
				}
			}
			div class="ui-page-actions" {
				nav class="ui-range" aria-label="View" {
					a class="ui-range-link" href=(page) aria-current="true" {
						(icon("file-text")) "List"
					}
					a class="ui-range-link" href=(canvas) {
						(icon("network")) "Canvas"
					}
				}
				(project_menu(ctx, view))
				@if ctx.perms.can(Action::Create, Resource::Volume) {
					(Button::new("New volume")
						.icon(glyph("hard-drive"))
						.opens(Id::new(crate::pages::new_volume::ID)))
				}
				@if picker::can_create_any(ctx) {
					(picker::open_button(&create_url(ctx.team.id, view.project.id, &view.environment.slug)))
				}
			}
		}
	}
}

/// The dialogs the environment menu opens, those the viewer may use.
fn env_dialogs(ctx: &TeamCtx, view: &EnvironmentView) -> Markup {
	let (team, project) = (ctx.team.id, view.project.id);
	html! {
		@if ctx.perms.can(Action::Create, Resource::Project) { (create_env_dialog(team, project)) }
		@if ctx.perms.can(Action::Update, Resource::Project) { (rename_env_dialog(team, project)) }
		@if ctx.perms.can(Action::Delete, Resource::Project) { (delete_env_dialog(team, project, &view.environment.name)) }
	}
}

/// What the design does not show on this page, folded away at its foot.
fn page_foot(
	ctx: &TeamCtx,
	view: &EnvironmentView,
	activity: Option<&Markup>,
	networks: &[podkit_core::networks::service::NetworkView],
	pool: &Markup,
) -> Markup {
	html! {
		div class="ui-res-more" {
			@if let Some(panel) = activity {
				details class="ui-disclosure" {
					summary { "Activity" }
					div { (panel) }
				}
			}
			details class="ui-disclosure" {
				summary { "Network and summary" }
				div class="ui-res-about" {
					(summary_lede(view))
					(network_line(ctx.team.id, networks))
				}
			}
			details class="ui-disclosure" {
				summary { "Servers for Auto placement" }
				div { (pool) }
			}
		}
	}
}

async fn render(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	pick: Pick<'_>,
	filter: &Filter,
) -> Result<Markup, Response> {
	let view = overview::environment_view(&s.db, ctx.user.id, ctx.team.id, project, pick)
		.await
		.map_err(|e| error::page(ctx, &e))?;
	let now = OffsetDateTime::now_utc();
	let badges = badges_of(s, ctx, &view).await;
	let trends = trends_of(s, ctx, &view).await;
	let week = week_of(s, ctx, &view).await;
	let records = records_of(s, ctx, &view).await;
	let activity = activity::load(s, ctx, &view, now, records.as_deref(), week).await;
	let records = records.unwrap_or_default();
	let can_create_env = ctx.perms.can(Action::Create, Resource::Project);
	// An environment's private network, one per server it has resources on.
	let env_networks = podkit_core::networks::service::for_environment(
		s,
		ctx.user.id,
		ctx.team.id,
		view.project.id,
		view.environment.id,
	)
	.await
	.unwrap_or_default();
	let mut signals = json!({
		"q": filter.q,
		"type": filter.kind.map_or("all", ResourceKind::slug),
		"newName": "",
		"newSlug": "",
		"envName": view.environment.name,
		"envId": view.environment.id.to_string(),
		"_error": "",
		"_filtering": false,
		"seen": seen_of(&view.resources),
	});
	let clone_dialog = if can_create_env {
		if let (Some(map), Some(extra)) = (
			signals.as_object_mut(),
			super::clone::signals().as_object().cloned(),
		) {
			map.extend(extra);
		}
		Some(super::clone::clone_dialog(s, ctx, view.project.id, &view.environment.name).await)
	} else {
		None
	};

	let previews = podkit_core::previews::service::environment_ids(s, ctx.team.id, view.project.id)
		.await
		.unwrap_or_default();
	let pool = super::pool::section(s, ctx, view.project.id, view.environment.id).await;
	let beside = beside_of(s, ctx, &view).await;
	let new_volume = new_volume_dialog(s, ctx, &view).await?;
	let list = Listing {
		s,
		ctx,
		view: &view,
		now,
		seen: None,
		badges: &badges,
		trends: &trends,
		beside: &beside,
	};
	let requests = requests_card(&list, &records);
	let memory = memory_card(&list);
	let title = title_of(s, ctx, &records).await;
	let shape = shape_of(s, &records).await;
	let body = html! {
		div class="ui-wide ui-res-page" data-signals=(signals.to_string()) {
			(page_head(ctx, &view, &previews))
			(deploy_banner(&list, &records, title.as_deref(), shape))
			@if !view.resources.is_empty() {
				div class="ui-res-charts" {
					(requests)
					(memory)
				}
				(filter_bar(&view, ctx, filter))
			}
			(grid(&list, filter))
			(page_foot(ctx, &view, activity.as_ref(), &env_networks, &pool))
			(env_dialogs(ctx, &view))
			@if let Some(dialog) = &new_volume { (dialog) }
			@if let Some(dialog) = &clone_dialog { (dialog) }
		}
	};
	Ok(app_page(
		ctx,
		&view.project.name,
		&crumbs(ctx, &view),
		&body,
	))
}

async fn default_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project)): Path<(TeamId, ProjectId)>,
	Query(q): Query<PageQuery>,
) -> Result<Markup, Response> {
	let pick = q
		.environment
		.map_or(Pick::Default, |id| Pick::Id(EnvironmentId(id)));
	render(&s, &ctx, project, pick, &Filter::new(&q.q, &q.kind)).await
}

async fn new_volume_dialog(
	s: &AppState,
	ctx: &TeamCtx,
	view: &EnvironmentView,
) -> Result<Option<Markup>, Response> {
	if !ctx.perms.can(Action::Create, Resource::Volume) {
		return Ok(None);
	}
	let (project, all, here) = (view.project.id, &view.environments, view.environment.id);
	crate::pages::new_volume::markup(s, ctx, project, all, Some(here), false)
		.await
		.map(Some)
		.map_err(|e| error::page(ctx, &e))
}

async fn env_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, slug)): Path<(TeamId, ProjectId, String)>,
	Query(q): Query<PageQuery>,
) -> Result<Markup, Response> {
	render(
		&s,
		&ctx,
		project,
		Pick::Slug(&slug),
		&Filter::new(&q.q, &q.kind),
	)
	.await
}

/// The grid alone, for the filter and for polling.
async fn resources(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, slug)): Path<(TeamId, ProjectId, String)>,
	ReadSignals(sig): ReadSignals<Option<FilterSignals>>,
) -> Response {
	let sig = sig.unwrap_or_default();
	match overview::environment_view(&s.db, ctx.user.id, ctx.team.id, project, Pick::Slug(&slug))
		.await
	{
		Ok(view) => {
			let filter = Filter::new(&sig.q, &sig.kind);
			// The page tells what it last showed; the rows whose status moved play the
			// change animation, then `seen` catches up so the next poll does not repeat it.
			let seen = (!sig.seen.is_empty()).then_some(sig.seen.as_str());
			let badges = badges_of(&s, &ctx, &view).await;
			let trends = trends_of(&s, &ctx, &view).await;
			let now = OffsetDateTime::now_utc();
			let beside = beside_of(&s, &ctx, &view).await;
			let list = Listing {
				s: &s,
				ctx: &ctx,
				view: &view,
				now,
				seen,
				badges: &badges,
				trends: &trends,
				beside: &beside,
			};
			// What is deploying, the summary and the activity move with the rows: refresh
			// them too.
			let week = week_of(&s, &ctx, &view).await;
			let records = records_of(&s, &ctx, &view).await;
			let flying = records.as_deref().unwrap_or_default();
			let title = title_of(&s, &ctx, flying).await;
			let mut events = sse::patch(&grid(&list, &filter))
				.and(sse::patch(&deploy_banner(
					&list,
					flying,
					title.as_deref(),
					shape_of(&s, flying).await,
				)))
				.and(sse::patch(&summary_lede(&view)));
			if let Some(panel) =
				activity::load(&s, &ctx, &view, now, records.as_deref(), week).await
			{
				events = events.and(sse::patch(&panel));
			}
			events
				.and(sse::signals(&json!({ "seen": seen_of(&view.resources) })))
				.into_response()
		}
		// A real 404 (not an SSE message): a poll that lost its environment stops.
		Err(e) => error::page(&ctx, &e),
	}
}

/// The create-resource picker: a page of its own, so it has room for what each choice
/// involves. Every link on it carries `?environment=<id>` into the create flows.
async fn create_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, slug)): Path<(TeamId, ProjectId, String)>,
) -> Result<Markup, Response> {
	let view =
		overview::environment_view(&s.db, ctx.user.id, ctx.team.id, project, Pick::Slug(&slug))
			.await
			.map_err(|e| error::page(&ctx, &e))?;
	if !picker::can_create_any(&ctx) {
		return Err(error::page(
			&ctx,
			&podkit_core::error::ServerError::Forbidden,
		));
	}
	let env_href = env_url(ctx.team.id, view.project.id, &view.environment.slug);
	let crumbs: Vec<Crumb<'_>> = vec![
		("Projects", Some(format!("/teams/{}/projects", ctx.team.id))),
		(view.project.name.as_str(), Some(env_href)),
		("Create resource", None),
	];
	let body = picker::page(&ctx, &view.project, &view.environment);
	Ok(app_page(&ctx, "Create resource", &crumbs, &body))
}

// --- environment actions -------------------------------------------------------------

#[derive(Deserialize)]
struct CreateSignals {
	#[serde(rename = "newName")]
	name: String,
	#[serde(rename = "newSlug")]
	slug: String,
}

async fn create_environment(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	Path((_, project)): Path<(TeamId, ProjectId)>,
	ReadSignals(sig): ReadSignals<CreateSignals>,
) -> Response {
	match environments::service::create(
		&s.db,
		ctx.user.id,
		ctx.team.id,
		project,
		&sig.name,
		&sig.slug,
	)
	.await
	{
		Ok(env) => {
			shell::flash(&cookies, Tone::Success, &format!("Created {}.", env.name));
			sse::redirect(&env_url(ctx.team.id, project, &env.slug)).into_response()
		}
		Err(e) => error::action(&e),
	}
}

#[derive(Deserialize)]
struct RenameSignals {
	#[serde(rename = "envId")]
	id: String,
	#[serde(rename = "envName")]
	name: String,
}

async fn rename_environment(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	Path((_, project)): Path<(TeamId, ProjectId)>,
	ReadSignals(sig): ReadSignals<RenameSignals>,
) -> Response {
	let Ok(id) = sig.id.parse::<i64>().map(EnvironmentId) else {
		return sse::error("Pick an environment to rename.").into_response();
	};
	match environments::service::rename(
		&s.db,
		ctx.user.id,
		ctx.team.id,
		project,
		id,
		&sig.name,
		None,
	)
	.await
	{
		Ok(env) => {
			shell::flash(
				&cookies,
				Tone::Success,
				&format!("Renamed to {}.", env.name),
			);
			sse::redirect(&env_url(ctx.team.id, project, &env.slug)).into_response()
		}
		Err(e) => error::action(&e),
	}
}

#[derive(Deserialize)]
struct DeleteSignals {
	#[serde(rename = "envId")]
	id: String,
}

async fn delete_environment(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	Path((_, project)): Path<(TeamId, ProjectId)>,
	ReadSignals(sig): ReadSignals<DeleteSignals>,
) -> Response {
	let Ok(id) = sig.id.parse::<i64>().map(EnvironmentId) else {
		return sse::error("Pick an environment to delete.").into_response();
	};
	// The refusal for an environment that still has resources is a `Conflict` that names
	// them; `error::action` puts it in the dialog's `_error` line.
	match environments::service::remove(&s, ctx.user.id, ctx.team.id, project, id).await {
		Ok(env) => {
			shell::flash(&cookies, Tone::Success, &format!("Deleted {}.", env.name));
			sse::redirect(&project_url(ctx.team.id, project)).into_response()
		}
		Err(e) => error::action(&e),
	}
}
