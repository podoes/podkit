//! The set-up of one catalog model: model, server, recipe with its fit, overrides. The
//! same content is a stepped modal dialog on the catalog (`?dialog=1`, answered as a
//! Datastar patch that also opens it) and a plain page at the card's link, so it works
//! without script and a set-up can be linked to.
//!
//! The last step posts to `downloads/recipe` (see `flow`), which starts the download and
//! moves on to its progress page and then the start form.

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use chadcn::{Attributes, Id, Label};
use chadcn_components::button::{Button, IconButton, Variant};
use chadcn_components::choice::{RadioCard, RadioCards};
use chadcn_components::field::{Input, InputKind, SelectField};
use chadcn_components::icon as chad;
use maud::{Markup, Render, html};
use proto::Hardware;

use super::catalog::{CatalogQuery, View, tier_label, with_query};
use super::{
	catalog_url, crumbs, family_logo, fit_badge, flow_steps, human_bytes, models_url, params_text,
};
use crate::components::{Current, LogoSize, glyph, stepper};
use crate::extract::TeamCtx;
use crate::layout::{app_page, form_error};
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::catalog::service::{self as catalog_service, TeamServer};
use podkit_core::catalog::{self, Fit, Model, Recipe, suggest};
use podkit_core::error::ServerError;
use podkit_core::ids::TeamId;
use podkit_core::models::engines;
use podkit_core::projects;
use podkit_core::projects::service::ProjectSummary;
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new().route("/teams/{team_id}/models/catalog/{catalog_id}", get(page))
}

/// Everything one render needs.
struct Setup<'a> {
	ctx: &'a TeamCtx,
	model: &'a Model,
	servers: &'a [TeamServer],
	view: &'a View,
	projects: &'a [ProjectSummary],
	rated: Vec<(Recipe, Option<Fit>)>,
	can_download: bool,
	/// Dialog: one step shows at a time. Page: all of them, in order.
	stepped: bool,
	/// The 1-based step the dialog opens on.
	start: u8,
}

fn hardware_line(hw: Option<&Hardware>) -> String {
	let Some(hw) = hw else {
		return "This server hasn't reported its hardware yet, so fit can't be rated.".to_owned();
	};
	let gpu = hw.gpus.first().map_or_else(
		|| "no GPU".to_owned(),
		|g| format!("{} with {}", g.name, human_bytes(g.vram_mb * 1_000_000)),
	);
	format!(
		"{gpu} · {} RAM · {} CPU threads",
		human_bytes(hw.memory.total_mb * 1_000_000),
		hw.cpu.threads
	)
}

/// What to download and how it runs; the fit beside it, the reasons under it.
fn recipes(rated: &[(Recipe, Option<Fit>)], stepped: bool) -> Markup {
	let texts: Vec<(String, String)> = rated
		.iter()
		.map(|(recipe, fit)| {
			let engine = fit.as_ref().and_then(|f| f.engine).unwrap_or(recipe.engine);
			(
				format!("{} · {}", recipe.quant, engines::spec(engine).label),
				format!(
					"Download {} · needs about {}{}",
					human_bytes(recipe.total_bytes),
					human_bytes(recipe.est_ram_mb.max(recipe.est_vram_mb) * (1 << 20)),
					if recipe.verified {
						" · verified on podkit"
					} else {
						""
					}
				),
			)
		})
		.collect();
	let mut cards = RadioCards::new(Label("Recipe"), "recipe")
		.hide_label()
		.stacked()
		.flag("data-bind:recipe");
	for (i, ((recipe, fit), (title, size))) in rated.iter().zip(&texts).enumerate() {
		let mut card = RadioCard::new(&recipe.id, title, size)
			.autofocus(i == 0 && stepped)
			.details(html! {
				@if let Some(fit) = fit { span { (fit.explanation) } }
				@if let Some(note) = &recipe.note { span { (note) } }
			});
		if let Some(fit) = fit {
			card = card.tag(fit_badge(fit));
		}
		cards = cards.item(card);
	}
	cards.render()
}

