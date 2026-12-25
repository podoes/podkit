//! External resources: a database or service outside podkit, named once and read by
//! applications and stacks with `${{ext.<name>.<KEY>}}`. A literal value is write-only, so
//! no page here ever holds one.

use crate::pages::project_url;
use std::fmt::Write as _;

use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde_json::{Map, Value, json};

use chadcn::{Attributes, Label};
use chadcn_components::button::{Button, Size, Variant};
use chadcn_components::card::Card;
use chadcn_components::field::{Input, PasswordField, SelectField};
use maud::Render;

use crate::components::{LogoSize, glyph, icon, logo, table};
use crate::extract::TeamCtx;
use crate::layout::{app_page, form_error};
use crate::pages::apps::app_url;
use crate::pages::databases::resource_head;
use crate::pages::in_env::InEnv;
use crate::pages::settings::secret_providers;
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::error::ServerError;
use podkit_core::external_resources::service::{
	self as external, Change, Detail, NewExternal, Summary, VarInput,
};
use podkit_core::external_resources::{Preset, VarSource};
use podkit_core::ids::{ApplicationId, ExternalResourceId, ProjectId, TeamId};
use podkit_core::projects::overview::ResourceKind;
use podkit_core::projects::{self, Project};
use podkit_core::state::AppState;

#[cfg(test)]
mod tests;

/// The rows the new-resource form can grow to; more are added on the resource's page.
const ROWS: usize = 20;

pub fn router() -> Router<AppState> {
	const ONE: &str = "/teams/{team_id}/projects/{project_id}/external/{external_id}";
	Router::new()
		.route(
			"/teams/{team_id}/projects/{project_id}/{env_slug}/external/new",
			get(new_page).post(create),
		)
		.route(ONE, get(page))
		.route(&format!("{ONE}/settings"), post(save))
		.route(&format!("{ONE}/variables"), post(set_variable))
		.route(&format!("{ONE}/variables/{{key}}/delete"), post(unset))
		.route(&format!("{ONE}/delete"), post(remove))
}

type EnvPath = Path<(TeamId, ProjectId, String)>;
type OnePath = Path<(TeamId, ProjectId, ExternalResourceId)>;

pub(crate) fn url(team: TeamId, project: ProjectId, id: ExternalResourceId) -> String {
	format!("{}/external/{id}", project_url(team, project))
}

/// The mark of a preset: its logo, or a cloud for a custom one.
fn mark(preset: Preset, size: LogoSize) -> Markup {
	if preset == Preset::Custom {
		icon("cloud")
	} else {
		logo(preset.slug(), size)
	}
}

/// The environment's external resources under its other resources.
pub(crate) fn panel(team: TeamId, project: ProjectId, shown: &[&Summary]) -> Markup {
	html! {
		@if !shown.is_empty() {
			(Card::new()
				.flush()
				.class("ui-res-panel")
				.attr("role", "region")
				.attr("aria-label", "External resources")
				.body(panel_rows(team, project, shown)))
		}
	}
}

fn panel_rows(team: TeamId, project: ProjectId, shown: &[&Summary]) -> Markup {
	html! {
				div class="ui-res-panel-h" { h2 class="cn-card-title" { "External resources" } }
				ul class="ui-res-rows" {
					@for x in shown {
						li class="ui-res ui-res-row" data-kind="external" data-resource=(x.resource.id) {
							div class="ui-res-logo" {
								span class="ui-res-tile" aria-hidden="true" { (mark(x.resource.preset, LogoSize::Sm)) }
							}
							div class="ui-res-main" {
								h3 class="ui-res-name" {
									a href=(url(team, project, x.resource.id)) class="ui-res-link" { (x.resource.name) }
								}
								span class="ui-res-kind" { span class="ui-visually-hidden" { "External resource" } }
							}
							p class="ui-res-sub" {
								span {
									(x.resource.preset.slug())
									@if !x.resource.detail.is_empty() { " \u{b7} " (x.resource.detail) }
								}
							}
						}
					}
				}
	}
}

