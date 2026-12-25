//! "Create Compose": paste a `docker-compose.yml`, check it, deploy it as a stack.
//!
//! The check (`stacks::service::validate`) is the same one a create runs, so a file that
//! passes here is accepted by Create. Every refused key comes back at once, with its
//! service and path, in the panel under the file.

use crate::act;
use crate::error::Fail;
use crate::pages::project_url;
use crate::sse::Events;
use std::collections::BTreeMap;

use axum::extract::{Path, Query, State};
use axum::response::Response;
use chadcn::{Attributes, Label};
use chadcn_components::button::{Button, Variant};
use chadcn_components::card::Card;
use chadcn_components::choice::Checkbox;
use chadcn_components::field::{Input, SelectField, TextArea};
use chadcn_components::page_head::PageHead;
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::json;

use super::issues::{IssueRow, issues_of, placeholder, problems, valid};
use super::stack_url;
use crate::components::{registry_choice, registry_select};
use crate::error;
use crate::extract::TeamCtx;
use crate::layout::{app_page, crumbs, form_error};
use crate::pages::server_pick::{Picks, parse, with_servers};
use crate::sse;
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::error::ServerError;
use podkit_core::ids::{EnvironmentId, ProjectId, TeamId};
use podkit_core::projects;
use podkit_core::registries;
use podkit_core::servers::ServerStatus;
use podkit_core::stacks::service::{self, CreateInput};
use podkit_core::state::AppState;

const PANEL: &str = "compose-check";

#[derive(Debug, Default, Deserialize)]
pub(super) struct NewQuery {
	#[serde(default)]
	environment: Option<i64>,
}

// A maud template reads best as one piece: the form, field by field.
#[allow(clippy::too_many_lines)]
pub(super) async fn new_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project)): Path<(TeamId, ProjectId)>,
	Query(q): Query<NewQuery>,
) -> Result<Markup, Response> {
	let fail = |e: ServerError| error::page(&ctx, &e);
	let project = projects::service::find(&s.db, ctx.user.id, ctx.team.id, project)
		.await
		.map_err(fail)?;
	let servers: Vec<_> = service::servers_for_create(&s.db, ctx.user.id, ctx.team.id)
		.await
		.map_err(fail)?
		.into_iter()
		.filter(|x| x.status == ServerStatus::Active)
		.collect();
	let picks = Picks::load(&s, &ctx, project.id, q.environment, servers)
		.await
		.map_err(fail)?;
	let can_pick = ctx.perms.can(Action::Read, Resource::Registry);
	let saved = if can_pick {
		registries::service::list(&s.db, ctx.user.id, ctx.team.id)
			.await
			.map_err(fail)?
	} else {
		Vec::new()
	};
	let base = project_url(ctx.team.id, project.id);
	let url = |action: &str| format!("{base}/stacks{action}");
	let signals = json!({
		"name": "",
		"server": picks.servers().first().map(|x| x.id.0.to_string()).unwrap_or_default(),
		"compose": "",
		"envText": "",
		"deploy": true,
		"registry_id": "",
		"environment": q.environment.map(|e| e.to_string()).unwrap_or_default(),
		"_error": "",
	});
	let choices = picks.choices();
	let form = html! {
		form class="flex flex-col gap-5" method="post" "data-on:submit"=(act::submit(&url(""))) {
			div class="grid grid-cols-1 gap-4 sm:grid-cols-2" {
				(Input::new(Label("Name"), "name")
					.id("stack-name")
					.required()
					.autocomplete("off")
					.attr("maxlength", 60)
					.flag("autofocus")
					.flag("data-bind:name"))
				(with_servers(SelectField::new(Label("Server"), "server"), &choices)
					.required()
					.flag("data-bind:server"))
			}
			@if picks.servers().is_empty() {
				p class="text-sm text-destructive" { "No server is active, so nothing can be deployed yet. Check the Servers page." }
			}
			@if can_pick {
				(registry_select(&saved, ctx.team.id))
			}
			(TextArea::new(Label("docker-compose.yml"), "compose")
				.required()
				.class("min-h-80 font-mono text-sm")
				.attr("spellcheck", "false")
				.attr("autocomplete", "off")
				.attr("wrap", "off")
				.attr("placeholder", "services:\n  web:\n    image: nginx:1.27\n    ports:\n      - \"8080:80\"")
				.flag("data-bind:compose"))
			(placeholder(PANEL))
			(TextArea::new(Label("Variables (optional)"), "envText")
				.help(html! { "One NAME=value per line, for the " code class="font-mono" { "${NAME}" } " the file uses. Values are encrypted and never shown again." })
				.class("font-mono text-sm")
				.attr("spellcheck", "false")
				.attr("autocomplete", "off")
				.attr("wrap", "off")
				.attr("placeholder", "DB_PASSWORD=change-me")
				.attr("data-bind", "envText"))
			(Checkbox::new(Label("Deploy as soon as it is created"), "deploy").flag("data-bind:deploy"))
			(form_error())
			div class="flex flex-wrap items-center gap-2" {
				(Button::new("Create stack")
					.variant(Variant::Primary)
					.submit()
					.disabled(picks.servers().is_empty())
					.flag("data-indicator:_busy")
					.attr("data-attr:disabled", "$_busy"))
				(Button::new("Check file")
					.attr("data-on:click", act::post(&url("/validate")))
					.flag("data-indicator:_checking")
					.attr("data-attr:disabled", "$_checking"))
			}
		}
	};
	let body = html! {
		div class="flex flex-col gap-6" data-signals=(signals.to_string()) {
			(PageHead::new("New compose stack")
				.description("Paste a docker-compose.yml. podkit runs every service on one private network of the server you pick."))
			(Card::new().body(form))
		}
	};
	Ok(app_page(
		&ctx,
		"New compose stack",
		&crumbs(&ctx, &project, [("New compose stack", None)]),
		&body,
	))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(super) struct Signals {
	name: String,
	server: String,
	compose: String,
	#[serde(rename = "envText")]
	env_text: String,
	deploy: bool,
	environment: String,
	registry_id: String,
}

/// `NAME=value` per line. Blank lines and `#` comments are skipped; a leading `export ` and
/// one pair of surrounding quotes around the value are dropped.
fn parse_env(text: &str) -> Result<BTreeMap<String, String>, ServerError> {
	let mut env = BTreeMap::new();
	for (n, line) in text.lines().enumerate() {
		let line = line.trim();
		if line.is_empty() || line.starts_with('#') {
			continue;
		}
		let line = line.strip_prefix("export ").unwrap_or(line);
		let Some((key, value)) = line.split_once('=') else {
			return Err(ServerError::Validation(format!(
				"Variables, line {}: write NAME=value.",
				n + 1
			)));
		};
		let value = value.trim();
		let value = ['"', '\'']
			.iter()
			.find_map(|q| {
				value
					.strip_prefix(*q)
					.and_then(|v| v.strip_suffix(*q))
					.filter(|_| value.len() >= 2)
			})
			.unwrap_or(value);
		env.insert(key.trim().to_owned(), value.to_owned());
	}
	Ok(env)
}

/// What a failed check or create shows in the panel; `None` when the failure is not about
/// the file.
fn refusal(e: &ServerError) -> Option<Markup> {
	// A refusal with no keys is about a field (a bad name), not about the file.
	issues_of(e)
		.filter(|(_, rows)| !rows.is_empty())
		.map(|(headline, rows): (String, Vec<IssueRow>)| problems(PANEL, &headline, &rows))
}

pub(super) async fn validate(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project)): Path<(TeamId, ProjectId)>,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Result<Events, Fail> {
	let env = parse_env(&sig.env_text)?;
	let checked =
		service::validate(&s, ctx.user.id, ctx.team.id, project, &sig.compose, &env).await;
	let panel = match checked {
		Ok((warnings, missing)) => {
			let notes: Vec<String> = warnings
				.iter()
				.map(|w| match &w.service {
					Some(svc) => format!("{svc}: {} ({})", w.message, w.path),
					None => format!("{} ({})", w.message, w.path),
				})
				.collect();
			valid(PANEL, &notes, &missing)
		}
		Err(e) => match refusal(&e) {
			Some(panel) => panel,
			None => return Err(e.into()),
		},
	};
	Ok(sse::patch(&panel).and(sse::error("")))
}

