//! The application's own page: the deploy in progress, a day of requests, memory and processor,
//! the versions that ran, how it is set up and its uptime. Read-only: its buttons open the
//! dialogs of the header or post to the actions of the Deployments view.
//!
//! While a deploy is in flight the deploy card and the versions poll `overview/live`; the build
//! log tail is left alone by the patches and streams by itself.

use crate::live::stream_failure;
use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use chadcn::Attributes;
use chadcn_components::button::{Button, Size};
use chadcn_components::card::Card;
use chadcn_components::key_value::KeyValue;
use maud::{Markup, Render, html};
use time::{Duration, OffsetDateTime};

use super::chrome;
use super::deployments_tab::{
	gated, history_rows, message_of, rollback_button, short_sha, stages, state_in, trigger_label,
};
use super::header::{self, deployment_url, fail};
use super::{AppPath, Tab, app_url, load, page};
use crate::charts::{Unit, format_value, trend, usual_step};
use crate::components::{Status as Shape, empty_state, percent_text, uptime_strip};
use crate::extract::TeamCtx;
use crate::live::job_log;
use crate::pages::projects::cards::relative_time;
use crate::status::poll;
use crate::{error, sse};
use podkit_core::applications::service::{self as apps, ApplicationView};
use podkit_core::applications::{BuildStrategy, SourceKind};
use podkit_core::auth::SessionToken;
use podkit_core::auth::access::{Need, StreamAccess};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::deployments::DeploymentStatus;
use podkit_core::deployments::service::{self, DeploymentView};
use podkit_core::ids::{DeploymentId, ProjectId, TeamId};
use podkit_core::metrics::Range;
use podkit_core::metrics::ext::ExtPoint;
use podkit_core::metrics::service::{self as metrics, Target};
use podkit_core::projects::graph::{self, EdgeKind, NodeKey};
use podkit_core::projects::overview::ResourceKind;
use podkit_core::state::AppState;
use podkit_core::volumes::service as volumes;
use podkit_core::{autodeploy, replicas, uptime};

const APP: &str = "/teams/{team_id}/projects/{project_id}/apps/{app_id}";
/// How many versions the overview lists; the Deployments view has them all.
const VERSIONS: usize = 5;
/// The days the uptime strip covers.
const UPTIME_DAYS: i64 = 60;

pub fn router() -> Router<AppState> {
	let at = |path: &str| format!("{APP}{path}");
	Router::new()
		.route(&at(""), get(overview_page))
		.route(&at("/overview/live"), get(live))
		.route(&at("/deployments/{deployment_id}/log-tail"), get(log_tail))
}

/// Whether some release is live: the newest one, or the one before a deploy that is still in
/// flight or failed.
fn is_serving(rows: &[DeploymentView]) -> bool {
	rows.iter().any(|d| d.status == DeploymentStatus::Running)
}

// --- the deploy in progress ---------------------------------------------------------------

/// `#app-deploying`: the deployment in flight with its stages and the end of its build log, or
/// an empty hidden element when nothing is.
fn deploying(
	ctx: &TeamCtx,
	app: &ApplicationView,
	rows: &[DeploymentView],
	gated: bool,
	now: OffsetDateTime,
) -> Markup {
	let Some(d) = rows.first().filter(|d| d.in_flight()) else {
		return html! { div id="app-deploying" hidden {} };
	};
	let base = app_url(ctx.team.id, app.project_id, app.id);
	let url = deployment_url(&base, d.id);
	let serving = is_serving(rows);
	let can_cancel = ctx.perms.can(Action::Update, Resource::Deployment) && d.can_cancel();
	let tail = format!("build-tail-{}", d.id);
	let load_tail = format!("@get({})", sse::js_string(&format!("{url}/log-tail")));
	let title = format!(
		"Deploying {}",
		match (&d.commit_message, &d.commit_sha) {
			(Some(message), _) => format!("\u{201c}{message}\u{201d}"),
			(None, Some(sha)) => short_sha(sha).to_owned(),
			(None, None) => format!("#{}", d.id),
		}
	);
	let cancel = can_cancel.then(|| {
		Button::new("Cancel deploy")
			.class("ui-cancel")
			.attr(
				"data-on:click",
				format!("@post({})", sse::js_string(&format!("{url}/cancel"))),
			)
			.render()
	});
	Card::new()
		.title(&title)
		.action(cancel.unwrap_or_default())
		.active(true)
		.attr("id", "app-deploying")
		.attr("role", "region")
		.attr("aria-label", &title)
		.body(html! {
			div class="flex flex-col gap-4" {
				(poll(&format!("{base}/overview/live"), true))
				p class="ui-box-sub" {
					@if let Some(started) = d.started_at { "Started " (relative_time(started, now)) "." }
					@else { "Queued " (relative_time(d.created_at, now)) "." }
					@if serving { " The old version is still serving." }
				}
				(stages(d, app.source_kind != SourceKind::Image, gated))
				// Its own id per deployment: patches leave the streamed lines alone, and the next
				// deployment gets a new box.
				div id={ "tail-box-" (d.id) } class="ui-tail" data-ignore-morph role="group" aria-label="Build log, newest lines" {
					div id=(tail) "data-init"=(load_tail) {}
				}
				div { a class="ui-box-link" href=(url) { "Open the full log" } }
			}
		})
		.render()
}