fn preset_choice(signal: &str, on_change: impl Fn(Preset) -> Option<String>) -> Markup {
	html! {
		fieldset class="flex flex-wrap gap-4" {
			legend class="text-sm font-medium" { "Preset" }
			@for preset in Preset::ALL {
				label class="flex items-center gap-2" {
					input type="radio" name="preset" value=(preset.slug()) "data-bind"=(signal) "data-on:change"=[on_change(preset)];
					(mark(preset, LogoSize::Sm))
					(preset.slug())
				}
			}
		}
		p class="cn-help" { "Only picks the icon and fills in variable names." }
	}
}

fn source_select(signal: &str, label: &str) -> Markup {
	html! {
		div class="ui-bare" {
			(SelectField::new(Label(label), signal)
				.option("literal", "literal")
				.option("secret", "secret")
				.attr("data-bind", signal))
		}
	}
}

/// A monospace field bound to `signal`, named for screen readers: its row says what it is.
fn key_input<'a>(label: &'a str, signal: &'a str) -> Input<'a> {
	Input::new(Label(label), signal)
		.autocomplete("off")
		.class("font-mono")
		.attr("spellcheck", "false")
		.attr("data-bind", signal)
}

/// A value's field: hidden while it is a literal, shown while it is a reference.
fn value_input<'a>(
	signal: &'a str,
	source: &str,
	label: &'a str,
	id: &'a str,
) -> PasswordField<'a> {
	PasswordField::new(Label(label), signal)
		.id(id)
		.new_password()
		.class("font-mono")
		.attr("spellcheck", "false")
		.attr("data-bind", signal)
		.attr(
			"data-attr:type",
			format_args!("${source} === 'secret' ? 'text' : 'password'"),
		)
}

// A maud template reads best as one piece: the form, field by field.
#[allow(clippy::too_many_lines)]
async fn new_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, slug)): EnvPath,
) -> Result<Markup, Response> {
	let allowed = (Action::Create, Resource::ExternalResource);
	let at = InEnv::load(&s, &ctx, project, &slug, allowed).await?;
	let base = at.url(ctx.team.id);
	let first = Preset::Postgres.keys();
	let mut signals = Map::new();
	for (key, value) in [
		("_error", json!("")),
		("ex_name", json!("")),
		("ex_preset", json!("postgres")),
		("ex_detail", json!("")),
		("ex_rows", json!(first.len())),
	] {
		signals.insert(key.to_owned(), value);
	}
	for i in 0..ROWS {
		signals.insert(format!("ex_key{i}"), json!(first.get(i).unwrap_or(&"")));
		signals.insert(format!("ex_src{i}"), json!("literal"));
		signals.insert(format!("ex_val{i}"), json!(""));
	}
	// Picking a preset fills in its names; values typed already stay where they are.
	let fill = |preset: Preset| {
		let keys = preset.keys();
		(!keys.is_empty()).then(|| {
			let mut set = String::new();
			for (i, key) in keys.iter().enumerate() {
				let _ = write!(set, "$ex_key{i} = {}; ", js_string(key));
			}
			format!("{set}$ex_rows = {}", keys.len())
		})
	};
	let post = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{base}/external/new"))
	);
	let row = |i: usize| {
		let n = i + 1;
		let (key, source, value) = (
			format!("ex_key{i}"),
			format!("ex_src{i}"),
			format!("ex_val{i}"),
		);
		html! {
			div class="ui-ext-row" data-show=(format!("$ex_rows > {i}")) style=[(i >= first.len()).then_some("display: none")] {
				div class="ui-bare" { (key_input(&format!("Name of variable {n}"), &key)) }
				(source_select(&source, &format!("Source of variable {n}")))
				div class="ui-bare" {
					(value_input(&value, &source, &format!("Value of variable {n}"), &format!("ex-val-{i}")))
				}
			}
		}
	};
	let form = html! {
		form class="flex flex-col gap-4" method="post" "data-on:submit"=(post) {
			(Input::new(Label("Name"), "ex_name")
				.required()
				.autocomplete("off")
				.placeholder("billing-db")
				.help(html! { "Used in references: " code { "${{ext.<name>.<KEY>}}" } })
				.attr("maxlength", 60)
				.attr("data-bind", "ex_name"))
			(Input::new(Label("Host"), "ex_detail")
				.autocomplete("off")
				.placeholder("db.example.com")
				.help("Optional, shown beside the name. Never a credential.")
				.attr("maxlength", 255)
				.attr("data-bind", "ex_detail"))
			(preset_choice("ex_preset", fill))
			fieldset class="flex flex-col gap-2" {
				legend class="text-sm font-medium" { "Variables" }
				@for i in 0..ROWS { (row(i)) }
				(Button::new("Add variable")
					.variant(Variant::Ghost)
					.icon(glyph("plus"))
					.attr("data-on:click", "$ex_rows++")
					.attr("data-show", format_args!("$ex_rows < {ROWS}")))
			}
			p class="cn-help" {
				"Literal values are encrypted and never shown again. A secret row stores only a reference such as "
				code { "${{secret.<provider>.<ref>}}" } ". Rows without a name are left out."
			}
			(form_error())
			div class="flex justify-end gap-2" {
				(Button::link("Cancel", &base))
				(Button::new("Create")
					.variant(Variant::Primary)
					.submit()
					.flag("data-indicator:_busy")
					.attr("data-attr:disabled", "$_busy"))
			}
		}
	};
	let body = html! {
		div class="ui-later-sheet" data-signals=(Value::Object(signals).to_string()) {
			(Card::new()
				.title("New external resource")
				.description("A service that runs outside podkit. Applications of this environment refer to its variables by its name.")
				.body(form))
		}
	};
	Ok(at.page(
		&ctx,
		"New external resource",
		"New external resource",
		&body,
	))
}