pub(super) async fn create(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project)): Path<(TeamId, ProjectId)>,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Result<Events, Fail> {
	let server = parse(&sig.server)?;
	let environment = match sig.environment.trim() {
		"" => None,
		raw => Some(EnvironmentId(raw.parse::<i64>().map_err(|_| {
			ServerError::Validation("Unknown environment.".to_owned())
		})?)),
	};
	let input = CreateInput {
		name: sig.name.clone(),
		compose_yaml: sig.compose.clone(),
		env: parse_env(&sig.env_text)?,
		files: BTreeMap::new(),
		server,
		environment_id: environment,
		source: None,
		deploy: sig.deploy,
		registry: registry_choice(&sig.registry_id)?,
	};
	let (stack, _) = service::create(&s, ctx.user.id, ctx.team.id, project, input)
		.await
		.map_err(|e| match refusal(&e) {
			Some(panel) => sse::patch(&panel)
				.and(sse::error(
					"The file was not accepted. See the problems above.",
				))
				.into(),
			None => Fail::from(e),
		})?;
	let base = stack_url(ctx.team.id, project, stack.id.0);
	Ok(sse::redirect(&if sig.deploy {
		format!("{base}/deployments")
	} else {
		base
	}))
}

#[cfg(test)]
mod unit {
	use super::*;

	#[test]
	fn variables_are_name_equals_value_lines() {
		let env = parse_env(
			"# a comment\n\nDB_PASSWORD=hunter2\nexport NAME = \"quoted value\"\nEMPTY=\nQ='x'\n",
		)
		.unwrap();
		assert_eq!(env["DB_PASSWORD"], "hunter2");
		assert_eq!(env["NAME"], "quoted value");
		assert_eq!(env["EMPTY"], "");
		assert_eq!(env["Q"], "x");
		let err = parse_env("ok=1\nnot a pair").unwrap_err();
		assert!(err.to_string().contains("line 2"), "{err}");
	}
}
