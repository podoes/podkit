//! The deploy dialog: project, environment, server, name, the template's questions, Deploy.
//!
//! It posts the form as signals to `templates::service::deploy`, which authorizes, scopes
//! (project, environment and server must all be the team's), fills in the variables and
//! creates an image application or a stack. On success the browser goes to the new
//! resource's live log. A template may list generated credentials the user logs in with
//! (`reveal`); those come back once, in this response, so the dialog shows them in place of
//! redirecting, with a link to the new resource. Nothing else generated is ever shown.

use std::collections::BTreeMap;

use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use chadcn::{Attributes, Id, Label};
use chadcn_components::button::{Button, IconButton, Variant};
use chadcn_components::field::{CopyField, Input, PasswordField, SelectField};
use chadcn_components::icon as icons;
use datastar::axum::ReadSignals;
use maud::{Markup, Render, html};
use serde::Deserialize;
use serde_json::{Value, json};

use super::Place;
use crate::act;
use crate::components::{registry_choice, registry_select};
use crate::extract::TeamCtx;
use crate::layout::form_error;
use crate::sse::{self, js_string};
use crate::{error, pages};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::environments::{self, Environment};
use podkit_core::error::ServerError;
use podkit_core::ids::{ApplicationId, EnvironmentId, ProjectId, ServerId, TeamId};
use podkit_core::projects::Project;
use podkit_core::registries::{self, Registry};
use podkit_core::servers::{self, Server, ServerStatus};
use podkit_core::state::AppState;
use podkit_core::templates::service::{DeployInput, Deployed, Kind};
use podkit_core::templates::{self, Loaded, VariableInfo};

pub(super) const DIALOG_ID: Id<'static> = Id::new("tpl-deploy");

/// What the dialog offers to pick from.
pub(super) struct Targets {
	projects: Vec<Project>,
	project: Option<ProjectId>,
	environments: Vec<Environment>,
	environment: Option<EnvironmentId>,
	servers: Vec<Server>,
	/// The team's saved registries; empty when the user may not read them.
	registries: Vec<Registry>,
}

pub(super) async fn load_targets(
	s: &AppState,
	ctx: &TeamCtx,
	place: Place,
) -> Result<Targets, ServerError> {
	let projects: Vec<Project> =
		podkit_core::projects::service::list(&s.db, ctx.user.id, ctx.team.id)
			.await?
			.into_iter()
			.map(|p| p.project)
			.collect();
	let project = place
		.project
		.filter(|p| projects.iter().any(|x| x.id == *p))
		.or_else(|| projects.first().map(|p| p.id));
	let environments = match project {
		Some(p) => environments::service::list(&s.db, ctx.user.id, ctx.team.id, p).await?,
		None => Vec::new(),
	};
	let environment = environments
		.iter()
		.find(|e| Some(e.id.0) == place.environment)
		.or_else(|| environments.first())
		.map(|e| e.id);
	let servers = servers::service::list(&s.db, ctx.user.id, ctx.team.id)
		.await?
		.into_iter()
		.filter(|x| x.status == ServerStatus::Active)
		.collect();
	let registries = if ctx.perms.can(Action::Read, Resource::Registry) {
		registries::service::list(&s.db, ctx.user.id, ctx.team.id).await?
	} else {
		Vec::new()
	};
	Ok(Targets {
		projects,
		project,
		environments,
		environment,
		servers,
		registries,
	})
}

/// The answers the form can take: inputs and hostnames, in the order the page lists them.
/// The field `v<i>` of the form is the i-th of these, so a variable's name never has to be
/// a signal name.
fn asked(vars: &[VariableInfo]) -> Vec<&VariableInfo> {
	vars.iter().filter(|v| v.kind != "generated").collect()
}

