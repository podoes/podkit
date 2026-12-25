//! The search over stored logs: the form, the chips, the viewer and the stream that fills it.
//!
//! The form is a plain GET, so a search is a link and works without script. The viewer is the
//! shared log viewer; its stream is [`stream`], which answers with the newest lines that match
//! and, when the live tail is on, keeps asking the agents for what is newer than the last line
//! it showed. Every request goes through `log_search::service`, which scopes it to the team.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use axum::extract::{Query, State};
use axum::response::{IntoResponse, Response};
use chadcn::{Attributes, Label};
use chadcn_components::button::Button;
use chadcn_components::card::Card;
use chadcn_components::choice::Checkbox;
use chadcn_components::field::SelectField;
use chadcn_components::search_field::SearchField;
use datastar::consts::ElementPatchMode;
use futures_util::StreamExt;
use futures_util::stream::{self, BoxStream};
use maud::{Markup, Render, html};
use serde::Deserialize;
use serde_json::json;
use time::OffsetDateTime;
use url::form_urlencoded;

use crate::components::{chip, chip_group, log_viewer};
use crate::extract::TeamCtx;
use crate::live::{Chunk, StoredLine, error_line, stored_log};
use crate::{error, sse};
use podkit_core::auth::SessionToken;
use podkit_core::auth::access::{Need, StreamAccess};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::error::{AppResult, ServerError};
use podkit_core::ids::{TeamId, UserId};
use podkit_core::log_search::levels_for;
use podkit_core::log_search::service::{self, Answer, Source};
use podkit_core::state::AppState;

/// The time ranges the page offers: the word in the address, what the chip says, the seconds.
const RANGES: [(&str, &str, i64); 5] = [
	("1h", "Last hour", 3600),
	("6h", "Last 6 hours", 6 * 3600),
	("24h", "Last 24 hours", 86_400),
	("7d", "Last 7 days", 7 * 86_400),
	("30d", "Last 30 days", 30 * 86_400),
];
const DEFAULT_RANGE: &str = "24h";
/// Sends the search as soon as a pick changes.
const SUBMIT: &str = "el.form.requestSubmit()";
/// The levels the page offers: the word in the address and what the chip says.
const LEVELS: [(&str, &str); 4] = [
	("any", "Any"),
	("info", "Info and up"),
	("warn", "Warnings and errors"),
	("error", "Errors"),
];

/// Lines the first answer holds at most. The viewer is a page of text, not an export.
const FIRST_LIMIT: u32 = 1000;
/// Lines one live-tail round holds at most.
const TAIL_LIMIT: u32 = 500;
/// How often the live tail asks again.
const TAIL_EVERY: Duration = Duration::from_secs(2);
/// A live tail stops after this long, so a forgotten tab does not search forever.
const TAIL_FOR: Duration = Duration::from_secs(3600);

/// The id of the viewer's log, which the stream appends into.
pub const LOG_ID: &str = "history-log";

/// What the address carries.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Params {
	/// One source (`app-7`); empty means all of the team's.
	pub r: String,
	/// The sources of one project, by its name; `r` wins over it.
	pub project: String,
	pub range: String,
	pub q: String,
	/// `1` when `q` is a regular expression.
	pub regex: Option<String>,
	pub level: String,
	/// `1` for the live tail.
	pub tail: Option<String>,
	/// Only the lines of this deployment.
	pub dep: Option<i64>,
}

