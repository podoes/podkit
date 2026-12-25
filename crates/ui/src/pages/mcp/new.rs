//! The form that makes an MCP server: an image or a git repository, how it is reached,
//! and the server it runs on. Templates are the other way in; a link says so.

use axum::Router;
use axum::extract::{Form, Path, Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use chadcn::{Attributes, Label};
use chadcn_components::button::{Button, Variant};
use chadcn_components::card::Card;
use chadcn_components::choice::Checkbox;
use chadcn_components::field::{Input, InputKind, SelectField, TextArea};
use maud::{Markup, Render, html};
use serde::Deserialize;

use super::{mcp_url, new_url};
use crate::extract::TeamCtx;
use crate::layout::{app_page, form_error};
use crate::pages::servers::kit::while_busy;
use crate::{error, sse};
use podkit_core::applications::service as applications;
use podkit_core::error::ServerError;
use podkit_core::ids::{EnvironmentId, ProjectId, ServerId, TeamId};
use podkit_core::mcp_servers::Transport;
use podkit_core::mcp_servers::service::{self, CreateInput, Settings};
use podkit_core::projects;
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new().route(
		"/teams/{team_id}/projects/{project_id}/mcp/new",
		get(page).post(create),
	)
}

/// A card of the form: its title and the fields stacked under it.
fn fields(title: &str, description: Option<&str>, fields: &Markup) -> Markup {
	let mut card = Card::new()
		.flush()
		.title(title)
		.body(html! { div class="flex flex-col gap-4" { (fields) } });
	if let Some(description) = description {
		card = card.description(description);
	}
	card.render()
}

#[derive(Deserialize, Default)]
struct NewQuery {
	environment: Option<i64>,
}

async fn page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project)): Path<(TeamId, ProjectId)>,
	Query(q): Query<NewQuery>,
) -> Result<Markup, Response> {
	let fail = |e: ServerError| error::page(&ctx, &e);
	let project = projects::service::find(&s.db, ctx.user.id, ctx.team.id, project)
		.await
		.map_err(fail)?;
	let servers = applications::servers_for_create(&s.db, ctx.user.id, ctx.team.id)
		.await
		.map_err(fail)?;
	let environment = q.environment.map(|e| e.to_string()).unwrap_or_default();
	let back = format!("/teams/{}/projects/{}", ctx.team.id, project.id);
	let templates = format!(
		"/teams/{}/projects/{}/templates?q=mcp{}",
		ctx.team.id,
		project.id,
		if environment.is_empty() {
			String::new()
		} else {
			format!("&environment={environment}")
		}
	);
	let server_options: Vec<(String, String)> = servers
		.iter()
		.map(|s| (s.id.0.to_string(), s.name.clone()))
		.collect();
	let mut runs_on = server_options.iter().fold(
		SelectField::new(Label("Runs on"), "server_id").id("mcp-server"),
		|select, (value, text)| select.option(value, text),
	);
	if let Some((first, _)) = server_options.first() {
		runs_on = runs_on.selected(first);
	}
	let post = format!(
		"evt.preventDefault(); @post({}, {{contentType: 'form'}})",
		crate::sse::js_string(&format!(
			"{}{}",
			new_url(ctx.team.id, project.id),
			if environment.is_empty() {
				String::new()
			} else {
				format!("?environment={environment}")
			}
		))
	);
	let body = html! {
		div class="flex flex-col gap-6" data-signals="{_error: '', _busy: false}" {
			div class="flex flex-col gap-1" {
				h1 class="text-[length:var(--fs-3xl)] font-semibold" { "New MCP server" }
				p class="text-sm text-muted-foreground" {
					"A server that gives agents tools. Run an image or a repository here, then link it to an agent application; it is never exposed to the internet. Or "
					a class="underline" href=(templates) { "start from a template" } "."
				}
			}
			form class="flex flex-col gap-6" method="post" "data-on:submit"=(post) {
				(fields("Server", None, &html! {
					(Input::new(Label("Name"), "name").id("mcp-name").help("It is also the name in the gateway URL."))
					(runs_on)
				}))
				(fields("Source", Some("Fill in one. A private image or repository takes its credentials on the application's page afterwards."), &html! {
					(Input::new(Label("Image"), "image").id("mcp-image").help("For example ghcr.io/acme/mcp-server:1.2"))
					(Input::new(Label("Git repository"), "repo_url").id("mcp-repo").kind(InputKind::Url).help("Built from its Dockerfile on the main branch."))
				}))
				(fields("How it is reached", None, &html! {
					(SelectField::new(Label("Transport"), "transport")
						.id("mcp-transport")
						.option("stdio", "stdio, wrapped by podkit's bridge")
						.option("http", "Streamable HTTP, served by the image")
						.selected("stdio"))
					(Input::new(Label("Port"), "container_port").id("mcp-port").kind(InputKind::Number).value("8080").help("What the server, or the bridge for a stdio server, listens on."))
					(Input::new(Label("Endpoint path"), "path").id("mcp-path").value("/mcp"))
					(TextArea::new(Label("Command"), "command").id("mcp-command").help("stdio only: one argument per line. Empty runs the image's own command.").class("font-mono text-sm"))
				}))
				(Checkbox::new(Label("Deploy it now"), "deploy").id("mcp-deploy").checked(true))
				(form_error())
				div class="flex flex-wrap items-center justify-end gap-2" {
					(Button::link("Cancel", &back))
					(while_busy(Button::new("Create MCP server").variant(Variant::Primary).submit()))
				}
			}
		}
	};
	Ok(app_page(
		&ctx,
		"New MCP server",
		&[
			("Projects", Some(format!("/teams/{}/projects", ctx.team.id))),
			(project.name.as_str(), Some(back)),
			("New MCP server", None),
		],
		&body,
	))
}