// --- the last 24 hours ----------------------------------------------------------------------

/// Requests served over the window: each reading's rate over the usual step between readings.
/// `None` without an HTTP reading.
fn request_total(points: &[ExtPoint]) -> Option<f64> {
	let xs: Vec<i64> = points.iter().map(|p| p.at).collect();
	let step = usual_step(&xs)?;
	points
		.iter()
		.filter_map(|p| p.req_rate)
		.reduce(|a, b| a + b)
		.map(|sum| sum * step as f64)
}

/// `950`, `48.2k`, `1.3M`.
fn count(n: f64) -> String {
	if n >= 999_950.0 {
		format!("{:.1}M", n / 1_000_000.0)
	} else if n >= 999.5 {
		format!("{:.1}k", n / 1000.0)
	} else {
		format!("{n:.0}")
	}
}

struct Figure<'a> {
	title: &'a str,
	value: String,
	unit: String,
	/// Whether the chart draws the deployments.
	deploys: bool,
}

fn figure(f: &Figure<'_>, chart: &Markup) -> Markup {
	let key = html! { @if f.deploys { span class="ui-figure-key" { "Deploys" } } };
	Card::new()
		.title(f.title)
		.action(key)
		.class("ui-figure")
		.attr("role", "region")
		.attr("aria-label", f.title)
		.body(html! {
			p class="ui-figure-value" { b { (f.value) } " " span { (f.unit) } }
			(chart)
			p class="ui-figure-x" aria-hidden="true" { span { "24 h ago" } span { "now" } }
		})
		.render()
}

/// The three cards: requests, memory and processor over the last 24 hours. Nothing for someone
/// who may not read the application's readings.
async fn figures(s: &AppState, ctx: &TeamCtx, app: &ApplicationView, serving: bool) -> Markup {
	let (user, team) = (ctx.user.id, ctx.team.id);
	let target = Target::Application(app.project_id, app.id);
	let points = metrics::application(&s.db, user, team, app.project_id, app.id, Range::Day).await;
	let extras = metrics::extras(&s.db, user, team, target, Range::Day).await;
	let (Ok(points), Ok(extras)) = (points, extras) else {
		return html! {};
	};
	let now = OffsetDateTime::now_utc().unix_timestamp();
	let from = now - Range::Day.duration().whole_seconds();
	let marks: Vec<i64> = extras.deploys.iter().map(|d| d.at).collect();
	let dash = || "\u{2014}".to_owned();
	// A stopped application has a history but no reading of now.
	let last = points.last().filter(|_| serving);
	let xs: Vec<i64> = points.iter().map(|p| p.at).collect();
	let mem: Vec<Option<f64>> = points.iter().map(|p| Some(p.mem as f64)).collect();
	let cpu: Vec<Option<f64>> = points.iter().map(|p| p.cpu).collect();
	let http: Vec<i64> = extras.points.iter().map(|p| p.at).collect();
	let rate: Vec<Option<f64>> = extras.points.iter().map(|p| p.req_rate).collect();
	let total = request_total(&extras.points);
	html! {
		div class="ui-figures" {
			(figure(
				&Figure { title: "Requests", value: total.map_or_else(dash, count), unit: "in 24 hours".to_owned(), deploys: total.is_some() && !marks.is_empty() },
				&if total.is_some() {
					trend(&http, &rate, from, now, &marks)
				} else {
					html! { p class="ui-figure-none" { "No requests recorded. They show up once the application has a domain and someone visits it." } }
				},
			))
			(figure(
				&Figure {
					title: "Memory",
					value: last.map_or_else(dash, |p| format_value(Unit::Bytes, p.mem as f64)),
					unit: app.memory_limit_mb.map_or_else(
						|| "in use".to_owned(),
						|mb| format!("of {}", format_value(Unit::Bytes, f64::from(mb) * 1024.0 * 1024.0)),
					),
					deploys: false,
				},
				&trend(&xs, &mem, from, now, &[]),
			))
			(figure(
				&Figure {
					title: "Processor",
					value: last.and_then(|p| p.cpu).map_or_else(dash, |c| format_value(Unit::Percent, c)),
					// The sampler reads a container's share of the whole host.
					unit: "of the server".to_owned(),
					deploys: false,
				},
				&trend(&xs, &cpu, from, now, &[]),
			))
		}
	}
}