impl Params {
	fn range(&self) -> &'static str {
		RANGES
			.iter()
			.find(|(word, ..)| *word == self.range)
			.map_or(DEFAULT_RANGE, |(word, ..)| word)
	}

	fn level(&self) -> &'static str {
		LEVELS
			.iter()
			.find(|(word, _)| *word == self.level)
			.map_or("any", |(word, _)| word)
	}

	fn is_regex(&self) -> bool {
		self.regex.as_deref() == Some("1")
	}

	pub(super) fn tails(&self) -> bool {
		self.tail.as_deref() == Some("1")
	}

	/// The address of this search with the live tail switched the other way.
	pub(super) fn tail_toggled(&self, base: &str) -> String {
		let mut next = self.clone();
		next.tail = (!self.tails()).then(|| "1".to_owned());
		next.href(base, &[])
	}

	/// The same search with the source pinned to `fixed`, when the page is one resource's.
	fn pinned(&self, fixed: Option<&str>) -> Self {
		let mut p = self.clone();
		if let Some(fixed) = fixed {
			fixed.clone_into(&mut p.r);
		}
		p
	}

	/// The search these parameters ask for, at `now`. `sources` is only read for `project`.
	fn query(&self, now: OffsetDateTime, sources: &[Source]) -> AppResult<service::Query> {
		let services = if !self.r.is_empty() {
			vec![self.r.clone()]
		} else if self.project.is_empty() {
			Vec::new()
		} else {
			let of_project: Vec<String> = sources
				.iter()
				.filter(|s| s.project == self.project)
				.map(|s| s.service.clone())
				.collect();
			// No service at all would mean every one of the team.
			if of_project.is_empty() {
				return Err(ServerError::NotFound);
			}
			of_project
		};
		let secs = RANGES
			.iter()
			.find(|(word, ..)| *word == self.range())
			.map_or(86_400, |(.., secs)| *secs);
		let now_ms = i64::try_from(now.unix_timestamp_nanos() / 1_000_000).unwrap_or(i64::MAX);
		Ok(service::Query {
			services,
			since: Some(now_ms - secs * 1000),
			until: None,
			text: (!self.q.is_empty()).then(|| self.q.clone()),
			regex: self.is_regex(),
			levels: levels_for(self.level()).ok_or(ServerError::NotFound)?,
			deployment: self.dep,
			limit: Some(FIRST_LIMIT),
			newest: true,
		})
	}

	/// `a=b&c=d` for the address, leaving out what is the default.
	fn pairs(&self) -> Vec<(&'static str, String)> {
		let mut out = Vec::new();
		if !self.r.is_empty() {
			out.push(("r", self.r.clone()));
		}
		if !self.project.is_empty() {
			out.push(("project", self.project.clone()));
		}
		if self.range() != DEFAULT_RANGE {
			out.push(("range", self.range().to_owned()));
		}
		if !self.q.is_empty() {
			out.push(("q", self.q.clone()));
		}
		if self.is_regex() {
			out.push(("regex", "1".to_owned()));
		}
		if self.level() != "any" {
			out.push(("level", self.level().to_owned()));
		}
		if self.tails() {
			out.push(("tail", "1".to_owned()));
		}
		if let Some(dep) = self.dep {
			out.push(("dep", dep.to_string()));
		}
		out
	}

	fn href(&self, base: &str, extra: &[(&str, &str)]) -> String {
		let mut qs = form_urlencoded::Serializer::new(String::new());
		for (k, v) in extra {
			qs.append_pair(k, v);
		}
		for (k, v) in self.pairs() {
			qs.append_pair(k, &v);
		}
		let qs = qs.finish();
		if qs.is_empty() {
			base.to_owned()
		} else if base.contains('?') {
			format!("{base}&{qs}")
		} else {
			format!("{base}?{qs}")
		}
	}
}

/// Where a search form lives and what it searches.
pub struct Panel<'a> {
	pub team: TeamId,
	/// The page the form submits to (and the chips link to).
	pub action: String,
	/// Fields the page needs kept (`mode=history`).
	pub keep: Vec<(&'static str, &'static str)>,
	/// The resource this page is about; `None` offers a picker.
	pub fixed: Option<&'a str>,
	pub sources: &'a [Source],
}

pub fn stream_url(team: TeamId) -> String {
	format!("/teams/{team}/logs/stream")
}

/// One chip per project and one for all of them; a picked resource marks its project.
fn project_chips(panel: &Panel<'_>, p: &Params) -> Markup {
	let mut projects: Vec<&str> = panel.sources.iter().map(|s| s.project.as_str()).collect();
	projects.sort_unstable();
	projects.dedup();
	let on = panel
		.sources
		.iter()
		.find(|s| s.service == p.r)
		.map_or(p.project.as_str(), |s| s.project.as_str());
	let href = |project: &str| {
		let mut next = p.clone();
		next.r.clear();
		project.clone_into(&mut next.project);
		next.href(&panel.action, &panel.keep)
	};
	let chips = html! {
		(chip("All projects", &href(""), on.is_empty(), None))
		@for project in projects {
			(chip(project, &href(project), on == project, None))
		}
	};
	chip_group("Project", &chips)
}

/// The form with its chips, then the viewer.
pub fn panel(panel: &Panel<'_>, params: &Params) -> Markup {
	let p = params.pinned(panel.fixed);
	let team_wide = panel.fixed.is_none();
	let levels = html! {
		@for (value, label) in LEVELS {
			(chip(label, &p.with_level(value).href(&panel.action, &panel.keep), value == p.level(), None))
		}
	};
	let stream = p.href(&stream_url(panel.team), &[]);
	let body = html! {
		(search_form(panel, &p))
		div class="ui-logs-chips" {
			@if team_wide { (project_chips(panel, &p)) }
			(chip_group("Level", &levels))
		}
	};
	html! {
		div class="flex flex-col gap-4" {
			search { (Card::new().flush().class("ui-logs-card").body(body)) }
			(log_viewer(LOG_ID, "Stored logs", &stream))
		}
	}
}

