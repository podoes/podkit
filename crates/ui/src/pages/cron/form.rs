//! The create form and the fields it shares with the task page's settings form.
//!
//! A task's kind (and, for an exec task, its application) is chosen where the person came
//! from and cannot change afterwards, so the form never offers to turn one kind into the
//! other. The next five runs are shown under the schedule as the person types, read in the
//! task's own time zone.

use crate::act;
use crate::error::Fail;
use crate::extract::text_or_number;
use crate::sse::Events;
use axum::Router;
use axum::extract::{Path, Query, State};
use axum::response::Response;
use axum::routing::{get, post};
use chadcn::{Attributes, Label};
use chadcn_components::button::{Button, Variant};
use chadcn_components::card::Card;
use chadcn_components::choice::{Checkbox, RadioCards};
use chadcn_components::field::{Input, SelectField, TextArea};
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;

use super::task_url;
use crate::error;
use crate::extract::TeamCtx;
use crate::layout::{Page, crumbs, form_error};
use crate::pages::apps::app_url;
use crate::{pages::cron::cron_url, sse};
use podkit_core::applications::service::{self as applications, ApplicationView};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::cron::limits::{DEFAULT_BACKOFF_S, DEFAULT_TIMEOUT_S};
use podkit_core::cron::service::{self, CreateInput, UpdateInput};
use podkit_core::cron::{Concurrency, CronTask, Kind, schedule};
use podkit_core::environments;
use podkit_core::error::ServerError;
use podkit_core::ids::{ApplicationId, EnvironmentId, ProjectId, ServerId, TeamId};
use podkit_core::projects;
use podkit_core::servers::Server;
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	let base = "/teams/{team_id}/projects/{project_id}/cron";
	Router::new()
		.route(&format!("{base}/new"), get(new_page))
		.route(base, post(create))
		.route(&format!("{base}/preview"), post(preview))
}

/// Zones offered as suggestions; any IANA name is accepted.
const ZONES: [&str; 24] = [
	"UTC",
	"Europe/London",
	"Europe/Berlin",
	"Europe/Paris",
	"Europe/Madrid",
	"Europe/Rome",
	"Europe/Amsterdam",
	"Europe/Warsaw",
	"Europe/Istanbul",
	"Europe/Moscow",
	"America/New_York",
	"America/Chicago",
	"America/Denver",
	"America/Los_Angeles",
	"America/Sao_Paulo",
	"Africa/Cairo",
	"Africa/Johannesburg",
	"Asia/Dubai",
	"Asia/Kolkata",
	"Asia/Bangkok",
	"Asia/Shanghai",
	"Asia/Tokyo",
	"Australia/Sydney",
	"Pacific/Auckland",
];

/// Everything the form posts. Numbers and ids arrive as text and are read here, so a bad
/// one is a message under the form instead of a rejected request.
#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct Signals {
	#[serde(deserialize_with = "text_or_number")]
	environment: String,
	#[serde(deserialize_with = "text_or_number")]
	kind: String,
	#[serde(deserialize_with = "text_or_number")]
	application_id: String,
	#[serde(deserialize_with = "text_or_number")]
	server_id: String,
	name: String,
	image: String,
	command: String,
	pub(super) schedule: String,
	pub(super) timezone: String,
	#[serde(deserialize_with = "text_or_number")]
	timeout_s: String,
	#[serde(deserialize_with = "text_or_number")]
	concurrency: String,
	#[serde(deserialize_with = "text_or_number")]
	max_retries: String,
	#[serde(deserialize_with = "text_or_number")]
	retry_backoff_s: String,
	enabled: bool,
}

fn number(raw: &str, what: &str) -> Result<i32, ServerError> {
	raw.trim()
		.parse()
		.map_err(|_| ServerError::Validation(format!("{what} must be a whole number.")))
}

fn id(raw: &str, what: &str) -> Result<Option<i64>, ServerError> {
	let raw = raw.trim();
	if raw.is_empty() {
		return Ok(None);
	}
	raw.parse()
		.map(Some)
		.map_err(|_| ServerError::Validation(format!("Pick a valid {what}.")))
}