// --- versions -------------------------------------------------------------------------------

/// `#app-versions`: the newest deployments, each with the way back to it or to its failure.
fn versions(
	ctx: &TeamCtx,
	app: &ApplicationView,
	rows: &[DeploymentView],
	now: OffsetDateTime,
) -> Markup {
	let base = app_url(ctx.team.id, app.project_id, app.id);
	let can_create = ctx.perms.can(Action::Create, Resource::Deployment);
	let all = html! {
		@if !rows.is_empty() {
			a class="ui-box-link" href={ (base) "/deployments" } { "All deployments" }
		}
	};
	let list = html! {
			@if rows.is_empty() {
				(empty_state("rocket", "Nothing has been deployed yet.", Some("Deploy it and every attempt shows up here."), None))
			} @else {
				ul {
					@for d in rows.iter().take(VERSIONS) {
						@let url = deployment_url(&base, d.id);
						@let (shape, word) = state_in(rows, d);
						li class="ui-version" {
							div class="ui-version-id" {
								a href=(url) { (message_of(d)) }
								p {
									@if let Some(sha) = &d.commit_sha { code { (short_sha(sha)) } ", " }
									(trigger_label(&d.trigger)) ", " (relative_time(d.created_at, now))
								}
							}
							(chrome::dot(shape, &word))
							div class="ui-version-act" {
								@if shape == Shape::Failed {
									(Button::link("See why", &url).size(Size::Small))
								} @else if can_create && d.can_rollback() {
									(rollback_button(d.id, "Go back"))
								}
							}
						}
					}
				}
			}
	};
	Card::new()
		.title("Versions")
		.action(all)
		.class("ui-versions")
		.attr("id", "app-versions")
		.attr("role", "region")
		.attr("aria-label", "Versions")
		.body(list)
		.render()
}

/// A card of the overview that names its region by its title.
fn panel(title: &str, action: Markup, body: Markup) -> Markup {
	Card::new()
		.title(title)
		.action(action)
		.attr("role", "region")
		.attr("aria-label", title)
		.body(body)
		.render()
}

// --- setup ----------------------------------------------------------------------------------

/// When a push deploys this application, in words.
async fn deploys_on(s: &AppState, ctx: &TeamCtx, app: &ApplicationView) -> Option<String> {
	let view = autodeploy::service::get(s, ctx.user.id, ctx.team.id, app.project_id, app.id)
		.await
		.ok()?;
	Some(match view.settings {
		Some(rules) if !rules.enabled => "by hand".to_owned(),
		// A connected provider sends the pushes itself.
		rules if app.git_provider_id.is_some() => {
			let branches = rules.map(|r| r.branch_patterns).unwrap_or_default();
			if branches.is_empty() {
				format!("on every push to {}", app.git_ref)
			} else {
				format!("on every push to {}", branches.join(", "))
			}
		}
		_ => "by hand, or by its webhook".to_owned(),
	})
}

