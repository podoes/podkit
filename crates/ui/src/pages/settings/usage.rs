//! Settings → Usage & limits: what the team uses against its limits, how its usage went over
//! the last 30 days, a CSV export, and, for the instance administrator, the form that sets
//! the limits.
//!
//! Every team member may read it (`read quota`). The limits form is shown only to the
//! administrator and the service refuses anyone else, so a forged request changes nothing.
//! The history is the daily sum of the hourly `usage_records`; an hour without usage has no
//! record and shows as zero.

use std::collections::{BTreeMap, HashMap};

use axum::Router;
use axum::extract::{Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chadcn::{Attributes, Label};
use chadcn_components::button::{Button, Size};
use chadcn_components::card::Card;
use chadcn_components::field::Input;
use datastar::axum::ReadSignals;
use maud::{Markup, Render, html};
use serde::Deserialize;
use serde_json::Value;
use time::{Duration, OffsetDateTime, Time};

use super::egress;
use super::frame::{settings_body, settings_crumbs};
use crate::charts::{Chart, Series, Unit, line_chart};
use crate::components::{MeterLevel, Tone, icon, save_bar_in, save_bar_saved, usage_meter};
use crate::extract::TeamCtx;
use crate::layout::app_page;
use crate::sse::{self, js_string};
use crate::{error, shell};
use podkit_core::error::ServerError;
use podkit_core::ids::TeamId;
use podkit_core::quotas::defaults::{self, Change, Defaults};
use podkit_core::quotas::service::{self, Bucket, Grain, Row};
use podkit_core::quotas::{Group, Level, QuotaKind};
use podkit_core::state::AppState;

const TITLE: &str = "Usage & limits";
/// Days of history the page draws.
const DAYS: i64 = 30;

pub fn router() -> Router<AppState> {
	Router::new()
		.route(
			"/teams/{team_id}/settings/usage",
			get(page).post(set_limits),
		)
		.route("/teams/{team_id}/settings/usage/export", get(export))
		.route(
			"/teams/{team_id}/settings/usage/defaults",
			post(set_defaults),
		)
		.route("/teams/{team_id}/settings/usage/egress", post(egress::save))
		.route(
			"/teams/{team_id}/settings/usage/egress/exempt",
			post(egress::exempt),
		)
		.route(
			"/teams/{team_id}/settings/usage/egress/exempt/{exempt_id}/remove",
			post(egress::unexempt),
		)
}

fn url(team: TeamId) -> String {
	format!("/teams/{team}/settings/usage")
}

const fn meter_level(level: Level) -> MeterLevel {
	match level {
		Level::Ok => MeterLevel::Ok,
		Level::Warn => MeterLevel::Warn,
		Level::Full => MeterLevel::Full,
	}
}

/// The rows of one group as meters.
fn group_block(group: Group, rows: &[Row]) -> Markup {
	let mine: Vec<&Row> = rows.iter().filter(|r| r.kind.group() == group).collect();
	html! {
		div class="ui-usage-group" {
			h3 { (group.label()) }
			div class="ui-usage-list" {
				@for r in mine {
					(usage_meter(
						r.kind.label(),
						&amount(r.kind, r.used),
						r.limit.map(|l| amount(r.kind, l)).as_deref(),
						r.percent(),
						meter_level(r.level()),
					))
					@if let Some(source) = r.source {
						p class="-mt-1 text-xs text-muted-foreground" { (source.label()) }
					}
				}
			}
		}
	}
}

/// "3 applications" for a count, "1.5 GB" for the rest.
fn amount(kind: QuotaKind, value: i64) -> String {
	match kind {
		QuotaKind::CpuMillis
		| QuotaKind::MemoryMb
		| QuotaKind::DiskMb
		| QuotaKind::ModelTokens
		| QuotaKind::BuildMinutes => kind.show(value),
		_ => format!("{value} {}", kind.noun()),
	}
}

/// Midnight UTC of the day `at` is in.
fn day_floor(at: OffsetDateTime) -> OffsetDateTime {
	at.replace_time(Time::MIDNIGHT)
}

async fn page(State(s): State<AppState>, ctx: TeamCtx) -> Response {
	let rows = match service::overview(&s.db, ctx.user.id, ctx.team.id).await {
		Ok(r) => r,
		Err(e) => return error::page(&ctx, &e),
	};
	let admin = service::is_instance_admin(&s.db, ctx.user.id)
		.await
		.unwrap_or(false);
	let defaults = if admin {
		match defaults::load(&s.db).await {
			Ok(d) => Some(d),
			Err(e) => return error::page(&ctx, &e.into()),
		}
	} else {
		None
	};
	let outbound = if admin {
		match egress::load(&s).await {
			Ok(v) => Some(v),
			Err(e) => return error::page(&ctx, &e),
		}
	} else {
		None
	};
	let now = OffsetDateTime::now_utc();
	let first_day = day_floor(now) - Duration::days(DAYS - 1);
	let buckets = service::history(
		&s.db,
		ctx.user.id,
		ctx.team.id,
		Grain::Day,
		first_day,
		now + Duration::HOUR,
		DAYS + 2,
	)
	.await
	.unwrap_or_default();
	let base = url(ctx.team.id);

	let used = html! {
		@for group in [Group::Resources, Group::Capacity, Group::Monthly] {
			(group_block(group, &rows))
		}
		@if !admin {
			p class="mt-4 text-sm text-muted-foreground" {
				"Limits are set by the administrator of this podkit instance. A team starts with the instance's defaults for new teams."
			}
		}
	};
	let content = html! {
		div class="flex flex-col gap-6" {
			(Card::new()
				.title("Usage and limits")
				.description("What this team uses now against the limits set for it. Passing 80% of a limit sends a notification; at the limit, creating and deploying more is refused until something is freed or the limit is raised.")
				.body(used))
			(history_card(&base, &buckets, first_day, now))
			@if admin {
				(limits_card(&base, &rows))
				@if let Some(defaults) = &defaults { (defaults_card(&base, defaults)) }
				@if let Some(view) = &outbound { (egress::card_of(ctx.team.id, view)) }
			}
		}
	};
	let crumbs = settings_crumbs(&ctx, TITLE);
	app_page(&ctx, TITLE, &crumbs, &settings_body(&ctx, &content)).into_response()
}

// --- history ---------------------------------------------------------------------------------

fn history_card(
	base: &str,
	buckets: &[Bucket],
	first_day: OffsetDateTime,
	now: OffsetDateTime,
) -> Markup {
	let xs: Vec<i64> = (0..DAYS)
		.map(|i| (first_day + Duration::days(i)).unix_timestamp())
		.collect();
	let by_day: BTreeMap<i64, &Bucket> =
		buckets.iter().map(|b| (b.at.unix_timestamp(), b)).collect();
	let series = |label: &'static str, f: &dyn Fn(&Bucket) -> f64| Series {
		label,
		color: 1,
		values: xs
			.iter()
			.map(|x| Some(by_day.get(x).map_or(0.0, |b| f(b))))
			.collect(),
	};
	let chart = |id: &'static str, title: &'static str, unit: Unit, s: Series<'static>| {
		line_chart(&Chart {
			id,
			title,
			range: "last 30 days",
			unit,
			max: None,
			from: xs[0],
			to: now.unix_timestamp(),
			xs: &xs,
			series: vec![s],
		})
	};
	let export = |label: &'static str, query: &str| {
		let href = format!("{base}/export?{query}");
		Button::link(label, &href)
			.class("ui-icon-lead")
			.trailing(icon("download"))
			.flag("download")
			.render()
	};
	let body = html! {
			@if buckets.is_empty() {
				p class="text-sm text-muted-foreground" {
					"Nothing metered yet. Usage is written once an hour, so the first figures appear within an hour of something running."
				}
			} @else {
				div class="flex flex-col gap-4" "data-signals"="{_tables: false}" {
					div class="flex flex-wrap gap-3" {
						(Button::new("Data tables")
							.size(Size::Small)
							.attr("aria-pressed", "false")
							.attr("data-on:click", "$_tables = !$_tables")
							.attr("data-attr:aria-pressed", "$_tables ? 'true' : 'false'"))
					}
					div class="grid gap-x-8 gap-y-8 lg:grid-cols-2" "data-class"="{'lg:grid-cols-2': !$_tables}" {
						(chart("usage-cpu", "CPU time per day", Unit::Rate("CPU-h"), series("CPU-hours", &|b| b.cpu_seconds / 3600.0)))
						(chart("usage-memory", "Memory held per day", Unit::Rate("GB-h"), series("Memory GB-hours", &|b| b.memory_gb_hours)))
						(chart("usage-tokens", "Model tokens per day", Unit::Count, series("Tokens", &|b| b.model_tokens as f64)))
						(chart("usage-egress", "Traffic out per day", Unit::Bytes, series("Bytes out", &|b| b.egress_bytes as f64)))
					}
				}
			}
			div class="ui-usage-actions mt-4" {
				(export("Hourly CSV", "grain=hour&days=30"))
				(export("Daily CSV", "grain=day&days=90"))
			}
	};
	Card::new()
		.title("History")
		.description(
			"Metered every hour from the samples podkit already takes, shown per day (UTC).",
		)
		.body(body)
		.render()
}