fn resource_field(sources: &[Source], picked: &str) -> Markup {
	let names: Vec<String> = sources
		.iter()
		.map(|s| format!("{} ({})", s.title(), s.kind.label()))
		.collect();
	sources
		.iter()
		.zip(&names)
		.fold(
			SelectField::new(Label("Resource"), "r")
				.option("", "All resources")
				.attr("data-on:change", SUBMIT),
			|select, (source, name)| select.option(&source.service, name),
		)
		.selected(picked)
		.render()
}

fn range_field(picked: &str) -> Markup {
	RANGES
		.iter()
		.fold(
			SelectField::new(Label("Range"), "range").attr("data-on:change", SUBMIT),
			|select, (word, label, _)| select.option(word, label),
		)
		.selected(picked)
		.render()
}

/// The search as a plain `GET` form: it works without script and its address can be shared.
fn search_form(panel: &Panel<'_>, p: &Params) -> Markup {
	let team_wide = panel.fixed.is_none();
	html! {
		form class="ui-logs-form" method="get" action=(panel.action) aria-label="Search the stored logs" {
			@for (k, v) in &panel.keep { input type="hidden" name=(k) value=(v); }
			input type="hidden" name="level" value=(p.level());
			@if !p.project.is_empty() { input type="hidden" name="project" value=(p.project); }
			@if let Some(dep) = p.dep { input type="hidden" name="dep" value=(dep); }
			// The team page starts the tail from its head.
			@if team_wide && p.tails() { input type="hidden" name="tail" value="1"; }
			div class="ui-logs-q" {
				(SearchField::new(Label("Text"), "q")
					.value(&p.q)
					.placeholder("error, a request id, a pattern")
					.attr("maxlength", 500)
					.attr("autocomplete", "off")
					.attr("autocapitalize", "none")
					.attr("autocorrect", "off")
					.attr("spellcheck", "false"))
			}
			@if team_wide {
				div class="ui-logs-pick" { (resource_field(panel.sources, &p.r)) }
			}
			div class="ui-logs-range" { (range_field(p.range())) }
			(Button::new("Search").submit())
			div class="ui-logs-checks" {
				(Checkbox::new(Label("Regular expression"), "regex")
					.id("logs-regex")
					.value("1")
					.checked(p.is_regex()))
				@if !team_wide {
					(Checkbox::new(Label("Live tail"), "tail")
						.id("logs-tail")
						.value("1")
						.checked(p.tails()))
				}
			}
		}
	}
}

impl Params {
	fn with_level(&self, level: &str) -> Self {
		let mut next = self.clone();
		level.clone_into(&mut next.level);
		next
	}
}

// --- the stream ------------------------------------------------------------------

fn failure(e: &ServerError) -> Response {
	let status = e.status();
	if status == axum::http::StatusCode::NOT_FOUND || status == axum::http::StatusCode::FORBIDDEN {
		return status.into_response();
	}
	sse::patch_into(
		&format!("#{LOG_ID}"),
		ElementPatchMode::Append,
		&error_line(&error::message(e)),
	)
	.and(sse::signals(&json!({ "_live": false })))
	.into_response()
}

/// A line already shown: its time, resource and text.
type Shown = (i64, String, String);

fn lines_of(answer: &Answer, only_after: Option<(i64, &HashSet<Shown>)>) -> Vec<StoredLine> {
	answer
		.merged
		.lines
		.iter()
		.filter(|l| match only_after {
			None => true,
			Some((last, seen)) => {
				l.record.ts > last
					|| (l.record.ts == last
						&& !seen.contains(&(
							l.record.ts,
							l.record.svc.clone(),
							l.record.line.clone(),
						)))
			}
		})
		.map(|l| StoredLine {
			ts: l.record.ts,
			stream: l.record.stream,
			level: l.record.level,
			source: answer.label(&l.record.svc),
			line: l.record.line.clone(),
		})
		.collect()
}

/// What to tell the reader about the answer beyond its lines.
fn notes(answer: &Answer, shown: usize) -> Vec<Chunk> {
	let mut out = Vec::new();
	if !answer.unreachable.is_empty() {
		out.push(Chunk::Note(format!(
			"{} did not answer, so its lines are missing.",
			answer.unreachable.join(", ")
		)));
	}
	if answer.merged.partial {
		out.push(Chunk::Note(
			"The search stopped early to stay quick, so some lines may be missing. Narrow the time range or add a filter.".to_owned(),
		));
	}
	if answer.merged.truncated {
		out.push(Chunk::Note(format!(
			"More lines match than fit: these are the newest {shown}. Narrow the time range or add a filter to reach older ones."
		)));
	}
	if shown == 0 && answer.unreachable.is_empty() {
		out.push(Chunk::Note(
			"No stored lines match. Logs are kept from when podkit first saw the container."
				.to_owned(),
		));
	}
	out
}

