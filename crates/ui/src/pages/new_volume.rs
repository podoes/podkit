//! "New volume", the one dialog of the canvas and the environment page: a Podman volume on a
//! server, a text file mounted read only, a folder of a granted volume source, or memory.

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::json;

use crate::components::{
	INPUT, LABEL, SELECT, Size, TEXTAREA, Variant, button_class, dialog, dialog_cancel,
};
use crate::extract::TeamCtx;
use crate::layout::form_error;
use crate::pages::backups::volume_url;
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::environments::Environment;
use podkit_core::error::ServerError;
use podkit_core::ids::{EnvironmentId, ProjectId, ServerId, TeamId, VolumeSourceId};
use podkit_core::servers::{self, ServerStatus};
use podkit_core::state::AppState;
use podkit_core::volumes::VolumeKind;
use podkit_core::volumes::service::{self as volumes, NewStandalone};

pub const ID: &str = "new-volume-dialog";

pub fn router() -> Router<AppState> {
	Router::new().route(
		"/teams/{team_id}/projects/{project_id}/volumes/new",
		post(create),
	)
}

/// The dialog of `project`, with `selected` chosen among its `environments`. On the `canvas`
/// a new volume is drawn where the person is; elsewhere its page opens.
pub async fn markup(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	environments: &[Environment],
	selected: Option<EnvironmentId>,
	canvas: bool,
) -> Result<Markup, ServerError> {
	let team = ctx.team.id;
	let servers: Vec<_> = servers::list_placeable(&s.db, team)
		.await?
		.into_iter()
		.filter(|x| x.status == ServerStatus::Active)
		.collect();
	let offers = podkit_core::volume_sources::offers(&s.db, team).await?;
	let url = format!(
		"/teams/{team}/projects/{project}/volumes/new{}",
		if canvas { "?canvas=true" } else { "" }
	);
	let submit = format!("evt.preventDefault(); @post({})", js_string(&url));
	let signals = json!({
		"vol_name": "", "vol_kind": "data", "vol_server": "", "vol_content": "",
		"vol_source": "", "vol_subpath": "", "vol_size": "64",
		"vol_env": selected.map_or_else(String::new, |e| e.to_string()),
	});
	Ok(dialog(
		ID,
		"New volume",
		Some("A volume stands on its own: mount it on as many applications as need it."),
		&html! {
			form id="new-volume-form" class="flex flex-col gap-4" data-signals=(signals.to_string()) "data-on:submit"=(submit) {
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
						@if !offers.is_empty() { option value="source" { "Folder of a volume source" } }
						option value="tmpfs" { "tmpfs: memory, gone with the container" }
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
				label class=(LABEL) data-show="$vol_kind === 'data'" {
					"Server"
					select class=(SELECT) "data-bind:vol_server" {
						button { selectedcontent {} }
						option value="" { "Choose a server" }
						@for server in &servers { option value=(server.id.0) { (server.name) } }
					}
				}
				@if !offers.is_empty() {
					div class="flex flex-col gap-4" data-show="$vol_kind === 'source'" style="display: none" {
						label class=(LABEL) {
							"Source"
							select class=(SELECT) "data-bind:vol_source" {
								button { selectedcontent {} }
								option value="" { "Choose a source" }
								@for o in &offers {
									option value=(o.id.to_string()) {
										(o.name) " on " (o.server) @if o.read_only { ", read only" }
									}
								}
							}
						}
						label class=(LABEL) {
							"Subpath"
							input class={ (INPUT) " font-mono" } type="text" autocomplete="off" spellcheck="false" placeholder="uploads" "data-bind:vol_subpath";
						}
						p class="ui-hint" { "A folder inside the source, which you cannot leave. Empty only for a read-only source. The administrator backs it up." }
					}
				}
				label class=(LABEL) data-show="$vol_kind === 'file'" style="display: none" {
					"Content"
					textarea class={ (TEXTAREA) " font-mono" } rows="8" spellcheck="false" "data-bind:vol_content" {}
					span class="ui-hint" { "Encrypted at rest, at most 256 KiB." }
				}
				label class=(LABEL) data-show="$vol_kind === 'tmpfs'" style="display: none" {
					"Size cap, MB"
					input class=(INPUT) type="number" min="1" max="65536" "data-bind:vol_size";
				}
				(form_error())
			}
		},
		&html! {
			(dialog_cancel(&button_class(Variant::Outline, Size::Md), &html! { "Cancel" }))
			button type="submit" form="new-volume-form" class=(button_class(Variant::Default, Size::Md))
				"data-indicator:_busy" "data-attr:disabled"="$_busy" { "Create volume" }
		},
	))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
#[allow(
	clippy::struct_field_names,
	reason = "the names are the page's Datastar signals"
)]
struct Signals {
	vol_name: String,
	vol_kind: String,
	vol_env: String,
	vol_server: String,
	vol_content: String,
	vol_source: String,
	vol_subpath: String,
	/// A number input's signal is a number once edited.
	vol_size: serde_json::Value,
}

#[derive(Deserialize)]
struct From {
	#[serde(default)]
	canvas: bool,
}

async fn create(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project)): Path<(TeamId, ProjectId)>,
	Query(from): Query<From>,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	let mut new = NewStandalone {
		environment_id: sig.vol_env.parse().ok().map(EnvironmentId),
		name: sig.vol_name,
		kind: VolumeKind::Data,
		server_id: None,
		content: None,
		source_id: None,
		subpath: None,
		size_mb: None,
	};
	match sig.vol_kind.as_str() {
		"file" => {
			new.kind = VolumeKind::File;
			// A browser sends line ends as CRLF; a config file wants them as typed.
			new.content = Some(sig.vol_content.replace("\r\n", "\n"));
		}
		"tmpfs" => {
			new.kind = VolumeKind::Tmpfs;
			new.size_mb = sig
				.vol_size
				.as_i64()
				.and_then(|n| i32::try_from(n).ok())
				.or_else(|| sig.vol_size.as_str()?.parse().ok());
		}
		"source" => {
			new.source_id = sig.vol_source.parse().ok().map(VolumeSourceId);
			if new.source_id.is_none() {
				return error::action(&ServerError::Validation("Choose a source.".to_owned()));
			}
			new.subpath = Some(sig.vol_subpath);
		}
		_ => {
			new.server_id = sig.vol_server.parse().ok().map(ServerId);
			if new.server_id.is_none() {
				return error::action(&ServerError::Validation("Pick a server.".to_owned()));
			}
		}
	}
	match volumes::create_volume(&s, ctx.user.id, ctx.team.id, project, new).await {
		// The staged list survives the reload, and a first volume needs the map drawn.
		Ok(_) if from.canvas => sse::toast("Volume created")
			.and(sse::script("location.reload()"))
			.into_response(),
		Ok(made) => sse::toast("Volume created")
			.and(sse::redirect(&volume_url(ctx.team.id, project, made.id)))
			.into_response(),
		Err(e) => error::action(&e),
	}
}