impl Signals {
	fn concurrency(&self) -> Result<Concurrency, ServerError> {
		Concurrency::parse(self.concurrency.trim())
			.ok_or_else(|| ServerError::Validation("Pick what to do when a run overlaps.".into()))
	}

	fn create_input(&self) -> Result<CreateInput, ServerError> {
		let kind = Kind::parse(self.kind.trim())
			.ok_or_else(|| ServerError::Validation("Pick what the task runs in.".into()))?;
		let environment = id(&self.environment, "environment")?
			.map(EnvironmentId)
			.ok_or_else(|| ServerError::Validation("Pick an environment.".into()))?;
		Ok(CreateInput {
			environment,
			name: self.name.clone(),
			kind,
			application: id(&self.application_id, "application")?.map(ApplicationId),
			server: id(&self.server_id, "server")?.map(ServerId),
			image: Some(self.image.clone()),
			command: self.command.clone(),
			schedule: self.schedule.clone(),
			timezone: self.timezone.clone(),
			timeout_s: number(&self.timeout_s, "The timeout")?,
			concurrency: self.concurrency()?,
			max_retries: number(&self.max_retries, "Retries")?,
			retry_backoff_s: number(&self.retry_backoff_s, "The retry delay")?,
			enabled: self.enabled,
		})
	}

	pub(super) fn update_input(&self, task: &CronTask) -> Result<UpdateInput, ServerError> {
		Ok(UpdateInput {
			name: Some(self.name.clone()),
			image: (task.kind == Kind::Container).then(|| self.image.clone()),
			server: if task.application_id.is_none() && task.kind == Kind::Container {
				id(&self.server_id, "server")?.map(ServerId)
			} else {
				None
			},
			command: Some(self.command.clone()),
			schedule: Some(self.schedule.clone()),
			timezone: Some(self.timezone.clone()),
			timeout_s: Some(number(&self.timeout_s, "The timeout")?),
			concurrency: Some(self.concurrency()?),
			max_retries: Some(number(&self.max_retries, "Retries")?),
			retry_backoff_s: Some(number(&self.retry_backoff_s, "The retry delay")?),
			enabled: Some(self.enabled),
		})
	}
}

/// The names of every signal the settings form binds, for the save bar.
pub(super) const FIELDS: [&str; 12] = [
	"enabled",
	"name",
	"application_id",
	"server_id",
	"image",
	"command",
	"schedule",
	"timezone",
	"timeout_s",
	"concurrency",
	"max_retries",
	"retry_backoff_s",
];

/// The next runs under the schedule field, or why the expression is not valid.
pub(super) fn hint(runs: &Result<Vec<OffsetDateTime>, String>, timezone: &str) -> Markup {
	html! {
		div id="cron-hint" class="text-sm font-normal" role="status" {
			@match runs {
				Ok(runs) => {
					p class="text-xs text-muted-foreground" { "Next runs, in " (timezone) }
					ol class="mt-1 flex flex-col gap-0.5 font-mono text-xs text-muted-foreground" {
						@for run in runs { li { (schedule::local_text(*run, timezone)) } }
					}
				},
				Err(why) => p class="text-destructive" { "Not a valid schedule: " (why) },
			}
		}
	}
}

pub(super) fn upcoming(schedule_text: &str, timezone: &str) -> Result<Vec<OffsetDateTime>, String> {
	schedule::upcoming(
		schedule_text.trim(),
		timezone.trim(),
		OffsetDateTime::now_utc(),
		schedule::PREVIEW_RUNS,
	)
}

/// A preset for the cron field: sets it and asks for the preview.
fn preset(label: &str, cron: &str, preview: &act::Js) -> Markup {
	let click = act::set("schedule", cron).then(preview);
	html! {
		button type="button" class="ui-chip" "data-on:click"=(click) { (label) }
	}
}

/// What the form needs to list: the environment's applications and the team's servers.
pub(super) struct Choices {
	pub apps: Vec<ApplicationView>,
	pub servers: Vec<Server>,
}