impl Setup<'_> {
	fn base(&self) -> String {
		format!("{}/{}", catalog_url(self.ctx.team.id), self.model.id)
	}

	/// The query that makes the server pickers and links remember project and environment.
	fn target_pairs(&self) -> Vec<String> {
		self.view.target.pairs()
	}

	fn panel(&self, n: u8, title: &str, body: &Markup, nav: &Markup) -> Markup {
		let id = format!("setup-step-{n}");
		let heading = format!("{id}-title");
		html! {
			section id=(id) class="flex flex-col gap-4 outline-hidden" tabindex="-1" aria-labelledby=(heading)
				"data-show"=[self.stepped.then(|| format!("$step == {n}"))]
				style=[(self.stepped && n != self.start).then_some("display: none")] {
				@let title_inner = html! {
					@if self.stepped { span class="text-muted-foreground" { (n) " of 4 · " } }
					(title)
				};
				// The dialog has its own h2, so its steps are h3; on the page they follow the h1.
				@if self.stepped {
					h3 id=(heading) class="text-base font-semibold" { (title_inner) }
				} @else {
					h2 id=(heading) class="text-base font-semibold" { (title_inner) }
				}
				(body)
				@if self.stepped { div class="flex flex-wrap justify-between gap-2" { (nav) } }
			}
		}
	}

	fn go(to: u8) -> String {
		format!(
			"$step = {to}; setTimeout(() => document.getElementById('setup-step-{to}')?.focus(), 0)"
		)
	}

	fn next(&self, from: u8) -> Markup {
		let go = Self::go(from + 1);
		let mut next = Button::new("Next")
			.variant(Variant::Primary)
			.trailing(glyph("arrow-right").render())
			.attr("data-on:click", &go);
		if from == self.start {
			next = next.flag("autofocus");
		}
		next.render()
	}

	fn back(from: u8) -> Markup {
		Button::new("Back")
			.variant(Variant::Ghost)
			.icon(glyph("arrow-left"))
			.attr("data-on:click", Self::go(from - 1))
			.render()
	}

	/// The servers to choose from, with the one the recipes are rated against.
	fn server_select(&self) -> Markup {
		let options: Vec<(String, &str)> = self
			.servers
			.iter()
			.map(|s| (s.id.0.to_string(), s.name.as_str()))
			.collect();
		let chosen = self.view.server.map(|id| id.0.to_string());
		let mut select = options.iter().fold(
			SelectField::new(Label("Server"), "server"),
			|select, (value, name)| select.option(value, name),
		);
		if let Some(chosen) = &chosen {
			select = select.selected(chosen);
		}
		if self.stepped {
			let prefix = with_query(&self.base(), &{
				let mut parts = vec!["dialog=1".to_owned(), "step=3".to_owned()];
				parts.extend(self.target_pairs());
				parts
			});
			let joiner = if prefix.contains('?') {
				"&server="
			} else {
				"?server="
			};
			let change = format!(
				"@get({} + el.value)",
				js_string(&format!("{prefix}{joiner}"))
			);
			select
				.id("setup-server")
				.flag("data-bind:server")
				.attr("data-on:change", &change)
				.render()
		} else {
			select
				.attr("data-on:change", "el.form.requestSubmit()")
				.render()
		}
	}

	fn step_model(&self) -> Markup {
		let m = self.model;
		self.panel(
			1,
			"Model",
			&html! {
				div class="flex items-center gap-4" {
					(family_logo(&m.family, LogoSize::Lg))
					div class="flex min-w-0 flex-col gap-1" {
						p class="text-base font-semibold" { (m.name) }
						p class="text-sm text-muted-foreground" {
							(m.family) " · " (params_text(m.params_b, m.active_params_b)) " · " (m.license) " · " (tier_label(m.tier))
						}
					}
				}
				p class="mt-3 text-sm text-muted-foreground" {
					"The next steps pick the server it runs on and how it is quantized, then download the weights and start it."
				}
			},
			&html! { span {} (self.next(1)) },
		)
	}

	fn server_picker(&self) -> Markup {
		let hw = self.view.hardware(self.servers);
		html! {
			@if self.servers.is_empty() {
				p class="text-sm text-muted-foreground" { "This team has no server yet." }
			} @else if self.stepped {
				(self.server_select())
				p class="text-sm text-muted-foreground" { (hardware_line(hw)) }
			} @else {
				form method="get" action=(self.base()) class="flex flex-col gap-3" {
					@for pair in self.target_pairs() {
						@if let Some((k, v)) = pair.split_once('=') { input type="hidden" name=(k) value=(v); }
					}
					(self.server_select())
					noscript { (Button::new("Rate against this server").submit()) }
				}
				p class="text-sm text-muted-foreground" { (hardware_line(hw)) }
			}
		}
	}

	fn step_server(&self) -> Markup {
		self.panel(
			2,
			"Server",
			&self.server_picker(),
			&html! { (Self::back(2)) (self.next(2)) },
		)
	}

	fn step_recipe(&self) -> Markup {
		self.panel(
			3,
			"Recipe",
			&html! {
				p class="text-sm text-muted-foreground" { "What to download and how to run it, best fit first." }
				(recipes(&self.rated, self.stepped))
			},
			&html! { (Self::back(3)) (self.next(3)) },
		)
	}

	fn step_overrides(&self) -> Markup {
		let projects: Vec<(String, &str)> = self
			.projects
			.iter()
			.map(|p| (p.project.id.0.to_string(), p.project.name.as_str()))
			.collect();
		let project = projects
			.iter()
			.fold(
				SelectField::new(Label("Project"), "project")
					.id("setup-project")
					.required(),
				|select, (value, name)| select.option(value, name),
			)
			.flag("data-bind:project");
		self.panel(
			4,
			"Overrides",
			&html! {
				p class="text-sm text-muted-foreground" { "Optional. The defaults are fine for most models." }
				div class="flex flex-col gap-4" {
					(project)
					(Input::new(Label("Name"), "name")
						.id("setup-name")
						.required()
						.attr("maxlength", 60)
						.flag("data-bind:name"))
					(Input::new(Label("Name clients send as `model` (optional)"), "served")
						.id("setup-served")
						.placeholder("defaults to the slug")
						.attr("maxlength", 100)
						.flag("data-bind:served"))
					(Input::new(Label("Context size (tokens)"), "ctx")
						.id("setup-ctx")
						.kind(InputKind::Number)
						.attr("min", 256)
						.attr("max", 1_048_576)
						.flag("data-bind:ctx"))
				}
				(form_error())
			},
			&html! {
				(Self::back(4))
				@if self.can_download {
					(Self::download_button())
				}
			},
		)
	}

	fn download_button() -> Markup {
		Button::new("Download")
			.variant(Variant::Primary)
			.submit()
			.icon(glyph("download"))
			.flag("data-indicator:_busy")
			.attr("data-attr:disabled", "$_busy || !$server")
			.render()
	}

	fn signals(&self) -> String {
		let first = self
			.rated
			.first()
			.map(|(r, _)| r.id.clone())
			.unwrap_or_default();
		let project = self.view.target.project_id().map(|p| p.to_string());
		let project = project
			.filter(|p| {
				self.projects
					.iter()
					.any(|s| s.project.id.0.to_string() == *p)
			})
			.or_else(|| self.projects.first().map(|p| p.project.id.to_string()))
			.unwrap_or_default();
		format!(
			"{{step: {}, catalog: {}, recipe: {}, server: {}, project: {}, environment: {}, name: {}, served: '', ctx: '8192', _error: ''}}",
			self.start,
			js_string(&self.model.id),
			js_string(&first),
			js_string(&self.view.server.map_or(String::new(), |s| s.to_string())),
			js_string(&project),
			js_string(
				&self
					.view
					.target
					.environment_id()
					.map_or(String::new(), |e| e.to_string())
			),
			js_string(&self.model.name),
		)
	}

	fn download_post(&self) -> String {
		format!(
			"evt.preventDefault(); @post({})",
			js_string(&format!(
				"{}/downloads/recipe",
				models_url(self.ctx.team.id)
			))
		)
	}

	/// The page's download form: recipe and overrides, then the buttons. (The server step
	/// is a GET form of its own above it, so the two never nest.)
	fn form(&self) -> Markup {
		let catalog = with_query(&catalog_url(self.ctx.team.id), &self.view.carry());
		html! {
			form class="flex flex-col gap-8" method="post" "data-on:submit"=(self.download_post()) {
				(self.step_recipe())
				(self.step_overrides())
				div class="flex flex-wrap gap-3" {
					@if self.can_download { (Self::download_button()) }
					(Button::link("Back to the catalog", &catalog))
				}
			}
		}
	}

	/// The dialog's content: heading, stepper, and the four steps in one form.
	fn dialog_content(&self) -> Markup {
		html! {
			div id="setup-body" class="ui-dlg-panel" "data-signals"=(self.signals()) {
				div class="cn-dialog-head" {
					div {
						h2 id="setup-title" class="cn-dialog-title" { "Set up " (self.model.name) }
						p class="cn-dialog-text" { "Download the weights to a server, then start the engine." }
					}
					(IconButton::new(Label("Close"), chad::X)
						.variant(Variant::Ghost)
						.closes(Id::new("setup-dialog")))
				}
				div class="cn-dialog-body" {
					(stepper("Set-up steps", &flow_steps(), &Current::Signal("step")))
					div class="ui-setup-panels" {
						form class="flex flex-col gap-6" method="post" "data-on:submit"=(self.download_post()) {
							(self.step_model())
							(self.step_server())
							(self.step_recipe())
							(self.step_overrides())
						}
					}
				}
			}
		}
	}

	fn page_content(&self) -> Markup {
		let m = self.model;
		html! {
			div class="ui-page-body" "data-signals"=(self.signals()) {
				header class="ui-page-head" {
					div class="ui-head-id" {
						(family_logo(&m.family, LogoSize::Lg))
						div class="ui-page-title" {
							p class="ui-eyebrow" { "Catalog" }
							h1 { (m.name) }
							p class="ui-lede" {
								(m.family) " · " (params_text(m.params_b, m.active_params_b)) " · " (m.license) " · " (tier_label(m.tier))
							}
						}
					}
				}
				(self.step_server())
				(self.form())
			}
		}
	}
}