async fn setup(s: &AppState, ctx: &TeamCtx, app: &ApplicationView) -> Markup {
	let base = app_url(ctx.team.id, app.project_id, app.id);
	let mut rows: Vec<(&str, String)> = Vec::new();
	match app.source_kind {
		SourceKind::Git => {
			rows.push((
				"Builds from",
				match app.build_strategy {
					BuildStrategy::Dockerfile => app.dockerfile_path.clone(),
					BuildStrategy::Nixpacks => "Nixpacks".to_owned(),
					BuildStrategy::Railpack => "Railpack".to_owned(),
					BuildStrategy::Static => "a static build".to_owned(),
				},
			));
			if let Some(when) = deploys_on(s, ctx, app).await {
				rows.push(("Deploys", when));
			}
		}
		SourceKind::Image => rows.push(("Image", app.image.clone().unwrap_or_default())),
		SourceKind::Upload => {
			rows.push(("Source", header::upload_line(app)));
			rows.push((
				"Deploys",
				"by `podkit up`; no webhook, auto-deploy or previews".to_owned(),
			));
		}
	}
	rows.push(("Port", app.container_port.to_string()));
	if let Ok(copies) =
		replicas::service::settings(&s.db, ctx.user.id, ctx.team.id, app.project_id, app.id).await
	{
		rows.push(("Copies", copies.config.replicas.to_string()));
	}
	rows.push((
		"Memory limit",
		app.memory_limit_mb.map_or_else(
			|| "none".to_owned(),
			|mb| format_value(Unit::Bytes, f64::from(mb) * 1024.0 * 1024.0),
		),
	));
	rows.push(("Server", app.server_name.clone()));
	let uses = uses(s, ctx, app).await;
	if !uses.is_empty() {
		rows.push(("Uses", uses.join(", ")));
	}
	let edit = html! {
		@if ctx.perms.can(Action::Update, Resource::Application) {
			a class="ui-box-link" href={ (base) "/settings" } { "Edit" }
		}
	};
	panel(
		"Setup",
		edit,
		html! {
			(rows.iter().fold(KeyValue::new().class("ui-setup-list"), |list, (name, value)| list.row(name, html! { (value) })))
		},
	)
}

/// The names of what the application uses: the databases and models linked to it and the
/// paths of its volumes. Only what the reader may see, and nothing when the lookup fails,
/// which must not take the page down.
async fn uses(s: &AppState, ctx: &TeamCtx, app: &ApplicationView) -> Vec<String> {
	let (user, team) = (ctx.user.id, ctx.team.id);
	let mut names = Vec::new();
	if let Ok(g) = graph::build(s, user, team, app.project_id).await {
		let me = NodeKey::new(ResourceKind::Application, app.id.0);
		for edge in g.edges_of(me) {
			if edge.from == me
				&& edge.kind != EdgeKind::Network
				&& let Some(node) = g.node(edge.to)
				&& !names.contains(&node.name)
			{
				names.push(node.name.clone());
			}
		}
	}
	if let Ok(list) = volumes::list(&s.db, user, team, app.project_id, app.id).await {
		names.extend(list.into_iter().map(|v| v.mount_path));
	}
	names
}

// --- uptime ---------------------------------------------------------------------------------

/// The application's uptime over the last [`UPTIME_DAYS`] days, when one of the team's checks
/// watches it and has run, for someone who may read uptime.
async fn uptime_card(s: &AppState, ctx: &TeamCtx, app: &ApplicationView) -> Markup {
	let (user, team) = (ctx.user.id, ctx.team.id);
	let now = OffsetDateTime::now_utc();
	let Ok(checks) = uptime::service::checks(&s.db, user, team).await else {
		return html! {};
	};
	let Some(check) = checks
		.iter()
		.find(|c| c.application_id == Some(app.id) && c.enabled)
	else {
		return uptime_prompt(
			ctx,
			"No uptime check watches this application, so there is no history to show.",
		);
	};
	let days = uptime::service::check_days(&s.db, user, team, check.id, UPTIME_DAYS, now).await;
	let incidents = uptime::service::incidents(&s.db, user, team, check.id, 100).await;
	let (Ok(days), Ok(incidents)) = (days, incidents) else {
		return html! {};
	};
	let (ok, total) = days.iter().fold((0.0, 0.0), |(ok, total), d| {
		(ok + f64::from(d.ok), total + f64::from(d.total))
	});
	if total <= 0.0 {
		return uptime_prompt(
			ctx,
			"The check has not run yet. Its results show up here once it has.",
		);
	}
	let since = now - Duration::days(UPTIME_DAYS);
	let outages: Vec<Duration> = incidents
		.iter()
		.filter(|i| i.ended_at.is_none_or(|end| end > since))
		.map(|i| i.ended_at.unwrap_or(now) - i.started_at.max(since))
		.collect();
	let down = chrome::span(outages.iter().copied().fold(Duration::ZERO, |a, b| a + b));
	let summary = match outages.len() {
		0 => "No outages".to_owned(),
		1 => format!("1 outage, {down}"),
		n => format!("{n} outages, {down} in all"),
	};
	let label = format!(
		"Up {} of the last {UPTIME_DAYS} days",
		percent_text(ok * 100.0 / total)
	);
	panel(
		&label,
		html! { span class="ui-box-sub" { (summary) } },
		uptime_strip(&days, UPTIME_DAYS, now.date(), &label),
	)
}