#[derive(Deserialize)]
struct Fields {
	name: String,
	server_id: String,
	#[serde(default)]
	image: String,
	#[serde(default)]
	repo_url: String,
	#[serde(default)]
	transport: String,
	#[serde(default)]
	container_port: String,
	#[serde(default)]
	path: String,
	#[serde(default)]
	command: String,
	#[serde(default)]
	deploy: Option<String>,
}

fn input(fields: Fields, environment: Option<i64>) -> Result<CreateInput, ServerError> {
	let bad = |m: &str| ServerError::Validation(m.to_owned());
	let some = |s: &str| (!s.trim().is_empty()).then(|| s.trim().to_owned());
	let port = match some(&fields.container_port) {
		Some(p) => Some(p.parse::<i32>().map_err(|_| bad("The port is a number."))?),
		None => None,
	};
	Ok(CreateInput {
		name: fields.name,
		slug: None,
		server_id: fields
			.server_id
			.parse::<i64>()
			.map(ServerId)
			.map_err(|_| bad("Pick a server."))?,
		environment_id: environment.map(EnvironmentId),
		image: some(&fields.image),
		repo_url: some(&fields.repo_url),
		git_ref: None,
		dockerfile_path: None,
		container_port: port,
		settings: Settings {
			transport: Transport::parse(&fields.transport)
				.ok_or_else(|| bad("Pick a transport."))?,
			path: some(&fields.path),
			command: fields
				.command
				.lines()
				.map(str::trim)
				.filter(|l| !l.is_empty())
				.map(str::to_owned)
				.collect(),
		},
		deploy: fields.deploy.is_some(),
	})
}

async fn create(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project)): Path<(TeamId, ProjectId)>,
	Query(q): Query<NewQuery>,
	Form(fields): Form<Fields>,
) -> Response {
	let result = async {
		let input = input(fields, q.environment)?;
		service::create(&s, ctx.user.id, ctx.team.id, project, input).await
	}
	.await;
	match result {
		Ok(created) => {
			sse::redirect(&mcp_url(ctx.team.id, project, created.app.id)).into_response()
		}
		Err(e) => error::action(&e),
	}
}
