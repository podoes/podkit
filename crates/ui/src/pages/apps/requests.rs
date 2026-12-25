//! The Requests tab: what the proxy served the application, with filters, figures and a live
//! tail, and the switch that records it. The filters are a GET form, so the page works and
//! survives a reload without script; the tail patches the results in place.

use crate::fmt;
use chadcn::{Attributes, Label};
use chadcn_components::button::{Button, Variant};
use chadcn_components::card::Card;
use chadcn_components::choice::{Checkbox, Switch};
use chadcn_components::field::{Input, InputKind, SelectField};
use chadcn_components::search_field::SearchField;
use chadcn_components::table::Table;
use maud::Render;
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
use crate::components::{BannerKind, Stat, notice, signal_error, stat_strip};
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

/// The filters are a row of controls, so their labels are for screen readers (`apps.css`).
fn filters(action: &str, p: &Params) -> Markup {
	let status = ["2xx", "3xx", "4xx", "5xx"]
		.into_iter()
		.fold(
			SelectField::new(Label("Status"), "status").option("", "All statuses"),
			|select, class| select.option(class, class),
		)
		.selected(&p.status);
	let method = METHODS
		.into_iter()
		.fold(
			SelectField::new(Label("Method"), "method").option("", "All methods"),
			|select, method| select.option(method, method),
		)
		.selected(&p.method);
	let range = RANGES.into_iter().fold(
		SelectField::new(Label("Range"), "range").selected(p.range().0),
		|select, (word, label, _)| select.option(word, label),
	);
	html! {
		search {
			form class="ui-filter ui-requests-filter" method="get" action=(action) aria-label="Filter requests" {
				(SearchField::new(Label("Text"), "q")
					.value(&p.q)
					.placeholder("Find text")
					.class("font-mono")
					.attr("maxlength", 500)
					.attr("autocomplete", "off")
					.attr("autocapitalize", "none")
					.attr("autocorrect", "off")
					.attr("spellcheck", "false"))
				(Input::new(Label("Path starts with"), "path")
					.value(&p.path)
					.placeholder("Path starts with /")
					.autocomplete("off")
					.class("font-mono")
					.attr("maxlength", 2048)
					.attr("autocapitalize", "none")
					.attr("autocorrect", "off")
					.attr("spellcheck", "false"))
				(Input::new(Label("Minimum duration in milliseconds"), "min_ms")
					.kind(InputKind::Number)
					.value(&p.min_ms)
					.placeholder("Min ms")
					.attr("min", 0)
					.attr("step", "any")
					.attr("inputmode", "numeric"))
				(status)
				(method)
				(range)
				(Checkbox::new(Label("Live tail"), "tail")
					.id("requests-tail")
					.value("1")
					.checked(p.tails()))
				(Button::new("Search").submit())
			}
		}
	}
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

const COLUMNS: [&str; 7] = [
	"Time (UTC)",
	"Method",
	"Path",
	"Status",
	"Took",
	"Size",
	"Client",
];

fn row(e: &RequestEntry) -> [Markup; 7] {
	let tone = match e.status {
		500.. => "text-destructive",
		400..500 => "text-warning",
		_ => "text-success",
	};
	[
		html! { span class="whitespace-nowrap font-mono text-muted-foreground" { (fmt::stamp(e.ts)) } },
		html! { code { (e.method) } },
		html! { span class="ui-requests-path-cell font-mono" title={ (e.host) (e.path) } { (e.path) } },
		html! { span class={ "font-mono " (tone) } { (e.status) } },
		html! { span class="whitespace-nowrap font-mono" { (took(e.duration_ms)) } },
		html! { span class="whitespace-nowrap font-mono" { (size(e.bytes)) } },
		html! { span class="font-mono text-muted-foreground" { (e.client) } },
	]
}

/// The newest first.
fn entries(entries: &[RequestEntry]) -> Markup {
	entries
		.iter()
		.rev()
		.fold(
			COLUMNS.into_iter().fold(
				Table::new(Label("Requests, newest first, times in UTC")).stacked(),
				Table::column,
			),
			|table, e| table.row(row(e)),
		)
		.render()
}

/// The figures and the table: what the live tail replaces.
fn results(found: &Result<RequestSearchResult, String>) -> Markup {
	let found = match found {
		Ok(found) => found,
		Err(why) => {
			return html! { div id="requests-results" { p class="cn-help" role="alert" { (why) } } };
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
			(Card::new()
				.title("Requests")
				.attr("role", "region")
				.attr("aria-label", "Requests")
				.body(html! {
					@if found.partial {
						p class="cn-help" { "The server stopped reading early: older requests and the figures are incomplete." }
					}
					@if found.truncated {
						p class="cn-help" { "The newest " (found.entries.len()) " are shown." }
					}
					(entries(&found.entries))
					@if found.entries.is_empty() { p class="cn-help" { "No requests match." } }
				}))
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
	let other = RETENTIONS
		.iter()
		.all(|r| r.0 != s.retention_hours)
		.then(|| {
			(
				s.retention_hours.to_string(),
				format!("{} hours", s.retention_hours),
			)
		});
	let offered: Vec<(String, &str)> = RETENTIONS
		.iter()
		.map(|(hours, label)| (hours.to_string(), *label))
		.collect();
	let keep = other
		.iter()
		.map(|(value, text)| (value, text.as_str()))
		.chain(offered.iter().map(|(value, text)| (value, *text)))
		.fold(
			SelectField::new(Label("Keep for"), "rq_keep").flag("data-bind:rq_keep"),
			|select, (value, text)| select.option(value, text),
		);
	let body = html! {
		@if can_update {
			form class="flex flex-col gap-4" data-signals=(signals) method="post" "data-on:submit"=(post) {
				(Switch::new(Label("Record requests"), "record-requests")
					.help("Off by default: paths and client addresses can be personal data.")
					.flag("data-bind:rq_on"))
				div class="grid grid-cols-1 gap-4 sm:grid-cols-2" {
					(keep)
					(SelectField::new(Label("Client address"), "rq_client")
						.option("masked", "Cut to /24 and /48")
						.option("full", "Full")
						.option("none", "Not stored")
						.flag("data-bind:rq_client"))
				}
				(Checkbox::new(Label("Keep query strings (they often carry tokens)"), "keep-query")
					.flag("data-bind:rq_query"))
				(signal_error("_error"))
				div { (Button::new("Save").variant(Variant::Primary).submit()) }
			}
		} @else {
			p class="text-sm" {
				@if s.enabled { "Requests are recorded." } @else { "Requests are not recorded." }
				" Only people who can update the application may change this."
			}
		}
	};
	Card::new()
		.title("Recording")
		.description(
			"Per application. The proxy writes the log, so the application changes nothing.",
		)
		.attr("role", "region")
		.attr("aria-label", "Recording")
		.body(body)
		.render()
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