pub(super) async fn choices(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	environment: EnvironmentId,
) -> Result<Choices, ServerError> {
	let apps =
		applications::list(&s.db, ctx.user.id, ctx.team.id, project, Some(environment)).await?;
	// Someone who may not read servers can still pick an application.
	let servers = podkit_core::servers::service::list(&s.db, ctx.user.id, ctx.team.id)
		.await
		.unwrap_or_default();
	Ok(Choices { apps, servers })
}

/// What the fields are drawn from. On the create form the kind (and the application, when
/// the person came from its tab) is fixed by where they came from; on a task's page neither
/// can change, so `editing` locks both.
pub(super) struct Layout<'a> {
	pub ctx: &'a TeamCtx,
	pub project: ProjectId,
	pub kind: Kind,
	pub locked_app: bool,
	pub choices: &'a Choices,
	pub runs: &'a Result<Vec<OffsetDateTime>, String>,
	pub timezone: &'a str,
	pub editing: bool,
}

/// The fields of the create form and of a task's settings.
#[allow(
	clippy::too_many_lines,
	reason = "one form: its fields read best in the order they appear"
)]
pub(super) fn fields(layout: &Layout<'_>) -> Markup {
	let Layout {
		ctx,
		project,
		kind,
		locked_app,
		choices,
		runs,
		timezone,
		editing,
	} = *layout;
	let preview_call = act::post(&format!("{}/preview", cron_url(ctx.team.id, project)));
	let exec = kind == Kind::Exec;
	let apps: Vec<(String, &str)> = choices
		.apps
		.iter()
		.map(|app| (app.id.0.to_string(), app.name.as_str()))
		.collect();
	let servers: Vec<(String, &str)> = choices
		.servers
		.iter()
		.map(|server| (server.id.0.to_string(), server.name.as_str()))
		.collect();
	let mut application = SelectField::new(
		Label(if exec {
			"Application"
		} else {
			"Based on an application (optional)"
		}),
		"application_id",
	)
	.id("cron-application_id")
	.disabled(editing || (exec && locked_app))
	.flag("data-bind:application_id");
	if !exec {
		application = application
			.option("", "None")
			.help("The task inherits the app's environment variables, networks and server.");
	} else if !(locked_app || editing) {
		application = application.required().option("", "Pick an application");
	}
	let application = apps.iter().fold(application, |select, (value, name)| {
		select.option(value, name)
	});
	let mut server = SelectField::new(Label("Server"), "server_id")
		.id("cron-server_id")
		.help("Only used when no application is picked.")
		.flag("data-bind:server_id");
	if choices.servers.is_empty() {
		server = server.disabled(true).option("", "The application's server");
	} else if !editing {
		server = server.option("", "The application's server");
	}
	let server = servers
		.iter()
		.fold(server, |select, (value, name)| select.option(value, name));
	let command = if exec {
		"Command, run in the app's container"
	} else {
		"Command"
	};
	let concurrency = Concurrency::ALL.into_iter().fold(
		RadioCards::new(Label("If the previous run is still going"), "concurrency")
			.flag("data-bind:concurrency"),
		|cards, c| cards.card(c.as_str(), c.label(), concurrency_hint(c)),
	);
	html! {
		div class="ui-pair" {
			(input("Name", "name")
				.required()
				.autocomplete("off")
				.placeholder(if exec { "Laravel scheduler" } else { "Nightly cleanup" })
				.attr("maxlength", 100)
				.flag("data-bind:name"))
			(application)
		}
		@if !exec {
			div class="ui-pair" {
				(typed("Image", "image")
					.placeholder("docker.io/library/busybox")
					.help("Leave empty to use the application's current image.")
					.flag("data-bind:image"))
				(server)
			}
		}
		(TextArea::new(Label(command), "command")
			.id("cron-command")
			.required()
			.rows(2)
			.help("Split on spaces. Quotes group words; there is no shell, so pipes and && do nothing. Run sh -c '…' for those.")
			.class("font-mono text-sm")
			.attr("maxlength", 4000)
			.attr("spellcheck", "false")
			.attr("autocapitalize", "none")
			.attr("placeholder", if exec { "php artisan schedule:run" } else { "date" })
			.flag("data-bind:command"))
		div class="ui-pair" {
			(typed("Schedule (cron, five fields)", "schedule")
				.required()
				.placeholder("*/5 * * * *")
				.class("font-mono")
				.flag("data-bind:schedule")
				.attr("data-on:input__debounce.400ms", &preview_call))
			(typed("Time zone", "timezone")
				.required()
				.placeholder("UTC")
				.attr("list", "cron-zones")
				.flag("data-bind:timezone")
				.attr("data-on:input__debounce.400ms", &preview_call))
			datalist id="cron-zones" {
				@for zone in ZONES { option value=(zone) {} }
			}
		}
		(hint(runs, timezone))
		div class="ui-chips" role="group" aria-label="Schedule presets" {
			(preset("Every minute", "* * * * *", &preview_call))
			(preset("Every 5 minutes", "*/5 * * * *", &preview_call))
			(preset("Hourly", "0 * * * *", &preview_call))
			(preset("Daily at 03:00", "0 3 * * *", &preview_call))
			(preset("Weekly, Sunday 03:00", "0 3 * * 0", &preview_call))
		}
		(concurrency)
		div class="ui-pair" {
			(count("Timeout (seconds)", "timeout_s")
				.help("The run is killed after this long. At most 86400.")
				.flag("data-bind:timeout_s"))
			(count("Retries", "max_retries")
				.help("Extra attempts after a failure, 0 to 10.")
				.flag("data-bind:max_retries"))
		}
		(count("Delay before a retry (seconds)", "retry_backoff_s")
			.help("It doubles with every attempt.")
			.flag("data-bind:retry_backoff_s"))
		(Checkbox::new(Label("Enabled. A paused task keeps its history and does not run."), "enabled")
			.id("cron-enabled")
			.flag("data-bind:enabled"))
	}
}

