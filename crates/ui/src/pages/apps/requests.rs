//! The Requests tab: what the proxy served the application, with filters, figures and a live
//! tail, and the switch that records it. The filters are a GET form, so the page works and
//! survives a reload without script; the tail patches the results in place.

use std::convert::Infallible;
use std::time::Duration;

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::response::sse::{Event, KeepAlive};
use axum::response::{IntoResponse, Response, Sse};
use axum::routing::get;
use datastar::axum::ReadSignals;
use datastar::prelude::{PatchElements, PatchSignals};
use futures_util::stream;
use maud::{Markup, html};
use proto::requests::{RequestEntry, RequestSearchResult};
use serde::Deserialize;
use serde_json::json;
use time::OffsetDateTime;

use super::{AppPath, Tab, app_url, forbid_unless_allowed, load, page};
use crate::components::{
	BUTTON, BUTTON_OUTLINE, BannerKind, CHECKBOX, INPUT, LABEL, SELECT, Stat, notice, stat_strip,
};
use crate::error;
use crate::extract::TeamCtx;
use crate::sse::{self, js_string};
use podkit_core::auth::SessionToken;
use podkit_core::auth::access::{Need, StreamAccess};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::error::ServerError;
use podkit_core::ids::{ApplicationId, ProjectId, TeamId};
use podkit_core::request_log::service::{self, Filter, SettingsInput, View, client_ip_word};
use podkit_core::state::AppState;

/// Rows the page shows.
const ROWS: u32 = 200;
/// How often the live tail asks again, and how long it goes on.
const TAIL_EVERY: Duration = Duration::from_secs(2);
const TAIL_FOR: Duration = Duration::from_secs(3600);
const RANGES: [(&str, &str, i64); 4] = [
	("15m", "Last 15 minutes", 900),
	("1h", "Last hour", 3600),
	("24h", "Last 24 hours", 86_400),
	("7d", "Last 7 days", 604_800),
];
const RETENTIONS: [(i32, &str); 5] = [
	(1, "1 hour"),
	(6, "6 hours"),
	(24, "24 hours"),
	(72, "3 days"),
	(168, "7 days"),
];
const METHODS: [&str; 7] = ["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"];

pub fn router() -> Router<AppState> {
	Router::new()
		.route(
			"/teams/{team_id}/projects/{project_id}/apps/{app_id}/requests",
			get(requests_page).post(save),
		)
		.route(
			"/teams/{team_id}/projects/{project_id}/apps/{app_id}/requests/stream",
			get(tail),
		)
}

/// What the address carries.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct Params {
	q: String,
	status: String,
	method: String,
	path: String,
	min_ms: String,
	range: String,
	tail: Option<String>,
}

impl Params {
	fn range(&self) -> (&'static str, i64) {
		RANGES
			.iter()
			.find(|r| r.0 == self.range)
			.map_or(("1h", 3600), |r| (r.0, r.2))
	}

	fn tails(&self) -> bool {
		self.tail.as_deref() == Some("1")
	}

	fn filter(&self, now: OffsetDateTime) -> Result<Filter, ServerError> {
		let set = |v: &str| (!v.trim().is_empty()).then(|| v.trim().to_owned());
		let min_ms = set(&self.min_ms)
			.map(|v| {
				v.parse::<f64>().map_err(|_| {
					ServerError::Validation(
						"the minimum duration is a number of milliseconds".to_owned(),
					)
				})
			})
			.transpose()?;
		let since = now.unix_timestamp().saturating_sub(self.range().1) * 1000;
		Ok(Filter {
			status: set(&self.status),
			method: set(&self.method),
			path: set(&self.path),
			min_ms,
			q: set(&self.q),
			since: Some(since),
			until: None,
			limit: Some(ROWS),
		})
	}

	fn query_string(&self) -> String {
		url::form_urlencoded::Serializer::new(String::new())
			.append_pair("q", &self.q)
			.append_pair("status", &self.status)
			.append_pair("method", &self.method)
			.append_pair("path", &self.path)
			.append_pair("min_ms", &self.min_ms)
			.append_pair("range", self.range().0)
			.finish()
	}
}

fn choice(value: &str, label: &str, current: &str) -> Markup {
	html! { option value=(value) selected[value == current] { (label) } }
}

