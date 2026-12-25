//! The Advanced tab: remove the stack. The containers and the stack's network go; its
//! volumes (the data) stay unless the box is ticked. The name has to be typed.

use crate::act;
use crate::error::Fail;
use crate::pages::project_url;
use crate::sse::Events;
use axum::extract::{Path, State};
use axum::response::Response;
use chadcn::{Attributes, Label};
use chadcn_components::button::{Button, Variant};
use chadcn_components::card::Card;
use chadcn_components::choice::Checkbox;
use chadcn_components::field::Input;
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::json;

use super::frame::{self, Tab};
use crate::error;
use crate::extract::TeamCtx;
use crate::layout::form_error;
use crate::sse;
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::error::ServerError;
use podkit_core::ids::{ProjectId, StackId, TeamId};
use podkit_core::stacks::service;
use podkit_core::state::AppState;

pub(super) async fn page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, id)): Path<(TeamId, ProjectId, StackId)>,
) -> Result<Markup, Response> {
	if !ctx.perms.can(Action::Delete, Resource::Stack) {
		return Err(error::page(&ctx, &ServerError::Forbidden));
	}
	let l = frame::load(&s, &ctx, project, id).await?;
	let stack = l.stack();
	let post = act::submit(&format!("{}/remove", l.base(ctx.team.id)));
	let signals = json!({ "confirm": "", "purge": false, "_error": "" });
	let confirm = format!("Type {} to confirm", stack.name);
	let form = html! {
		form class="flex max-w-xl flex-col gap-4" method="post" "data-on:submit"=(post) {
			(Checkbox::new(Label("Also delete its volumes"), "purge")
				.help("The data the services keep (databases, uploads) is deleted for good. Without this the volumes stay on the server.")
				.flag("data-bind:purge"))
			(Input::new(Label(&confirm), "confirm")
				.required()
				.autocomplete("off")
				.attr("spellcheck", "false")
				.flag("data-bind:confirm"))
			(form_error())
			div {
				(Button::new("Remove stack")
					.variant(Variant::Danger)
					.submit()
					.flag("data-indicator:_busy")
					.attr("data-attr:disabled", act::busy_or("_busy", &act::differs("confirm", &stack.name))))
			}
		}
	};
	let content = html! {
		div class="flex flex-col gap-6" data-signals=(signals.to_string()) {
			(Card::new()
				.title("Remove this stack")
				.description("Stops and removes every container and the stack's private network.")
				.body(form))
		}
	};
	Ok(frame::page(&ctx, &l, Tab::Advanced, &content))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(super) struct Signals {
	confirm: String,
	purge: bool,
}

pub(super) async fn remove(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, id)): Path<(TeamId, ProjectId, StackId)>,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Result<Events, Fail> {
	// Typing the name is part of the action, so a forged request has to do it too.
	let stack = service::find(&s.db, ctx.user.id, ctx.team.id, project, id).await?;
	if sig.confirm != stack.name {
		return Err(ServerError::Validation(
			"Type the stack's name exactly to confirm.".to_owned(),
		)
		.into());
	}
	service::remove(&s, ctx.user.id, ctx.team.id, project, id, sig.purge, None).await?;
	Ok(sse::redirect(&format!(
		"{}?environment={}",
		project_url(ctx.team.id, project),
		stack.environment_id.0
	)))
}