#[derive(Debug, Default, Deserialize)]
struct ExportParams {
	grain: Option<String>,
	days: Option<i64>,
}

async fn export(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Query(p): Query<ExportParams>,
) -> Response {
	let grain = match p.grain.as_deref().map(str::trim) {
		None | Some("") => Grain::Hour,
		Some(g) => match Grain::parse(g) {
			Some(g) => g,
			None => {
				return error::page(
					&ctx,
					&ServerError::Validation("The grain is hour, day or month.".to_owned()),
				);
			}
		},
	};
	match service::export(&s, ctx.user.id, ctx.team.id, grain, p.days.unwrap_or(30)).await {
		Ok(csv) => {
			let stamp = OffsetDateTime::now_utc().date();
			(
				[
					(header::CONTENT_TYPE, "text/csv; charset=utf-8".to_owned()),
					(
						header::CONTENT_DISPOSITION,
						format!(
							"attachment; filename=\"usage-{}-{stamp}.csv\"",
							ctx.team.slug
						),
					),
					(header::CACHE_CONTROL, "no-store".to_owned()),
				],
				csv,
			)
				.into_response()
		}
		Err(e) => error::page(&ctx, &e),
	}
}

// --- limits ----------------------------------------------------------------------------------

/// The signal of a kind's field: `q_` for a team's limits, `d_` for the defaults.
fn signal(prefix: &str, kind: QuotaKind) -> String {
	format!("{prefix}{}", kind.key())
}