fn environment_field(environments: &[Environment], selected: Option<EnvironmentId>) -> Markup {
	let choices: Vec<(String, &str)> = environments
		.iter()
		.map(|e| (e.id.0.to_string(), e.name.as_str()))
		.collect();
	let selected = selected.map(|e| e.0.to_string());
	let mut select = choices.iter().fold(
		SelectField::new(Label("Environment"), "tpl-environment")
			.required()
			.flag("data-bind:environment"),
		|select, (value, name)| select.option(value, name),
	);
	if let Some(selected) = &selected {
		select = select.selected(selected);
	}
	// The wrapper is what a change of project patches.
	html! { div id="tpl-env-field" { (select) } }
}

fn var_field(i: usize, v: &VariableInfo) -> Markup {
	let name = v
		.label
		.clone()
		.unwrap_or_else(|| v.name.replace(['_', '-'], " "));
	let title = if v.kind == "input" && !v.required {
		format!("{name} (optional)")
	} else {
		name
	};
	let (id, bind) = (format!("tpl-var-{i}"), format!("v{i}"));
	let required = v.kind == "input" && v.required;
	let help = (v.description.is_some() || v.secret).then(|| {
		html! {
			@if let Some(d) = &v.description { (d) }
			@if v.secret {
				@if v.description.is_some() { br; }
				"Stored encrypted. It is never shown again."
			}
		}
	});
	if v.secret {
		let mut field = PasswordField::new(Label(&title), &id)
			.new_password()
			.attr("spellcheck", "false")
			.attr("data-bind", &bind);
		if required {
			field = field.required();
		}
		if let Some(help) = help {
			field = field.help(help);
		}
		return field.render();
	}
	let mut field = Input::new(Label(&title), &id)
		.autocomplete("off")
		.attr("spellcheck", "false")
		.attr("data-bind", &bind);
	if v.kind == "domain" {
		field = field.placeholder("Leave empty for a free hostname");
	}
	if required {
		field = field.required();
	}
	if let Some(help) = help {
		field = field.help(help);
	}
	field.render()
}

/// The starting value of every signal the dialog binds.
fn signals(t: &Loaded, vars: &[VariableInfo], targets: &Targets) -> Value {
	let mut s = json!({
		"project": targets.project.map(|p| p.0.to_string()).unwrap_or_default(),
		"environment": targets.environment.map(|e| e.0.to_string()).unwrap_or_default(),
		"server": targets.servers.first().map(|x| x.id.0.to_string()).unwrap_or_default(),
		"name": t.template.name,
		"registry_id": "",
		"_error": "",
	});
	for (i, v) in asked(vars).iter().enumerate() {
		// A secret has no default to show; everything else starts at its default.
		s[format!("v{i}")] =
			Value::String(v.default.clone().filter(|_| !v.secret).unwrap_or_default());
	}
	s
}

fn no_target(targets: &Targets) -> Option<Markup> {
	if targets.projects.is_empty() {
		return Some(html! {
			p class="text-sm" { "You need a project to deploy into. Create one first." }
		});
	}
	if targets.servers.is_empty() {
		return Some(html! {
			p class="text-sm" { "No server is active, so nothing can be deployed yet. Check the Servers page." }
		});
	}
	None
}

/// The dialog's title and the line under it, with the button that closes it. The panel is one
/// element, so a deploy with credentials can swap all of it while the dialog is open.
fn dialog_head(title: &str, description: &str) -> Markup {
	html! {
		div class="cn-dialog-head" {
			div {
				h2 id="tpl-deploy-title" class="cn-dialog-title" { (title) }
				p id="tpl-deploy-description" class="cn-dialog-text" { (description) }
			}
			(IconButton::new(Label("Close"), icons::X)
				.variant(Variant::Ghost)
				.closes(DIALOG_ID))
		}
	}
}