/// A field of the task form, with an id of its own on the page.
fn input<'a>(label: &'a str, name: &'static str) -> Input<'a> {
	Input::new(Label(label), name).id(match name {
		"name" => "cron-name",
		"image" => "cron-image",
		"schedule" => "cron-schedule",
		"timezone" => "cron-timezone",
		other => other,
	})
}

/// Text a machine reads: nothing corrected, capitalised or suggested.
fn typed<'a>(label: &'a str, name: &'static str) -> Input<'a> {
	input(label, name)
		.autocomplete("off")
		.attr("spellcheck", "false")
		.attr("autocapitalize", "none")
}

/// A whole number, typed as text so a bad one is the server's message.
fn count<'a>(label: &'a str, name: &'static str) -> Input<'a> {
	input(label, name)
		.required()
		.autocomplete("off")
		.attr("inputmode", "numeric")
}

fn concurrency_hint(c: Concurrency) -> &'static str {
	match c {
		Concurrency::Skip => "The new run is recorded as skipped.",
		Concurrency::Queue => "The new run waits until the old one ends.",
		Concurrency::Allow => "Both run at the same time.",
	}
}

/// The signals a form starts with.
pub(super) fn seed(
	task: Option<&CronTask>,
	kind: Kind,
	environment: EnvironmentId,
	app: Option<ApplicationId>,
) -> Value {
	let text = |v: Option<i64>| v.map_or_else(String::new, |v| v.to_string());
	match task {
		Some(t) => json!({
			"environment": t.environment_id.0.to_string(), "kind": t.kind.as_str(),
			"application_id": text(t.application_id.map(|a| a.0)),
			"server_id": t.server_id.0.to_string(),
			"name": t.name, "image": t.image.clone().unwrap_or_default(), "command": t.command,
			"schedule": t.schedule, "timezone": t.timezone, "timeout_s": t.timeout_s.to_string(),
			"concurrency": t.concurrency.as_str(), "max_retries": t.max_retries.to_string(),
			"retry_backoff_s": t.retry_backoff_s.to_string(), "enabled": t.enabled,
			"_error": "",
		}),
		None => json!({
			"environment": environment.0.to_string(), "kind": kind.as_str(),
			"application_id": text(app.map(|a| a.0)), "server_id": "",
			"name": "", "image": "", "command": "",
			"schedule": "*/5 * * * *", "timezone": "UTC",
			"timeout_s": DEFAULT_TIMEOUT_S.to_string(), "concurrency": "skip",
			"max_retries": "0", "retry_backoff_s": DEFAULT_BACKOFF_S.to_string(), "enabled": true,
			"_error": "",
		}),
	}
}