/// The save bar scopes of the two forms.
const LIMITS: &str = "limits";
const DEFAULTS: &str = "defaults";

const CPU_SIGNAL: &str = "d_container_cpu";
const MEMORY_SIGNAL: &str = "d_container_memory";
const BUILD_CPU_SIGNAL: &str = "d_build_cpu";
const BUILD_MEMORY_SIGNAL: &str = "d_build_memory";

/// A decimal amount, bound to `signal`.
fn quota_field<'a>(label: &'a str, signal: &'a str) -> Input<'a> {
	Input::new(Label(label), signal)
		.autocomplete("off")
		.attr("inputmode", "decimal")
		.attr("maxlength", 18)
		.attr("data-bind", signal)
}

/// One field per kind, an empty one meaning no limit, and the save bar. `container` adds the
/// fields of the default container limit and build caps. The page holds two of these forms, so each has a
/// save bar `scope` of its own.
fn limits_form(
	scope: &str,
	prefix: &str,
	action: &str,
	values: &[(QuotaKind, Option<i64>)],
	container: Option<defaults::Container>,
) -> Markup {
	let mut initial: Vec<(String, String)> = values
		.iter()
		.map(|&(kind, limit)| {
			let value = limit.map(|l| kind.input_value(l)).unwrap_or_default();
			(signal(prefix, kind), value)
		})
		.collect();
	if let Some(c) = container {
		initial.push((
			CPU_SIGNAL.to_owned(),
			QuotaKind::CpuMillis.input_value(c.cpu_millis),
		));
		initial.push((
			MEMORY_SIGNAL.to_owned(),
			QuotaKind::MemoryMb.input_value(c.memory_mb),
		));
		initial.push((
			BUILD_CPU_SIGNAL.to_owned(),
			QuotaKind::CpuMillis.input_value(c.build_cpu_millis),
		));
		initial.push((
			BUILD_MEMORY_SIGNAL.to_owned(),
			QuotaKind::MemoryMb.input_value(c.build_memory_mb),
		));
	}
	let signals = initial
		.iter()
		.map(|(name, value)| format!("{name}: {}", js_string(value)))
		.collect::<Vec<_>>()
		.join(", ");
	let signals = format!("{{{signals}, _{scope}_error: ''}}");
	let names: Vec<&str> = initial.iter().map(|(name, _)| name.as_str()).collect();
	html! {
		form class="flex flex-col gap-6" data-signals=(signals)
			"data-on:submit"={ "evt.preventDefault(); @post(" (js_string(action)) ")" } {
			@for group in [Group::Resources, Group::Capacity, Group::Monthly] {
				div class="ui-usage-group" {
					h3 { (group.label()) }
					div class="ui-quota-grid" {
						@for kind in QuotaKind::ALL.into_iter().filter(|k| k.group() == group) {
							@let name = signal(prefix, kind);
							@let label = if kind.input_unit().is_empty() {
								kind.label().to_owned()
							} else {
								format!("{} ({})", kind.label(), kind.input_unit())
							};
							(quota_field(&label, &name).placeholder("No limit"))
						}
					}
				}
			}
			@if container.is_some() {
				div class="ui-usage-group" {
					h3 { "Container limits" }
					p class="mb-2 text-sm text-muted-foreground" {
						"A team that has a CPU or memory limit must run everything with one. What is made without one gets the first two; the build caps limit every build of such a team."
					}
					div class="ui-quota-grid" {
						(quota_field("CPU (cores)", CPU_SIGNAL))
						(quota_field("Memory (GB)", MEMORY_SIGNAL))
						(quota_field("Build CPU cap (cores)", BUILD_CPU_SIGNAL))
						(quota_field("Build memory cap (GB)", BUILD_MEMORY_SIGNAL))
					}
				}
			}
			(save_bar_in(scope, &names))
		}
	}
}