fn filters(action: &str, p: &Params) -> Markup {
	html! {
		search {
			form class="ui-filter" method="get" action=(action) aria-label="Filter requests" {
				input class={ (INPUT) " ui-requests-query font-mono" } type="search" name="q" value=(p.q) maxlength="500"
					aria-label="Text" placeholder="Find text" autocomplete="off"
					autocapitalize="none" autocorrect="off" spellcheck="false";
				input class={ (INPUT) " ui-requests-path font-mono" } type="text" name="path" value=(p.path) maxlength="2048"
					aria-label="Path starts with" placeholder="Path starts with /" autocomplete="off"
					autocapitalize="none" autocorrect="off" spellcheck="false";
				input class={ (INPUT) " ui-requests-ms" } type="number" name="min_ms" value=(p.min_ms) min="0" step="any"
					inputmode="numeric" aria-label="Minimum duration in milliseconds" placeholder="Min ms";
				select class={ (SELECT) " ui-requests-pick" } name="status" aria-label="Status" {
					button { selectedcontent {} }
					(choice("", "All statuses", &p.status))
					@for class in ["2xx", "3xx", "4xx", "5xx"] { (choice(class, class, &p.status)) }
				}
				select class={ (SELECT) " ui-requests-pick" } name="method" aria-label="Method" {
					button { selectedcontent {} }
					(choice("", "All methods", &p.method))
					@for method in METHODS { (choice(method, method, &p.method)) }
				}
				select class={ (SELECT) " ui-requests-pick" } name="range" aria-label="Range" {
					button { selectedcontent {} }
					@for (word, label, _) in RANGES { (choice(word, label, p.range().0)) }
				}
				div class="ui-check" {
					input id="requests-tail" type="checkbox" class=(CHECKBOX) name="tail" value="1" checked[p.tails()];
					label for="requests-tail" class="cursor-pointer" { "Live tail" }
				}
				button type="submit" class=(BUTTON_OUTLINE) { "Search" }
			}
		}
	}
}

fn when(ts_ms: i64) -> String {
	OffsetDateTime::from_unix_timestamp(ts_ms.div_euclid(1000)).map_or_else(
		|_| String::new(),
		|t| {
			format!(
				"{:02}-{:02} {:02}:{:02}:{:02}",
				u8::from(t.month()),
				t.day(),
				t.hour(),
				t.minute(),
				t.second()
			)
		},
	)
}

fn took(ms: f64) -> String {
	if ms < 10.0 {
		format!("{ms:.1} ms")
	} else {
		format!("{ms:.0} ms")
	}
}

fn size(bytes: u64) -> String {
	#[allow(clippy::cast_precision_loss, reason = "shown to one decimal")]
	let b = bytes as f64;
	match bytes {
		0..1024 => format!("{bytes} B"),
		1024..1_048_576 => format!("{:.1} KB", b / 1024.0),
		_ => format!("{:.1} MB", b / 1_048_576.0),
	}
}

fn row(e: &RequestEntry) -> Markup {
	let tone = match e.status {
		500.. => "text-destructive",
		400..500 => "text-warning",
		_ => "text-success",
	};
	html! {
		tr {
			td class="whitespace-nowrap font-mono text-muted-foreground" { (when(e.ts)) }
			td { code { (e.method) } }
			td class="ui-requests-path-cell font-mono" title={ (e.host) (e.path) } { (e.path) }
			td class={ "font-mono " (tone) } { (e.status) }
			td class="whitespace-nowrap font-mono" { (took(e.duration_ms)) }
			td class="whitespace-nowrap font-mono" { (size(e.bytes)) }
			td class="font-mono text-muted-foreground" { (e.client) }
		}
	}
}