#[derive(Deserialize)]
struct NewQuery {
	environment: Option<EnvironmentId>,
	kind: Option<String>,
	application: Option<ApplicationId>,
}

async fn new_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project)): Path<(TeamId, ProjectId)>,
	Query(q): Query<NewQuery>,
) -> Result<Markup, Response> {
	let fail = |e| error::page(&ctx, &e);
	if !ctx.perms.can(Action::Create, Resource::Cron) {
		return Err(fail(ServerError::Forbidden));
	}
	let project = projects::service::find(&s.db, ctx.user.id, ctx.team.id, project)
		.await
		.map_err(fail)?;
	let env = environments::service::resolve(&s.db, ctx.team.id, project.id, q.environment)
		.await
		.map_err(fail)?;
	let env = environments::service::get(&s.db, ctx.user.id, ctx.team.id, project.id, env)
		.await
		.map_err(fail)?;
	let kind = q
		.kind
		.as_deref()
		.and_then(Kind::parse)
		.unwrap_or(Kind::Exec);
	let choices = choices(&s, &ctx, project.id, env.id).await.map_err(fail)?;
	let app = q
		.application
		.filter(|a| choices.apps.iter().any(|x| x.id == *a));
	let locked = app.is_some() && kind == Kind::Exec;
	let signals = seed(None, kind, env.id, app).to_string();
	let runs = upcoming("*/5 * * * *", "UTC");
	let post = act::submit(&cron_url(ctx.team.id, project.id));
	let back = app.map_or_else(
		|| cron_url(ctx.team.id, project.id),
		|a| format!("{}/cron", app_url(ctx.team.id, project.id, a)),
	);
	let title = match kind {
		Kind::Exec => "New scheduled command",
		Kind::Container => "New one-shot container",
	};
	let lede = match kind {
		Kind::Exec => "Runs a command inside a running application's container.",
		Kind::Container => {
			"Starts a container from an image, runs the command and removes it. With an application picked it inherits that app's environment and networks."
		}
	};
	let body = html! {
			form id="cron-form" method="post" "data-on:submit"=(post) aria-label="New scheduled task" {
				(Card::new()
					.flush()
					.title("Task")
					.description("Everything can be changed later except what it runs in.")
					.body(html! {
						(fields(&Layout { ctx: &ctx, project: project.id, kind, locked_app: locked, choices: &choices, runs: &runs, timezone: "UTC", editing: false }))
						(form_error())
					})
					.footer(html! {
						(Button::link("Cancel", &back))
						(Button::new("Create task")
							.variant(Variant::Primary)
							.submit()
							.flag("data-indicator:_busy")
							.attr("data-attr:disabled", "$_busy"))
					}))
			}
	};
	let trail = [
		("Scheduled tasks", Some(cron_url(ctx.team.id, project.id))),
		(title, None),
	];
	Ok(Page::new(title)
		.eyebrow(html! { (project.name) " / " (env.name) })
		.description(lede)
		.crumbs(crumbs(&ctx, &project, trail))
		.class("ui-wide ui-page-body")
		.signals(signals)
		.body(body)
		.render(&ctx))
}

async fn create(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project)): Path<(TeamId, ProjectId)>,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Result<Events, Fail> {
	let input = sig.create_input()?;
	let task = service::create(&s.db, ctx.user.id, ctx.team.id, project, input).await?;
	Ok(sse::redirect(&task_url(ctx.team.id, project, task.id)))
}

/// The next runs for what is typed, patched under the field.
async fn preview(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project)): Path<(TeamId, ProjectId)>,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Result<Events, Fail> {
	let _ = project;
	let runs = service::preview(
		&s.db,
		ctx.user.id,
		ctx.team.id,
		&sig.schedule,
		&sig.timezone,
	)
	.await?;
	Ok(sse::patch(&hint(&runs, sig.timezone.trim())))
}
