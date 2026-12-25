//! The Environment tab: the stack's variables, write-only. The page lists their names; a
//! value goes in through the form and never comes back out. A variable the compose file
//! uses and the stack lacks is called out with a button that fills in its name.

use crate::act;
use crate::error::Fail;
use crate::sse::Events;
use axum::extract::{Path, State};
use axum::response::Response;
use chadcn::{Attributes, Label};
use chadcn_components::button::{Button, IconButton, Size, Variant};
use chadcn_components::card::Card;
use chadcn_components::field::{Input, PasswordField};
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::json;

use super::frame::{self, Tab};
use crate::components::{glyph, icon};
use crate::extract::TeamCtx;
use crate::layout::form_error;
use crate::sse;
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::ids::{ProjectId, StackId, TeamId};
use podkit_core::stacks::service::{self, UpdateInput};
use podkit_core::state::AppState;

pub(super) async fn page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, id)): Path<(TeamId, ProjectId, StackId)>,
) -> Result<Markup, Response> {
	let l = frame::load(&s, &ctx, project, id).await?;
	let can_update = ctx.perms.can(Action::Update, Resource::Stack);
	let base = l.base(ctx.team.id);
	let set = act::submit(&format!("{base}/env"));
	let unset = act::post(&format!("{base}/env/unset"));
	let signals = json!({ "envKey": "", "envValue": "", "unsetKey": "", "_error": "" });
	let mut keys = l.detail.env_keys.clone();
	keys.sort();
	let content = html! {
		div class="flex flex-col gap-6" data-signals=(signals.to_string()) {
			@if !l.detail.missing_vars.is_empty() && can_update {
				(Card::new()
					.title("Missing variables")
					.description("The compose file uses these and the stack does not set them.")
					.body(html! {
						ul class="flex flex-wrap gap-2" {
							@for name in &l.detail.missing_vars {
								li {
									(Button::new(name)
										.size(Size::Small)
										.class("font-mono")
										.trailing(icon("plus"))
										.attr("data-on:click", act::set("envKey", name).focus("env-value")))
								}
							}
						}
					}))
			}
			(Card::new()
				.title("Variables")
				.description("Values are encrypted and never shown again. Set a name again to replace its value. Changes apply on the next deploy.")
				.body(html! {
					@if keys.is_empty() {
						p class="text-sm text-muted-foreground" { "No variables set." }
					} @else {
						ul class="flex flex-col" aria-label="Variables" {
							@for key in &keys {
								li class="grid grid-cols-[minmax(0,1fr)_minmax(0,1fr)_auto] items-center gap-3 border-b border-border py-2 last:border-b-0" data-env-key=(key) {
									span class="min-w-0 truncate font-mono text-sm" { (key) }
									span class="text-sm text-muted-foreground" aria-label="value hidden" { "value hidden" }
									@if can_update {
										(IconButton::new(Label(&format!("Remove {key}")), glyph("trash-2"))
											.variant(Variant::Ghost)
											.size(Size::Small)
											.attr("data-on:click", act::set("unsetKey", key).then(&unset)))
									}
								}
							}
						}
					}
				}))
			@if can_update {
				(Card::new().title("Set a variable").body(html! {
					form class="flex flex-col gap-4" method="post" "data-on:submit"=(set) {
						div class="grid grid-cols-1 gap-4 sm:grid-cols-2" {
							(Input::new(Label("Name"), "envKey")
								.required()
								.autocomplete("off")
								.placeholder("DATABASE_URL")
								.class("font-mono")
								.attr("maxlength", 128)
								.attr("spellcheck", "false")
								.attr("data-bind", "envKey"))
							(PasswordField::new(Label("Value"), "envValue")
								.id("env-value")
								.new_password()
								.attr("data-bind", "envValue"))
						}
						(form_error())
						div {
							(Button::new("Save variable")
								.variant(Variant::Primary)
								.submit()
								.flag("data-indicator:_busy")
								.attr("data-attr:disabled", "$_busy"))
						}
					}
				}))
			}
		}
	};
	Ok(frame::page(&ctx, &l, Tab::Environment, &content))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(super) struct SetSignals {
	#[serde(rename = "envKey")]
	key: String,
	#[serde(rename = "envValue")]
	value: String,
}

pub(super) async fn set(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, id)): Path<(TeamId, ProjectId, StackId)>,
	ReadSignals(sig): ReadSignals<SetSignals>,
) -> Result<Events, Fail> {
	let key = sig.key.trim().to_owned();
	let input = UpdateInput {
		env_set: [(key, sig.value)].into_iter().collect(),
		..UpdateInput::default()
	};
	service::update(&s, ctx.user.id, ctx.team.id, project, id, input)
		.await
		// The value is not kept in the page after a refusal either.
		.map_err(|e| Fail::from(e).and(sse::signals(&json!({ "envValue": "" }))))?;
	Ok(sse::reload())
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(super) struct UnsetSignals {
	#[serde(rename = "unsetKey")]
	key: String,
}

pub(super) async fn unset(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, id)): Path<(TeamId, ProjectId, StackId)>,
	ReadSignals(sig): ReadSignals<UnsetSignals>,
) -> Result<Events, Fail> {
	let input = UpdateInput {
		env_unset: vec![sig.key],
		..UpdateInput::default()
	};
	service::update(&s, ctx.user.id, ctx.team.id, project, id, input)
		.await
		.map_err(Fail::signal("_action_error"))?;
	Ok(sse::reload())
}