/// The figures and the table: what the live tail replaces.
fn results(found: &Result<RequestSearchResult, String>) -> Markup {
	let found = match found {
		Ok(found) => found,
		Err(why) => {
			return html! { div id="requests-results" { p class="ui-hint" role="alert" { (why) } } };
		}
	};
	let summary = &found.summary;
	let dash = "\u{2014}";
	let matched = summary.matched.to_string();
	let errors = summary.errors_5xx.to_string();
	let p95 = summary.p95_ms.map_or_else(|| dash.to_owned(), took);
	let p50 = summary.p50_ms.map(|ms| format!("p50 {}", took(ms)));
	let (busiest, share) = match &summary.busiest_path {
		Some((path, n)) if summary.matched > 0 => (
			path.clone(),
			Some(format!("{}% of requests", n * 100 / summary.matched)),
		),
		_ => (dash.to_owned(), None),
	};
	let stats = [
		Stat {
			label: "Requests",
			value: &matched,
			sub: None,
		},
		Stat {
			label: "5xx",
			value: &errors,
			sub: None,
		},
		Stat {
			label: "p95",
			value: &p95,
			sub: p50.as_deref(),
		},
		Stat {
			label: "Busiest path",
			value: &busiest,
			sub: share.as_deref(),
		},
	];
	html! {
		div id="requests-results" class="flex min-w-0 flex-col gap-4" {
			(stat_strip("Request figures", &stats))
			section class="ui-box" aria-labelledby="requests-title" {
				h2 id="requests-title" class="ui-box-title" { "Requests" }
				@if found.partial {
					p class="ui-hint" { "The server stopped reading early: older requests and the figures are incomplete." }
				}
				@if found.truncated {
					p class="ui-hint" { "The newest " (found.entries.len()) " are shown." }
				}
				div class="ui-table-wrap" {
					table class="ui-table" {
						caption class="ui-visually-hidden" { "Requests, newest first, times in UTC" }
						thead { tr {
							@for header in ["Time (UTC)", "Method", "Path", "Status", "Took", "Size", "Client"] {
								th scope="col" { (header) }
							}
						} }
						tbody {
							@if found.entries.is_empty() {
								tr { td colspan="7" { "No requests match." } }
							}
							@for e in found.entries.iter().rev() { (row(e)) }
						}
					}
				}
			}
		}
	}
}

fn banner(view: &View) -> Markup {
	let kept = |hours: i32| {
		RETENTIONS
			.iter()
			.find(|r| r.0 == hours)
			.map_or_else(|| format!("{hours} hours"), |r| r.1.to_owned())
	};
	if let Some(why) = &view.unavailable {
		return notice(
			BannerKind::Warning,
			&html! { b { "Requests cannot be recorded" } p { (why) } },
			None,
		);
	}
	let settings = view.settings;
	if !settings.enabled {
		return notice(
			BannerKind::Info,
			&html! { b { "Request logging is off" } p { "No new requests are stored. Lines recorded earlier are kept until they expire." } },
			None,
		);
	}
	let client = match client_ip_word(settings.client_ip) {
		"full" => "the client address",
		"masked" => "the client address cut to its network",
		_ => "no client address",
	};
	notice(
		BannerKind::Info,
		&html! {
			b { "Recording requests" }
			p {
				"Each request is kept for " (kept(settings.retention_hours)) ": time, method, host, path, status, duration, size and "
				(client) @if settings.keep_query { ", with the query string" } ". Never headers, bodies or cookies."
			}
			@if view.awaiting_deploy {
				p { "Redeploy to start: the proxy records an application's requests from its next deploy." }
			}
		},
		None,
	)
}

fn recording(base: &str, view: &View, can_update: bool) -> Markup {
	let s = view.settings;
	let post = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{base}/requests"))
	);
	let signals = json!({
		"rq_on": s.enabled,
		"rq_keep": s.retention_hours.to_string(),
		"rq_client": client_ip_word(s.client_ip),
		"rq_query": s.keep_query,
		"_error": "",
	})
	.to_string();
	html! {
		section class="ui-box" aria-labelledby="recording-title" {
			div {
				h2 id="recording-title" class="ui-box-title" { "Recording" }
				p class="ui-box-sub" { "Per application. The proxy writes the log, so the application changes nothing." }
			}
			@if can_update {
				form class="flex flex-col gap-4" data-signals=(signals) "data-on:submit"=(post) {
					div class="ui-check-row" {
						input id="record-requests" type="checkbox" switch role="switch" class="ui-switch" "data-bind:rq_on";
						div class="min-w-0" {
							label for="record-requests" class="ui-check-title" { "Record requests" }
							small { "Off by default: paths and client addresses can be personal data." }
						}
					}
					div class="grid grid-cols-1 gap-4 sm:grid-cols-2" {
						label class=(LABEL) {
							"Keep for"
							select class=(SELECT) "data-bind:rq_keep" {
								button { selectedcontent {} }
								@if RETENTIONS.iter().all(|r| r.0 != s.retention_hours) {
									option value=(s.retention_hours) { (s.retention_hours) " hours" }
								}
								@for (hours, label) in RETENTIONS { option value=(hours) { (label) } }
							}
						}
						label class=(LABEL) {
							"Client address"
							select class=(SELECT) "data-bind:rq_client" {
								button { selectedcontent {} }
								option value="masked" { "Cut to /24 and /48" }
								option value="full" { "Full" }
								option value="none" { "Not stored" }
							}
						}
					}
					div class="ui-check" {
						input id="keep-query" type="checkbox" class=(CHECKBOX) "data-bind:rq_query";
						label for="keep-query" class="cursor-pointer" { "Keep query strings (they often carry tokens)" }
					}
					p class="ui-hint text-destructive" "data-show"="$_error !== ''" "data-text"="$_error" role="alert" {}
					div { button type="submit" class=(BUTTON) { "Save" } }
				}
			} @else {
				p class="text-sm" {
					@if s.enabled { "Requests are recorded." } @else { "Requests are not recorded." }
					" Only people who can update the application may change this."
				}
			}
		}
	}
}

