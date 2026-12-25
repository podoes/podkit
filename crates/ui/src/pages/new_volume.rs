//! "New volume", the one dialog of the canvas and the environment page: a Podman volume on a
//! server, a text file mounted read only, a folder of a granted volume source, or memory.

use crate::act;
use crate::error::Fail;
use crate::sse::Events;
use axum::Router;
use axum::extract::{Path, Query, State};
use axum::routing::post;
use chadcn::{Attributes, Id, Label};
use chadcn_components::button::{Button, Variant};
use chadcn_components::field::{Input, InputKind, SelectField, TextArea};
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::json;

use crate::components::dialog;
use crate::extract::TeamCtx;
use crate::layout::form_error;
use crate::pages::backups::volume_url;
use crate::sse;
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
// A maud template reads best as one piece: the form, field by field.
#[allow(clippy::too_many_lines)]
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
	let submit = act::submit(&url);
	let signals = json!({
		"vol_name": "", "vol_kind": "data", "vol_server": "", "vol_content": "",
		"vol_source": "", "vol_subpath": "", "vol_size": "64",
		"vol_env": selected.map_or_else(String::new, |e| e.to_string()),
	});

	let mut kind = SelectField::new(Label("Kind"), "vol_kind")
		.option("data", "Data volume, on one server")
		.option("file", "File, mounted read only");
	if !offers.is_empty() {
		kind = kind.option("source", "Folder of a volume source");
	}
	let kind = kind.option("tmpfs", "tmpfs: memory, gone with the container");
	let environment_ids: Vec<String> = environments.iter().map(|e| e.id.to_string()).collect();
	let environment = environment_ids.iter().zip(environments).fold(
		SelectField::new(Label("Environment"), "vol_env"),
		|select, (id, e)| select.option(id, &e.name),
	);
	let server_ids: Vec<String> = servers.iter().map(|x| x.id.0.to_string()).collect();
	let server = server_ids.iter().zip(&servers).fold(
		SelectField::new(Label("Server"), "vol_server").option("", "Choose a server"),
		|select, (id, x)| select.option(id, &x.name),
	);
	let sources: Vec<(String, String)> = offers
		.iter()
		.map(|o| {
			let read_only = if o.read_only { ", read only" } else { "" };
			(
				o.id.to_string(),
				format!("{} on {}{read_only}", o.name, o.server),
			)
		})
		.collect();
	let source = sources.iter().fold(
		SelectField::new(Label("Source"), "vol_source").option("", "Choose a source"),
		|select, (id, text)| select.option(id, text),
	);
	Ok(dialog(
		ID,
		"New volume",
		Some("A volume stands on its own: mount it on as many applications as need it."),
		&html! {
			form id="new-volume-form" class="flex flex-col gap-4" data-signals=(signals.to_string()) method="post" "data-on:submit"=(submit) {
				(Input::new(Label("Name"), "vol_name")
					.required()
					.autocomplete("off")
					.attr("maxlength", 60)
					.attr("spellcheck", "false")
					.flag("autofocus")
					.flag("data-bind:vol_name"))
				(kind.flag("data-bind:vol_kind"))
				@if environments.len() > 1 {
					(environment.flag("data-bind:vol_env"))
				}
				div data-show="$vol_kind === 'data'" { (server.flag("data-bind:vol_server")) }
				@if !offers.is_empty() {
					div class="flex flex-col gap-4" data-show="$vol_kind === 'source'" style="display: none" {
						(source.flag("data-bind:vol_source"))
						(Input::new(Label("Subpath"), "vol_subpath")
							.autocomplete("off")
							.placeholder("uploads")
							.help("A folder inside the source, which you cannot leave. Empty only for a read-only source. The administrator backs it up.")
							.class("font-mono")
							.attr("spellcheck", "false")
							.flag("data-bind:vol_subpath"))
					}
				}
				div data-show="$vol_kind === 'file'" style="display: none" {
					(TextArea::new(Label("Content"), "vol_content")
						.rows(8)
						.help("Encrypted at rest, at most 256 KiB.")
						.class("font-mono text-sm")
						.attr("spellcheck", "false")
						.flag("data-bind:vol_content"))
				}
				div data-show="$vol_kind === 'tmpfs'" style="display: none" {
					(Input::new(Label("Size cap, MB"), "vol_size")
						.kind(InputKind::Number)
						.attr("min", 1)
						.attr("max", 65536)
						.flag("data-bind:vol_size"))
				}
				(form_error())
			}
		},
		&html! {
			(Button::new("Cancel").closes(Id::new(ID)))
			(Button::new("Create volume")
				.variant(Variant::Primary)
				.submit()
				.attr("form", "new-volume-form")
				.flag("data-indicator:_busy")
				.attr("data-attr:disabled", "$_busy"))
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
) -> Result<Events, Fail> {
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
				return Err(ServerError::Validation("Choose a source.".to_owned()).into());
			}
			new.subpath = Some(sig.vol_subpath);
		}
		_ => {
			new.server_id = sig.vol_server.parse().ok().map(ServerId);
			if new.server_id.is_none() {
				return Err(ServerError::Validation("Pick a server.".to_owned()).into());
			}
		}
	}
	let made = volumes::create_volume(&s, ctx.user.id, ctx.team.id, project, new).await?;
	let then = if from.canvas {
		// The staged list survives the reload, and a first volume needs the map drawn.
		sse::script("location.reload()")
	} else {
		sse::redirect(&volume_url(ctx.team.id, project, made.id))
	};
	Ok(sse::toast("Volume created").and(then))
}