/// The card before there is history: why it is empty and where to set a check up.
fn uptime_prompt(ctx: &TeamCtx, why: &str) -> Markup {
	panel(
		"Uptime",
		html! {
			a class="ui-box-link" href={ "/teams/" (ctx.team.id) "/uptime" } {
				@if ctx.perms.can(Action::Create, Resource::Uptime) { "Add a check" }
				@else { "Uptime checks" }
			}
		},
		html! { p class="ui-box-sub" { (why) } },
	)
}

// --- the page and its stream ----------------------------------------------------------------

async fn overview_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app)): AppPath,
) -> Result<Markup, Response> {
	let (project, app) = load(&s, &ctx, project, app).await?;
	// Someone who may not read deployments lands on the settings instead of a refusal.
	if !Tab::Overview.allowed(&ctx) {
		let to = format!("{}/settings", app_url(ctx.team.id, project.id, app.id));
		return Err(Redirect::to(&to).into_response());
	}
	let rows = history_rows(&s, &ctx, project.id, app.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let now = OffsetDateTime::now_utc();
	let gated = gated(&s, &ctx, &app).await;
	let content = html! {
		(deploying(&ctx, &app, &rows, gated, now))
		(figures(&s, &ctx, &app, is_serving(&rows)).await)
		div class="ui-overview-pair" {
			(versions(&ctx, &app, &rows, now))
			(setup(&s, &ctx, &app).await)
		}
		(uptime_card(&s, &ctx, &app).await)
	};
	Ok(page(&s, &ctx, &project, &app, Tab::Overview, &content).await)
}

/// What the deploy card polls: itself and the versions. The header polls itself.
async fn live(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app)): AppPath,
) -> Response {
	let result = async {
		let view = apps::get(&s.db, ctx.user.id, ctx.team.id, project, app).await?;
		let rows = history_rows(&s, &ctx, project, app).await?;
		Ok::<_, podkit_core::error::ServerError>((view, rows))
	}
	.await;
	match result {
		Ok((view, rows)) => {
			let now = OffsetDateTime::now_utc();
			let gated = gated(&s, &ctx, &view).await;
			sse::patch(&deploying(&ctx, &view, &rows, gated, now))
				.and(sse::patch(&versions(&ctx, &view, &rows, now)))
				.into_response()
		}
		Err(e) => fail(&e),
	}
}

/// The build log of a deployment into the deploy card's tail.
async fn log_tail(
	State(s): State<AppState>,
	ctx: TeamCtx,
	token: SessionToken,
	Path((_, project, app, id)): Path<(
		TeamId,
		ProjectId,
		podkit_core::ids::ApplicationId,
		DeploymentId,
	)>,
) -> Response {
	let target = format!("build-tail-{id}");
	match service::build_log_job(&s.db, ctx.user.id, ctx.team.id, project, app, id).await {
		Ok(job) => job_log(
			&s,
			job,
			&target,
			StreamAccess::watch(
				&s,
				token,
				ctx.user.id,
				ctx.team.id,
				Need::Role(Action::Read, Resource::Deployment),
			),
		),
		Err(e) => stream_failure(&e, &target),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn point(at: i64, req_rate: Option<f64>) -> ExtPoint {
		ExtPoint {
			at,
			req_rate,
			..ExtPoint::default()
		}
	}

	#[test]
	fn requests_add_up_over_the_readings_and_a_hole_adds_nothing() {
		let points = [
			point(0, Some(2.0)),
			point(30, Some(1.0)),
			point(60, None),
			point(90, Some(1.0)),
			// An hour without readings counts no requests.
			point(3690, Some(1.0)),
		];
		assert_eq!(request_total(&points), Some(150.0));
		assert_eq!(request_total(&[point(0, Some(2.0))]), None);
		assert_eq!(request_total(&[point(0, None), point(30, None)]), None);
		assert_eq!(count(950.0), "950");
		assert_eq!(count(48_200.0), "48.2k");
		assert_eq!(count(1_300_000.0), "1.3M");
	}
}
