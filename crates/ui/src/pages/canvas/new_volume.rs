//! "New volume" on the canvas: a data volume on a server, or a text file mounted read only.

use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::{Value, json};

use super::failure;
use crate::components::{
	INPUT, LABEL, SELECT, Size, TEXTAREA, Variant, button_class, dialog, dialog_cancel,
};
use crate::extract::TeamCtx;
use crate::layout::form_error;
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::environments::Environment;
use podkit_core::error::ServerError;
use podkit_core::ids::{EnvironmentId, ProjectId, ServerId, TeamId};
use podkit_core::servers::{self, Server, ServerStatus};
use podkit_core::state::AppState;
use podkit_core::volumes::VolumeKind;
use podkit_core::volumes::service::{self as volumes, NewStandalone};

pub const ID: &str = "cv-new-volume";

/// The signals of the dialog, to declare on the page.
pub fn signals(environment: Option<&Environment>) -> Value {
	json!({
		"vol_name": "", "vol_kind": "data", "vol_server": "", "vol_content": "",
		"vol_env": environment.map_or_else(String::new, |e| e.id.to_string()),
	})
}

/// The servers a new data volume can go to.
pub async fn placeable(s: &AppState, ctx: &TeamCtx) -> Result<Vec<Server>, ServerError> {
	Ok(servers::list_placeable(&s.db, ctx.team.id)
		.await?
		.into_iter()
		.filter(|x| x.status == ServerStatus::Active)
		.collect())
}

/// `post` is the action of the form.
pub fn markup(environments: &[Environment], servers: &[Server], post: &str) -> Markup {
	let submit = format!("evt.preventDefault(); @post({})", js_string(post));
	dialog(
		ID,
		"New volume",
		Some("A volume stands on its own: drag an application onto it to mount it."),
		&html! {
			form id="cv-new-volume-form" class="flex flex-col gap-4" "data-on:submit"=(submit) {
				label class=(LABEL) {
					"Name"
					input class=(INPUT) type="text" required maxlength="60" autofocus autocomplete="off" spellcheck="false" "data-bind:vol_name";
				}
				label class=(LABEL) {
					"Kind"
					select class=(SELECT) "data-bind:vol_kind" {
						button { selectedcontent {} }
						option value="data" { "Data volume, on one server" }
						option value="file" { "File, mounted read only" }
					}
				}
				@if environments.len() > 1 {
					label class=(LABEL) {
						"Environment"
						select class=(SELECT) "data-bind:vol_env" {
							button { selectedcontent {} }
							@for e in environments { option value=(e.id.to_string()) { (e.name) } }
						}
					}
				}
				label class=(LABEL) "data-show"="$vol_kind === 'data'" {
					"Server"
					select class=(SELECT) "data-bind:vol_server" {
						button { selectedcontent {} }
						option value="" { "Choose a server" }
						@for server in servers { option value=(server.id.0) { (server.name) } }
					}
				}
				label class=(LABEL) "data-show"="$vol_kind === 'file'" {
					"Content"
					textarea class={ (TEXTAREA) " font-mono" } rows="8" spellcheck="false" "data-bind:vol_content" {}
					span class="ui-hint" { "Encrypted at rest, at most 256 KiB." }
				}
				(form_error())
			}
		},
		&html! {
			(dialog_cancel(&button_class(Variant::Outline, Size::Md), &html! { "Cancel" }))
			button type="submit" form="cv-new-volume-form" class=(button_class(Variant::Default, Size::Md))
				"data-indicator:_busy" "data-attr:disabled"="$_busy" { "Create volume" }
		},
	)
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
#[allow(
	clippy::struct_field_names,
	reason = "the names are the page's Datastar signals"
)]
pub struct Signals {
	vol_name: String,
	vol_kind: String,
	vol_env: String,
	vol_server: String,
	vol_content: String,
}

pub async fn create(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project)): Path<(TeamId, ProjectId)>,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	let file = sig.vol_kind == "file";
	let server = sig.vol_server.parse().ok().map(ServerId);
	if !file && server.is_none() {
		return error::action(&ServerError::Validation("Pick a server.".to_owned()));
	}
	let new = NewStandalone {
		environment_id: sig.vol_env.parse().ok().map(EnvironmentId),
		name: sig.vol_name,
		kind: if file {
			VolumeKind::File
		} else {
			VolumeKind::Data
		},
		server_id: server.filter(|_| !file),
		// A browser sends line ends as CRLF; a config file wants them as typed.
		content: file.then(|| sig.vol_content.replace("\r\n", "\n")),
	};
	match volumes::create_volume(&s, ctx.user.id, ctx.team.id, project, new).await {
		// The staged list survives the reload, and a first volume needs the map drawn.
		Ok(_) => sse::toast("Volume created")
			.and(sse::script("location.reload()"))
			.into_response(),
		Err(e @ ServerError::ProjectNotFound) => failure(&ctx, &e),
		Err(e) => error::action(&e),
	}
}