fn text(sent: &Value, key: &str) -> String {
	sent[key].as_str().unwrap_or_default().to_owned()
}

fn preset_of(sent: &Value) -> Result<Preset, ServerError> {
	serde_json::from_value(sent["ex_preset"].clone())
		.map_err(|_| ServerError::Validation("Pick a preset.".to_owned()))
}

fn source_of(sent: &Value, key: &str) -> VarSource {
	if sent[key] == "secret" {
		VarSource::Secret
	} else {
		VarSource::Literal
	}
}

async fn create(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, slug)): EnvPath,
	ReadSignals(sent): ReadSignals<Value>,
) -> Response {
	let allowed = (Action::Create, Resource::ExternalResource);
	let at = match InEnv::load(&s, &ctx, project, &slug, allowed).await {
		Ok(at) => at,
		Err(refused) => return refused,
	};
	let result = async {
		let rows = sent["ex_rows"]
			.as_u64()
			.and_then(|n| usize::try_from(n).ok())
			.unwrap_or_default()
			.min(ROWS);
		let variables = (0..rows)
			.map(|i| VarInput {
				key: text(&sent, &format!("ex_key{i}")),
				source: source_of(&sent, &format!("ex_src{i}")),
				value: text(&sent, &format!("ex_val{i}")),
			})
			.filter(|v| !v.key.trim().is_empty())
			.collect();
		let new = NewExternal {
			environment_id: Some(at.env.id),
			name: text(&sent, "ex_name"),
			preset: preset_of(&sent)?,
			detail: text(&sent, "ex_detail"),
			variables,
		};
		external::create(&s, ctx.user.id, ctx.team.id, project, new).await
	}
	.await;
	match result {
		Ok(made) => sse::toast("External resource created")
			.and(sse::redirect(&url(ctx.team.id, project, made.resource.id)))
			.into_response(),
		Err(e) => error::action(&e),
	}
}

async fn load(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	id: ExternalResourceId,
) -> Result<(Project, Detail), Response> {
	let fail = |e: ServerError| error::page(ctx, &e);
	let project = projects::service::find(&s.db, ctx.user.id, ctx.team.id, project)
		.await
		.map_err(fail)?;
	let found = external::get(s, ctx.user.id, ctx.team.id, project.id, id)
		.await
		.map_err(fail)?;
	Ok((project, found))
}