/// What is asked before a deploy: where it goes, its name and the template's questions.
fn deploy_form(place: Place, t: &Loaded, vars: &[VariableInfo], targets: &Targets) -> Markup {
	let id = &t.template.id;
	let url = format!("/teams/{}/templates/{id}/deploy", place.team);
	let envs_url = format!("/teams/{}/templates/{id}/environments", place.team);
	let projects: Vec<(String, &str)> = targets
		.projects
		.iter()
		.map(|p| (p.id.0.to_string(), p.name.as_str()))
		.collect();
	let servers: Vec<(String, &str)> = targets
		.servers
		.iter()
		.map(|x| (x.id.0.to_string(), x.name.as_str()))
		.collect();
	let selected = targets.project.map(|p| p.0.to_string());
	let change = format!("@get({})", js_string(&envs_url));
	let mut project = projects.iter().fold(
		SelectField::new(Label("Project"), "tpl-project")
			.required()
			.flag("autofocus")
			.flag("data-bind:project")
			.attr("data-on:change", &change),
		|select, (value, name)| select.option(value, name),
	);
	if let Some(selected) = &selected {
		project = project.selected(selected);
	}
	let server = servers.iter().fold(
		SelectField::new(Label("Server"), "tpl-server")
			.required()
			.flag("data-bind:server"),
		|select, (value, name)| select.option(value, name),
	);
	let questions = asked(vars);
	html! {
		form id="tpl-deploy-form" class="cn-dialog-body" method="post" "data-on:submit"=(act::submit(&url)) {
			div class="grid grid-cols-1 gap-4 sm:grid-cols-2" {
				(project)
				(environment_field(&targets.environments, targets.environment))
				(server)
				@if !targets.registries.is_empty() {
					(registry_select(&targets.registries, place.team))
				}
				(Input::new(Label("Name"), "tpl-name")
					.required()
					.autocomplete("off")
					.attr("maxlength", 60)
					.flag("data-bind:name"))
			}
			@if !questions.is_empty() {
				fieldset {
					legend { "Variables" }
					@for (i, v) in questions.iter().enumerate() {
						(var_field(i, v))
					}
				}
			}
			(form_error())
		}
	}
}

/// A dialog written by hand, because a deploy that makes credentials swaps the panel inside it
/// while it is open.
pub(super) fn dialog(place: Place, l: &Loaded, vars: &[VariableInfo], targets: &Targets) -> Markup {
	let title = format!("Deploy {}", l.template.name);
	let description = if l.plain_app {
		"It runs as one application on the server you pick.".to_owned()
	} else {
		format!(
			"It runs as a stack of {} services on the server you pick.",
			l.services.len()
		)
	};
	let blocked = no_target(targets);
	html! {
		dialog id=(DIALOG_ID.as_str()) class="cn-dialog ui-dialog-wide" closedby="any"
			aria-labelledby="tpl-deploy-title" aria-describedby="tpl-deploy-description"
			"data-signals"=(signals(l, vars, targets).to_string()) {
			div id="tpl-deploy-panel" class="ui-dlg-panel" {
				(dialog_head(&title, &description))
				@if let Some(blocked) = &blocked {
					div class="cn-dialog-body" { (blocked) }
					div class="cn-dialog-foot" {
						(Button::new("Close").closes(DIALOG_ID).flag("autofocus"))
					}
				} @else {
					(deploy_form(place, l, vars, targets))
					div class="cn-dialog-foot" {
						(Button::new("Cancel").closes(DIALOG_ID))
						(Button::new("Deploy")
							.variant(Variant::Primary)
							.submit()
							.attr("form", "tpl-deploy-form")
							.attr("data-busy-label", "Deploying")
							.flag("data-indicator:_busy")
							.attr("data-attr:disabled", "$_busy"))
					}
				}
			}
		}
	}
}

// --- the environment select follows the project ----------------------------------------

#[derive(Debug, Default, Deserialize)]
pub(super) struct ProjectSignal {
	#[serde(default)]
	project: String,
}