struct Tail {
	s: AppState,
	user: UserId,
	team: TeamId,
	query: service::Query,
	last: i64,
	seen: HashSet<(i64, String, String)>,
	since: Instant,
}

impl Tail {
	/// Remembers the lines at the newest time, so the next round can tell which are new.
	fn note(&mut self, answer: &Answer) {
		for l in &answer.merged.lines {
			if l.record.ts > self.last {
				self.last = l.record.ts;
				self.seen.clear();
			}
			if l.record.ts == self.last {
				self.seen
					.insert((l.record.ts, l.record.svc.clone(), l.record.line.clone()));
			}
		}
	}
}

fn tail_chunks(tail: Tail) -> BoxStream<'static, Chunk> {
	stream::unfold(Some(tail), |tail| async move {
		let mut tail = tail?;
		loop {
			tokio::time::sleep(TAIL_EVERY).await;
			if tail.since.elapsed() > TAIL_FOR {
				return Some((
					Chunk::Note(
						"The live tail stopped after an hour. Search again to carry on.".to_owned(),
					),
					None,
				));
			}
			let mut query = tail.query.clone();
			query.since = Some(tail.last);
			query.until = None;
			query.newest = false;
			query.limit = Some(TAIL_LIMIT);
			match service::search(&tail.s, tail.user, tail.team, &query).await {
				Ok(answer) => {
					let fresh = lines_of(&answer, Some((tail.last, &tail.seen)));
					tail.note(&answer);
					if !fresh.is_empty() {
						return Some((Chunk::Lines(fresh), Some(tail)));
					}
				}
				Err(e) => return Some((Chunk::Note(error::message(&e)), None)),
			}
		}
	})
	.boxed()
}

/// `GET /teams/{team}/logs/stream`: the newest matching lines, then (with the tail on) what
/// comes after them.
pub async fn stream(
	State(s): State<AppState>,
	ctx: TeamCtx,
	token: SessionToken,
	Query(params): Query<Params>,
) -> Response {
	let now = OffsetDateTime::now_utc();
	let sources = if params.project.is_empty() {
		Vec::new()
	} else {
		match service::sources(&s.db, ctx.user.id, ctx.team.id).await {
			Ok(sources) => sources,
			Err(e) => return failure(&e),
		}
	};
	let query = match params.query(now, &sources) {
		Ok(q) => q,
		Err(e) => return failure(&e),
	};
	let answer = match service::search(&s, ctx.user.id, ctx.team.id, &query).await {
		Ok(a) => a,
		Err(e) => return failure(&e),
	};
	let lines = lines_of(&answer, None);
	let mut head = notes(&answer, lines.len());
	let mut tail = Tail {
		s: s.clone(),
		user: ctx.user.id,
		team: ctx.team.id,
		query,
		// With nothing shown yet, whatever turns up from a moment ago is new.
		last: i64::try_from(now.unix_timestamp_nanos() / 1_000_000).unwrap_or(i64::MAX) - 5000,
		seen: HashSet::new(),
		since: Instant::now(),
	};
	if !lines.is_empty() {
		tail.last = 0;
		tail.note(&answer);
		head.insert(0, Chunk::Lines(lines));
	}
	let chunks = if params.tails() {
		stream::iter(head).chain(tail_chunks(tail)).boxed()
	} else {
		stream::iter(head).boxed()
	};
	stored_log(
		chunks,
		LOG_ID,
		StreamAccess::watch(
			&s,
			token,
			ctx.user.id,
			ctx.team.id,
			Need::Role(Action::Read, Resource::Logs),
		),
	)
}

#[cfg(test)]
mod tests {
	use podkit_core::ids::ServerId;
	use podkit_core::log_search::service::SourceKind;

	use super::*;

	#[test]
	fn a_project_searches_its_resources_and_an_unknown_one_nothing() {
		let sources =
			[("app-1", "shop"), ("db-2", "shop"), ("app-3", "blog")].map(|(id, p)| Source {
				service: id.to_owned(),
				kind: SourceKind::Application,
				name: id.to_owned(),
				project: p.to_owned(),
				server: ServerId(1),
			});
		let searched = |r: &str, project: &str| {
			Params {
				r: r.to_owned(),
				project: project.to_owned(),
				..Params::default()
			}
			.query(OffsetDateTime::UNIX_EPOCH, &sources)
			.map(|q| q.services)
		};
		assert_eq!(searched("", "shop").unwrap(), ["app-1", "db-2"]);
		// A picked resource wins over the project.
		assert_eq!(searched("app-3", "shop").unwrap(), ["app-3"]);
		// No services means every one of the team, so an unknown project must not give that.
		assert!(searched("", "gone").is_err());
	}
}