fn variables_card(ctx: &TeamCtx, base: &str, detail: &Detail) -> Markup {
	let can = ctx.perms.can(Action::Update, Resource::ExternalResource);
	let rows: Vec<Vec<Markup>> = detail
		.summary
		.variables
		.iter()
		.map(|v| {
			let remove = format!(
				"if (confirm({})) @post({})",
				js_string(&format!("Remove {}?", v.key)),
				js_string(&format!("{base}/variables/{}/delete", v.key))
			);
			let replace = format!(
				"$ex_key = {}; $ex_src = {}; $ex_val = ''; document.getElementById('ex-value').focus()",
				js_string(&v.key),
				js_string(if v.source == VarSource::Secret {
					"secret"
				} else {
					"literal"
				}),
			);
			vec![
				html! { span class="ui-mono break-all" { (v.key) } },
				html! { @if v.source == VarSource::Secret { "secret" } @else { "literal" } },
				html! {
					@if let Some(reference) = &v.reference {
						span class="ui-mono break-all" { (reference) }
					} @else {
						"Set \u{b7} write-only"
					}
				},
				html! {
					@if can {
						div class="flex gap-1 justify-end" {
							(Button::new("Replace")
								.variant(Variant::Ghost)
								.size(Size::Small)
								.attr("data-on:click", replace)
								.trailing(html! { span class="sr-only" { " " (v.key) } }))
							(Button::new("Remove")
								.variant(Variant::Ghost)
								.size(Size::Small)
								.attr("data-on:click", remove)
								.trailing(html! { span class="sr-only" { " " (v.key) } }))
						}
					}
				},
			]
		})
		.collect();
	let post = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{base}/variables"))
	);
	let (suggest, suggestions) =
		secret_providers::suggestions(ctx.team.id, "ex-value", "ex_val", None);
	let body = html! {
		div class="flex flex-col gap-4" {
			@if rows.is_empty() {
				p class="ui-lede" { "No variables yet." }
			} @else {
				(table("external-vars", "Variables of this resource", &["Key", "Source", "Value", ""], &rows))
			}
			@if can {
				form class="flex flex-col gap-2" method="post" "data-on:submit"=(post) {
					div class="ui-ext-row" {
						div class="ui-bare" {
							(key_input("Variable name", "ex_key")
								.required()
								.placeholder("KEY")
								.attr("maxlength", 255))
						}
						(source_select("ex_src", "Source"))
						div class="ui-bare" {
							(value_input("ex_val", "ex_src", "Value", "ex-value")
								.attr("data-on:input__debounce.300ms", &suggest))
						}
						(Button::new("Add or replace").submit())
					}
					(suggestions)
				}
			}
			(form_error())
		}
	};
	Card::new()
		.title("Variables")
		.description("Literal values are never shown again: replace them. Applications get a change at their next deploy.")
		.body(body)
		.render()
}

fn used_by_card(ctx: &TeamCtx, project: &Project, detail: &Detail) -> Markup {
	let base = project_url(ctx.team.id, project.id);
	let rows: Vec<Vec<Markup>> = detail
		.used_by
		.iter()
		.map(|c| {
			let href = if c.kind == ResourceKind::Stack {
				format!("{base}/stacks/{}/env", c.id)
			} else {
				format!(
					"{}/env",
					app_url(ctx.team.id, project.id, ApplicationId(c.id))
				)
			};
			vec![
				html! { a class="ui-link" href=(href) { (c.name) } },
				html! {
					ul { @for r in &c.reads { li class="ui-mono break-all" { (r.key) " as " (r.name) } } }
				},
			]
		})
		.collect();
	let body = html! {
		@if rows.is_empty() {
			p class="ui-lede" { "Nothing refers to it." }
		} @else {
			(table("external-consumers", "What refers to this resource", &["Resource", "Gets"], &rows))
		}
	};
	Card::new()
		.title("Used by")
		.description(
			"Unwiring on the canvas removes the references and redeploys. The resource stays.",
		)
		.body(body)
		.render()
}