/// Loads what both renders need and builds the `Setup`.
struct Loaded {
	servers: Vec<TeamServer>,
	projects: Vec<ProjectSummary>,
}

async fn page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, catalog_id)): Path<(TeamId, String)>,
	Query(q): Query<CatalogQuery>,
) -> Response {
	let dialog = q.dialog.as_deref() == Some("1");
	let fail = |e: &ServerError| {
		if dialog {
			error::action(e)
		} else {
			error::page(&ctx, e)
		}
	};
	let Some(model) = catalog::model(&catalog_id) else {
		return fail(&ServerError::ModelNotFound);
	};
	let loaded = async {
		Ok::<_, ServerError>(Loaded {
			servers: catalog_service::team_servers(&s, ctx.user.id, ctx.team.id).await?,
			projects: projects::service::list(&s.db, ctx.user.id, ctx.team.id).await?,
		})
	}
	.await;
	let Loaded { servers, projects } = match loaded {
		Ok(l) => l,
		Err(e) => return fail(&e),
	};
	let view = View::from_query(&q, &servers);
	let rated: Vec<(Recipe, Option<Fit>)> = match view.hardware(&servers) {
		Some(hw) => suggest(hw, model)
			.into_iter()
			.map(|(r, f)| (r, Some(f)))
			.collect(),
		None => model.recipes.iter().cloned().map(|r| (r, None)).collect(),
	};
	let setup = Setup {
		ctx: &ctx,
		model,
		servers: &servers,
		view: &view,
		projects: &projects,
		rated,
		can_download: ctx.perms.can(Action::Create, Resource::ModelFile)
			&& ctx.perms.can(Action::Create, Resource::Model),
		stepped: dialog,
		start: q
			.step
			.as_deref()
			.and_then(|s| s.parse::<u8>().ok())
			.filter(|n| (1..=4).contains(n))
			.unwrap_or(1),
	};
	if dialog {
		return sse::patch(&setup.dialog_content())
			.and(sse::script(
				"const d = document.getElementById('setup-dialog'); if (!d.open) d.showModal(); \
				document.querySelector('#setup-body [autofocus]')?.focus()",
			))
			.into_response();
	}
	let back = view.url(ctx.team.id, |_| {});
	let body = setup.page_content();
	app_page(
		&ctx,
		&model.name,
		&crumbs(
			&ctx,
			vec![("Catalog", Some(back)), (model.name.as_str(), None)],
		),
		&body,
	)
	.into_response()
}
