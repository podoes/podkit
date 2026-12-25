//! The Compose tab: the file as stored, editable by those who may update the stack. A save
//! is checked against the stack's variables first (`stacks::service::update`), so a file
//! that could not deploy is refused with every offending key and nothing is stored.

use crate::act;
use crate::error::Fail;
use crate::sse::Events;
use axum::extract::{Path, State};
use axum::response::Response;
use chadcn::{Attributes, Label};
use chadcn_components::button::{Button, Variant};
use chadcn_components::card::Card;
use chadcn_components::field::TextArea;
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::json;

use super::frame::{self, Loaded, Tab};
use super::issues::{issues_of, placeholder, problems};
use crate::extract::TeamCtx;
use crate::layout::form_error;
use crate::sse;
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::ids::{ProjectId, StackId, TeamId};
use podkit_core::stacks::service::{self, UpdateInput};
use podkit_core::state::AppState;

fn saved_panel() -> Markup {
	html! {
		div id="compose-result" role="status" class="rounded-[length:var(--r-md)] border border-border p-4 text-sm" data-state="saved" {
			"Saved. Deploy the stack to apply the change."
		}
	}
}

pub(super) async fn page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, id)): Path<(TeamId, ProjectId, StackId)>,
) -> Result<Markup, Response> {
	let l = frame::load(&s, &ctx, project, id).await?;
	Ok(frame::page(&ctx, &l, Tab::Compose, &content(&ctx, &l)))
}

fn content(ctx: &TeamCtx, l: &Loaded) -> Markup {
	let can_update = ctx.perms.can(Action::Update, Resource::Stack);
	let yaml = &l.stack().compose_yaml;
	let post = act::submit(&format!("{}/compose", l.base(ctx.team.id)));
	let signals = json!({ "compose": yaml, "_error": "" });
	let area = TextArea::new(Label("docker-compose.yml"), "compose")
		.class("min-h-96 font-mono text-sm")
		.attr("spellcheck", "false")
		.attr("wrap", "off");
	let area = if can_update {
		area.attr("autocomplete", "off").flag("data-bind:compose")
	} else {
		area.value(yaml).flag("readonly")
	};
	let form = html! {
		form class="flex flex-col gap-4" method="post" "data-on:submit"=(post) {
			div class="ui-bare" { (area) }
			(placeholder("compose-result"))
			(form_error())
			@if can_update {
				div {
					(Button::new("Save compose file")
						.variant(Variant::Primary)
						.submit()
						.flag("data-indicator:_busy")
						.attr("data-attr:disabled", "$_busy"))
				}
			}
		}
	};
	html! {
		div class="flex flex-col gap-6" data-signals=(signals.to_string()) {
			(Card::new()
				.title("Compose file")
				.description(if can_update {
					"Edit and save. podkit checks the whole file first and refuses a change it could not deploy."
				} else {
					"The file this stack runs."
				})
				.body(form))
			@if !l.detail.warnings.is_empty() {
				(Card::new()
					.title("Notes")
					.description("podkit ignores or adjusts these settings when it deploys.")
					.body(html! {
						ul class="flex list-disc flex-col gap-1 pl-5 text-sm text-muted-foreground" {
							@for w in &l.detail.warnings {
								li {
									@if let Some(svc) = &w.service { span class="font-mono text-xs" { (svc) } " " }
									code class="font-mono text-xs" { (w.path) } ": " (w.message)
								}
							}
						}
					}))
			}
		}
	}
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(super) struct Signals {
	compose: String,
}

pub(super) async fn save(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, id)): Path<(TeamId, ProjectId, StackId)>,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Result<Events, Fail> {
	let input = UpdateInput {
		compose_yaml: Some(sig.compose),
		..UpdateInput::default()
	};
	let panel = match service::update(&s, ctx.user.id, ctx.team.id, project, id, input).await {
		Ok(_) => saved_panel(),
		Err(e) => match issues_of(&e) {
			Some((headline, rows)) => problems("compose-result", &headline, &rows),
			None => return Err(e.into()),
		},
	};
	Ok(sse::patch(&panel).and(sse::error("")))
}