fn limits_card(base: &str, rows: &[Row]) -> Markup {
	let values: Vec<_> = rows.iter().map(|r| (r.kind, r.limit)).collect();
	Card::new()
		.title("Team limits")
		.description("Only you, as the instance administrator, see this. Leave a field empty for no limit. The limits apply to this team only.")
		.body(limits_form(LIMITS, "q_", base, &values, None))
		.render()
}

fn defaults_card(base: &str, defaults: &Defaults) -> Markup {
	let values: Vec<_> = QuotaKind::ALL
		.iter()
		.map(|&k| (k, defaults.limits.get(&k).copied()))
		.collect();
	Card::new()
		.title("Defaults for new teams")
		.description("Only you, as the instance administrator, see this. A team made by anyone but you starts with these limits; teams that exist keep theirs, and so do your own. Leave a field empty for no limit.")
		.body(limits_form(
			DEFAULTS,
			"d_",
			&format!("{base}/defaults"),
			&values,
			Some(defaults.container),
		))
		.render()
}

/// The value of a signal as text: a string as it is, a number as written, null as empty.
fn text_of(v: Option<&Value>) -> String {
	match v {
		Some(Value::String(s)) => s.clone(),
		Some(Value::Number(n)) => n.to_string(),
		_ => String::new(),
	}
}

/// What every kind's field holds.
fn read_limits(
	sig: &HashMap<String, Value>,
	prefix: &str,
) -> Result<Vec<(QuotaKind, Option<i64>)>, ServerError> {
	QuotaKind::ALL
		.into_iter()
		.map(|kind| {
			let raw = text_of(sig.get(&signal(prefix, kind)));
			Ok((
				kind,
				kind.parse_input(&raw).map_err(ServerError::Validation)?,
			))
		})
		.collect()
}

fn saved(cookies: &tower_cookies::Cookies, team: TeamId, what: &str) -> Response {
	shell::flash(cookies, Tone::Success, what);
	save_bar_saved()
		.and(sse::redirect(&url(team)))
		.into_response()
}

/// A refusal shows in the bar of the form that was posted, not in the other one.
fn refused(scope: &str, e: &ServerError) -> Response {
	let mut signal = serde_json::Map::new();
	signal.insert(format!("_{scope}_error"), error::message(e).into());
	sse::signals(&signal.into()).into_response()
}

async fn set_limits(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: tower_cookies::Cookies,
	ReadSignals(sig): ReadSignals<HashMap<String, Value>>,
) -> Response {
	let changes = match read_limits(&sig, "q_") {
		Ok(c) => c,
		Err(e) => return refused(LIMITS, &e),
	};
	match service::set_limits(&s, ctx.user.id, ctx.team.id, &changes).await {
		Ok(()) => saved(&cookies, ctx.team.id, "Limits saved."),
		Err(e) => refused(LIMITS, &e),
	}
}

/// What a container field holds; it cannot be empty.
fn container_limit(
	sig: &HashMap<String, Value>,
	name: &str,
	kind: QuotaKind,
) -> Result<i64, ServerError> {
	kind.parse_input(&text_of(sig.get(name)))
		.map_err(ServerError::Validation)?
		.ok_or_else(|| {
			ServerError::Validation(format!(
				"The default {} limit cannot be empty.",
				kind.noun()
			))
		})
}

async fn set_defaults(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: tower_cookies::Cookies,
	ReadSignals(sig): ReadSignals<HashMap<String, Value>>,
) -> Response {
	let change = (|| {
		Ok::<_, ServerError>(Change {
			limits: read_limits(&sig, "d_")?.into_iter().collect(),
			cpu_millis: Some(container_limit(&sig, CPU_SIGNAL, QuotaKind::CpuMillis)?),
			memory_mb: Some(container_limit(&sig, MEMORY_SIGNAL, QuotaKind::MemoryMb)?),
			build_cpu_millis: Some(container_limit(
				&sig,
				BUILD_CPU_SIGNAL,
				QuotaKind::CpuMillis,
			)?),
			build_memory_mb: Some(container_limit(
				&sig,
				BUILD_MEMORY_SIGNAL,
				QuotaKind::MemoryMb,
			)?),
		})
	})();
	let change = match change {
		Ok(c) => c,
		Err(e) => return refused(DEFAULTS, &e),
	};
	match defaults::save(&s, ctx.user.id, change).await {
		Ok(_) => saved(&cookies, ctx.team.id, "Defaults saved."),
		Err(e) => refused(DEFAULTS, &e),
	}
}