async fn search(
	s: &AppState,
	ctx: &TeamCtx,
	at: (ProjectId, ApplicationId),
	params: &Params,
) -> Result<RequestSearchResult, ServerError> {
	let filter = params.filter(OffsetDateTime::now_utc())?;
	service::search(s, ctx.user.id, ctx.team.id, at.0, at.1, &filter).await
}

async fn requests_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app)): AppPath,
	Query(params): Query<Params>,
) -> Result<Markup, Response> {
	forbid_unless_allowed(&ctx, Tab::Requests)?;
	let (project, app) = load(&s, &ctx, project, app).await?;
	let view = service::view(&s, ctx.user.id, ctx.team.id, project.id, app.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let base = app_url(ctx.team.id, project.id, app.id);
	let action = format!("{base}/requests");
	let found = search(&s, &ctx, (project.id, app.id), &params)
		.await
		.map_err(|e| error::message(&e));
	let can_update = ctx.perms.can(Action::Update, Resource::Application);
	let stream = format!(
		"@get({})",
		js_string(&format!("{action}/stream?{}", params.query_string()))
	);
	let content = html! {
		(banner(&view))
		(filters(&action, &params))
		(results(&found))
		@if params.tails() && found.is_ok() { div "data-init"=(stream) {} }
		(recording(&base, &view, can_update))
	};
	Ok(page(&s, &ctx, &project, &app, Tab::Requests, &content).await)
}

/// The live tail: the same search again every couple of seconds, for as long as the person
/// may still see it.
async fn tail(
	State(s): State<AppState>,
	ctx: TeamCtx,
	token: SessionToken,
	Path((_, project, app)): Path<(TeamId, ProjectId, ApplicationId)>,
	Query(params): Query<Params>,
) -> Response {
	if let Err(e) = search(&s, &ctx, (project, app), &params).await {
		return error::message(&e).into_response();
	}
	let access = StreamAccess::watch(
		&s,
		token,
		ctx.user.id,
		ctx.team.id,
		Need::Role(Action::Read, Resource::Application),
	);
	let started = tokio::time::Instant::now();
	let state = Some((s, ctx, access, params));
	let events = stream::unfold(state, move |state| async move {
		let (s, ctx, access, params) = state?;
		let found = tokio::select! {
			biased;
			() = access.over() => None,
			found = async {
				tokio::time::sleep(TAIL_EVERY).await;
				search(&s, &ctx, (project, app), &params).await
			} => Some(found),
		};
		// A search that fails (the access is gone, the server does not answer) ends the tail.
		let more = matches!(found, Some(Ok(_))) && started.elapsed() < TAIL_FOR;
		let patch: Option<Event> = found.map(|found| {
			PatchElements::new(results(&found.map_err(|e| error::message(&e))).0)
				.write_as_axum_sse_event()
		});
		let stop = (!more)
			.then(|| PatchSignals::new(r#"{"_live":false}"#.to_owned()).write_as_axum_sse_event());
		let next = more.then_some((s, ctx, access, params));
		Some((
			stream::iter(patch.into_iter().chain(stop).map(Ok::<_, Infallible>)),
			next,
		))
	});
	Sse::new(futures_util::StreamExt::flatten(events))
		.keep_alive(KeepAlive::default())
		.into_response()
}

#[derive(Deserialize, Default)]
#[serde(default)]
#[allow(clippy::struct_field_names, reason = "the page's signal names")]
struct Signals {
	rq_on: bool,
	rq_keep: String,
	rq_client: String,
	rq_query: bool,
}

async fn save(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app)): AppPath,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	let result = async {
		let retention_hours = sig.rq_keep.parse().map_err(|_| {
			ServerError::Validation("keep the requests for a whole number of hours".to_owned())
		})?;
		let input = SettingsInput {
			enabled: sig.rq_on,
			retention_hours,
			keep_query: sig.rq_query,
			client_ip: sig.rq_client,
		};
		service::update(&s, ctx.user.id, ctx.team.id, project, app, &input).await
	}
	.await;
	match result {
		Ok(_) => sse::reload().into_response(),
		Err(e) => sse::error(&error::message(&e)).into_response(),
	}
}