async fn page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, id)): OnePath,
) -> Result<Markup, Response> {
	let (project, detail) = load(&s, &ctx, project, id).await?;
	let resource = &detail.summary.resource;
	let base = url(ctx.team.id, project.id, resource.id);
	let can_update = ctx.perms.can(Action::Update, Resource::ExternalResource);
	let save = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{base}/settings"))
	);
	let delete = format!(
		"if (confirm({})) @post({})",
		js_string(&format!(
			"Delete {}? Its values are removed from podkit; the service itself is not touched.",
			resource.name
		)),
		js_string(&format!("{base}/delete"))
	);
	let signals = json!({
		"_error": "", "ex_preset": resource.preset.slug(), "ex_detail": resource.detail,
		"ex_key": "", "ex_src": "literal", "ex_val": "",
	});
	let body = html! {
		div class="flex flex-col gap-6" data-signals=(signals.to_string()) {
			(resource_head(
				&mark(resource.preset, LogoSize::Md),
				&html! { "External resource \u{b7} " (resource.preset.slug()) },
				&resource.name,
				&html! {},
				&html! {
					@if !resource.detail.is_empty() { span class="ui-head-ref" { (resource.detail) } }
					span { "Outside podkit, nothing probes it" }
				},
				None,
				&html! {},
			))
			(variables_card(&ctx, &base, &detail))
			(used_by_card(&ctx, &project, &detail))
			@if can_update {
				(Card::new()
					.title("Details")
					.description("The name cannot change: references are written with it.")
					.body(html! {
						form class="flex flex-col gap-4" method="post" "data-on:submit"=(save) {
							(Input::new(Label("Host"), "ex_detail")
								.autocomplete("off")
								.attr("maxlength", 255)
								.attr("data-bind", "ex_detail"))
							(preset_choice("ex_preset", |_| None))
							div class="flex justify-end" { (Button::new("Save").submit()) }
						}
					}))
			}
			@if ctx.perms.can(Action::Delete, Resource::ExternalResource) {
				div class="ui-danger-zone" {
					(Card::new().title("Danger zone").body(html! {
						div class="flex flex-wrap items-center justify-between gap-4" {
							p class="max-w-prose text-sm text-muted-foreground" {
								@if detail.used_by.is_empty() {
									"Nothing refers to it."
								} @else {
									"It cannot be deleted while something refers to it."
								}
							}
							(Button::new("Delete resource")
								.variant(Variant::DangerSolid)
								.icon(glyph("trash-2"))
								.disabled(!detail.used_by.is_empty())
								.attr("data-on:click", delete))
						}
					}))
				}
			}
		}
	};
	Ok(app_page(
		&ctx,
		&resource.name,
		&[
			("Projects", Some(format!("/teams/{}/projects", ctx.team.id))),
			(
				project.name.as_str(),
				Some(project_url(ctx.team.id, project.id)),
			),
			(resource.name.as_str(), None),
		],
		&body,
	))
}

/// Applies `change`, then opens the resource's page again so every part of it shows it.
async fn apply(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	id: ExternalResourceId,
	change: Result<Change, ServerError>,
) -> Response {
	let result =
		async { external::update(s, ctx.user.id, ctx.team.id, project, id, change?).await };
	match result.await {
		Ok(_) => sse::toast("Saved")
			.and(sse::redirect(&url(ctx.team.id, project, id)))
			.into_response(),
		Err(e) => error::action(&e),
	}
}

async fn save(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, id)): OnePath,
	ReadSignals(sent): ReadSignals<Value>,
) -> Response {
	let change = preset_of(&sent).map(|preset| Change {
		preset: Some(preset),
		detail: Some(text(&sent, "ex_detail")),
		..Change::default()
	});
	apply(&s, &ctx, project, id, change).await
}

async fn set_variable(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, id)): OnePath,
	ReadSignals(sent): ReadSignals<Value>,
) -> Response {
	let change = Change {
		set: vec![VarInput {
			key: text(&sent, "ex_key"),
			source: source_of(&sent, "ex_src"),
			value: text(&sent, "ex_val"),
		}],
		..Change::default()
	};
	apply(&s, &ctx, project, id, Ok(change)).await
}

async fn unset(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, id, key)): Path<(TeamId, ProjectId, ExternalResourceId, String)>,
) -> Response {
	let change = Change {
		unset: vec![key],
		..Change::default()
	};
	apply(&s, &ctx, project, id, Ok(change)).await
}

async fn remove(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, id)): OnePath,
) -> Response {
	match external::remove(&s, ctx.user.id, ctx.team.id, project, id).await {
		Ok(_) => sse::redirect(&project_url(ctx.team.id, project)).into_response(),
		Err(e) => error::action(&e),
	}
}