pub(super) async fn environments(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, _)): Path<(TeamId, String)>,
	ReadSignals(sig): ReadSignals<Option<ProjectSignal>>,
) -> Response {
	let Some(project) = sig
		.unwrap_or_default()
		.project
		.parse::<i64>()
		.ok()
		.map(ProjectId)
	else {
		return error::action(&ServerError::Validation("Pick a project.".to_owned()));
	};
	match environments::service::list(&s.db, ctx.user.id, ctx.team.id, project).await {
		Ok(list) => {
			let first = list.first().map(|e| e.id);
			sse::patch(&environment_field(&list, first))
				.and(sse::signals(&json!({
					"environment": first.map(|e| e.0.to_string()).unwrap_or_default(),
				})))
				.into_response()
		}
		Err(e) => error::action(&e),
	}
}

// --- deploy ------------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(super) struct DeploySignals {
	project: String,
	environment: String,
	server: String,
	name: String,
	registry_id: String,
	/// `v0`, `v1`, ...: the answers, in the order of the page's list.
	#[serde(flatten)]
	rest: BTreeMap<String, Value>,
}

fn id(raw: &str, what: &str) -> Result<i64, ServerError> {
	raw.trim()
		.parse()
		.map_err(|_| ServerError::Validation(format!("Pick a {what}.")))
}

/// Where a finished deploy leads: the new application's deployment, or the stack's.
fn target(team: TeamId, project: ProjectId, d: &Deployed) -> String {
	match d.kind {
		Kind::Application => format!(
			"{}/deployments/{}",
			pages::apps::app_url(team, project, ApplicationId(d.id)),
			d.deploy_id
		),
		Kind::Stack => format!(
			"/teams/{team}/projects/{project}/stacks/{}/deployments",
			d.id
		),
	}
}

/// One generated credential to sign in with, ready to copy.
fn credential(i: usize, name: &str, value: &str) -> Markup {
	CopyField::new(Label(name), &format!("tpl-credential-{i}"), value).render()
}

fn credentials_panel(href: &str, d: &Deployed) -> Markup {
	html! {
		div id="tpl-deploy-panel" class="ui-dlg-panel" {
			(dialog_head(
				&format!("{} is deploying", d.name),
				"Use these to sign in. podkit shows them only now and cannot show them again.",
			))
			div class="cn-dialog-body" {
				@for (i, (name, value)) in d.credentials.iter().enumerate() {
					(credential(i, name, value))
				}
			}
			div class="cn-dialog-foot" {
				(Button::link(&format!("Open {}", d.name), href).variant(Variant::Primary))
			}
		}
	}
}

pub(super) async fn deploy(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, template)): Path<(TeamId, String)>,
	ReadSignals(sig): ReadSignals<DeploySignals>,
) -> Response {
	let result = async {
		let loaded = templates::find(&template).ok_or(ServerError::NotFound)?;
		let project = ProjectId(id(&sig.project, "project")?);
		let server = ServerId(id(&sig.server, "server")?);
		let environment = match sig.environment.trim() {
			"" => None,
			raw => Some(EnvironmentId(id(raw, "environment")?)),
		};
		let vars = templates::variables(&loaded.template);
		let mut inputs = BTreeMap::new();
		for (i, v) in asked(&vars).iter().enumerate() {
			let answer = match sig.rest.get(&format!("v{i}")) {
				Some(Value::String(text)) => text.trim().to_owned(),
				_ => String::new(),
			};
			if !answer.is_empty() {
				inputs.insert(v.name.clone(), answer);
			}
		}
		let name = Some(sig.name.trim().to_owned()).filter(|n| !n.is_empty());
		let deployed = templates::service::deploy(
			&s,
			ctx.user.id,
			ctx.team.id,
			project,
			environment,
			server,
			&template,
			DeployInput {
				name,
				inputs,
				model: None,
				registry: registry_choice(&sig.registry_id)?,
			},
		)
		.await?;
		Ok::<_, ServerError>((project, deployed))
	}
	.await;
	match result {
		Ok((project, d)) => {
			let href = target(ctx.team.id, project, &d);
			if d.credentials.is_empty() {
				sse::redirect(&href).into_response()
			} else {
				sse::patch(&credentials_panel(&href, &d))
					.and(sse::signals(&json!({ "_error": "" })))
					.into_response()
			}
		}
		Err(e) => error::action(&e),
	}
}
