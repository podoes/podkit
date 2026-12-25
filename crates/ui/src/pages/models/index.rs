//! `/teams/{t}/models`: what the GPU servers are doing, the team's models and the weights
//! fetched onto servers as tables, how an application calls a model, and the Hugging Face
//! token.

use std::collections::HashMap;

use axum::Router;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use maud::{Markup, html};

use super::{
	catalog_url, crumbs, download_state, download_url, human_bytes, model_url, section_tabs,
	settings, state_of,
};
use crate::components::{
	SWITCH, Size, Variant, button_class, card, card_content, card_section, empty_state, icon,
	later_controls, progress, soon_tag, table,
};
use crate::error;
use crate::extract::TeamCtx;
use crate::layout::app_page;
use crate::status::Status;
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::ids::{ProjectId, ServerId};
use podkit_core::metrics::{Range, ServerPoint, service as metrics_service};
use podkit_core::model_files::{ModelFile, ModelFileStatus, token};
use podkit_core::models::engines;
use podkit_core::models::service as models_service;
use podkit_core::servers::{self, Server};
use podkit_core::state::AppState;
use podkit_core::{model_files, projects};

pub fn router() -> Router<AppState> {
	Router::new().route("/teams/{team_id}/models", get(page))
}

/// The percentage a download has reached, 0 to 100.
pub(super) fn percent(file: &ModelFile) -> u64 {
	let (done, total) = (
		u64::try_from(file.downloaded_bytes).unwrap_or(0),
		u64::try_from(file.total_bytes).unwrap_or(0),
	);
	if file.status == ModelFileStatus::Ready {
		100
	} else {
		(done.min(total) * 100).checked_div(total).unwrap_or(0)
	}
}

/// A native progress bar and the figures under it.
pub(super) fn progress_bar(file: &ModelFile) -> Markup {
	let pct = percent(file);
	let (done, total) = (
		u64::try_from(file.downloaded_bytes).unwrap_or(0),
		u64::try_from(file.total_bytes).unwrap_or(0),
	);
	progress(
		&format!("Download of {}", file.repo),
		pct,
		&format!(
			"{} of {} · {pct}%",
			human_bytes(done.min(total)),
			human_bytes(total)
		),
	)
}

/// One reading of a GPU server, as a figure over a bar.
fn meter(name: &str, figure: &str, percent: u64) -> Markup {
	html! {
		div class="ui-usage-row" {
			div class="ui-usage-head" {
				span class="ui-usage-name" { (name) }
				span class="ui-usage-fig" { (figure) }
			}
			progress class="ui-progress" max="100" value=(percent.min(100)) aria-label=(name) aria-valuetext=(figure) {}
		}
	}
}

#[allow(
	clippy::cast_possible_truncation,
	clippy::cast_sign_loss,
	reason = "clamped to 0..=100"
)]
fn whole_percent(value: f64) -> u64 {
	value.clamp(0.0, 100.0).round() as u64
}

/// A server with a GPU: what it has, whether containers can use it, and the newest reading.
/// A figure the agent has not reported is left out.
fn gpu_row(server: &Server, latest: Option<&ServerPoint>) -> Markup {
	let gpus = server.hardware.as_ref().map_or(&[][..], |h| &h.0.gpus);
	let names: Vec<&str> = gpus.iter().map(|g| g.name.as_str()).collect();
	let note = if servers::gpu_capable(server) {
		if gpus.iter().any(|g| g.vendor == "nvidia") {
			"CDI passthrough to Podman".to_owned()
		} else {
			"Passed through to Podman".to_owned()
		}
	} else {
		let vendor = if gpus.iter().any(|g| g.vendor == "nvidia") {
			proto::GpuVendor::Nvidia
		} else {
			proto::GpuVendor::Amd
		};
		servers::gpu_problem(server, vendor)
	};
	let total: u64 = gpus.iter().map(|g| g.vram_mb * 1_000_000).sum();
	let used = latest
		.and_then(|p| p.vram_used)
		.and_then(|v| u64::try_from(v).ok())
		.or_else(|| {
			gpus.iter()
				.map(|g| g.vram_used_mb.map(|mb| mb * 1_000_000))
				.sum()
		});
	html! {
		li class="ui-gpu" {
			span class="ui-gpu-ic" { (icon("cpu")) }
			div class="min-w-0" {
				p class="font-medium" { (server.name) " · " (names.join(", ")) }
				p class="text-xs text-muted-foreground" { (note) }
			}
			div class="ui-gpu-meters" {
				@if total > 0 {
					@match used {
						Some(used) => {
							(meter("VRAM", &format!("{} / {}", human_bytes(used), human_bytes(total)), used * 100 / total))
						}
						None => {
							div class="ui-usage-row" {
								div class="ui-usage-head" {
									span class="ui-usage-name" { "VRAM" }
									span class="ui-usage-fig" { (human_bytes(total)) }
								}
							}
						}
					}
				}
				@if let Some(load) = latest.and_then(|p| p.gpu_util) {
					(meter("Load", &format!("{load:.0}%"), whole_percent(load)))
				}
			}
		}
	}
}

fn gpu_card(ctx: &TeamCtx, gpus: &[(&Server, Option<ServerPoint>)]) -> Markup {
	let action = html! {
		a class=(button_class(Variant::Outline, Size::Sm)) href={ "/teams/" (ctx.team.id) "/servers" } { "Servers" }
	};
	card(&html! {
		(card_section("GPU servers", None, Some(&action)))
		(card_content(&html! {
			ul class="ui-gpus" {
				@for (server, latest) in gpus { (gpu_row(server, latest.as_ref())) }
			}
		}))
	})
}

fn models_card(
	ctx: &TeamCtx,
	rows: &[podkit_core::models::Model],
	project_names: &HashMap<ProjectId, String>,
	server_names: &HashMap<ServerId, &str>,
) -> Markup {
	let cells: Vec<Vec<Markup>> = rows
		.iter()
		.map(|m| {
			vec![
				html! {
					a class="hover:underline" href=(model_url(ctx.team.id, m.project_id, m.id)) { (m.name) }
					span class="block text-xs font-normal text-muted-foreground" { (m.served_name) }
				},
				html! { span class="cn-badge cn-badge-plain" { (engines::spec(m.engine).label) } },
				html! { (project_names.get(&m.project_id).map_or("", String::as_str)) },
				html! { (server_names.get(&m.server_id).copied().unwrap_or_default()) },
				state_of(m.status),
			]
		})
		.collect();
	card(&html! {
		(card_section("Deployed models", None, None))
		(card_content(&html! {
			@if rows.is_empty() {
				p class="text-sm text-muted-foreground" { "No model is set up yet. Downloaded weights below can start one." }
			} @else {
				(table("models", "Deployed models", &["Model", "Runtime", "Project", "Server", "Status"], &cells))
			}
		}))
	})
}

fn downloads_card(ctx: &TeamCtx, files: &[ModelFile]) -> Markup {
	let rows: Vec<Vec<Markup>> = files
		.iter()
		.map(|f| {
			vec![
				html! {
					a class="font-medium break-all hover:underline" href=(download_url(ctx.team.id, f.id)) { (f.repo) }
				},
				download_state(f.status),
				if f.status.in_flight() {
					progress_bar(f)
				} else {
					html! { (human_bytes(u64::try_from(f.total_bytes).unwrap_or(0))) }
				},
			]
		})
		.collect();
	card(&html! {
		(card_section("Downloads", Some("Weights fetched from Hugging Face onto a server. A model serves one of these."), None))
		(card_content(&html! {
			@if files.is_empty() {
				p class="text-sm text-muted-foreground" { "Nothing downloaded yet." }
			} @else {
				(table("downloads", "Downloads", &["Repository", "Status", "Size"], &rows))
			}
		}))
	})
}

/// The call a linked application makes, with the two variables a link gives it.
fn endpoint_card(served_name: &str) -> Markup {
	let example = format!(
		"curl \"$OPENAI_BASE_URL/chat/completions\" \\\n  -H \"Authorization: Bearer $OPENAI_API_KEY\" \\\n  -H \"Content-Type: application/json\" \\\n  -d '{{\"model\": \"{served_name}\", \"messages\": [{{\"role\": \"user\", \"content\": \"hi\"}}]}}'"
	);
	card(&html! {
		(card_section("OpenAI-compatible endpoint", None, None))
		(card_content(&html! {
			pre class="ui-model-curl" tabindex="0" aria-label="Example request" { (example) }
			p class="cn-help" { "From an application linked to a model; the link sets both variables on its next deploy." }
		}))
	})
}

fn settings_card(ctx: &TeamCtx, configured: bool) -> Markup {
	card(&html! {
		(card_section("Settings", None, None))
		(card_content(&html! {
			div class="flex flex-col gap-1" {
				p class="text-sm font-medium" { "Hugging Face token" }
				p class="cn-help" { "For gated models and higher rate limits. Stored encrypted and never shown again." }
			}
			(settings::status_region(ctx, configured))
			(later_controls("idle-unload", &html! {
				label class="flex items-center justify-between gap-4 border-t border-border pt-4" {
					span class="flex items-center gap-2 text-sm font-medium" { "Unload models idle for 15 minutes" (soon_tag()) }
					input type="checkbox" role="switch" switch class=(SWITCH) disabled;
				}
			}))
		}))
	})
}

async fn page(State(s): State<AppState>, ctx: TeamCtx) -> Result<Response, Response> {
	let fail = |e| error::page(&ctx, &e);
	let rows = models_service::list_team(&s, ctx.user.id, ctx.team.id)
		.await
		.map_err(fail)?;
	let (files, token) = if ctx.perms.can(Action::Read, Resource::ModelFile) {
		let files = model_files::service::list(&s, ctx.user.id, ctx.team.id)
			.await
			.map_err(fail)?;
		let token = token::is_configured(&s, ctx.user.id, ctx.team.id)
			.await
			.map_err(fail)?;
		(files, Some(token))
	} else {
		(Vec::new(), None)
	};
	let project_names: HashMap<ProjectId, String> =
		projects::service::list(&s.db, ctx.user.id, ctx.team.id)
			.await
			.unwrap_or_default()
			.into_iter()
			.map(|p| (p.project.id, p.project.name))
			.collect();
	let team_servers = if ctx.perms.can(Action::Read, Resource::Server) {
		servers::service::list(&s.db, ctx.user.id, ctx.team.id)
			.await
			.map_err(fail)?
	} else {
		Vec::new()
	};
	let mut gpus = Vec::new();
	for server in &team_servers {
		if server
			.hardware
			.as_ref()
			.is_some_and(|h| !h.0.gpus.is_empty())
		{
			let points =
				metrics_service::server(&s.db, ctx.user.id, ctx.team.id, server.id, Range::Hour)
					.await
					.map_err(fail)?;
			gpus.push((server, points.into_iter().next_back()));
		}
	}
	let server_names: HashMap<ServerId, &str> = team_servers
		.iter()
		.map(|x| (x.id, x.name.as_str()))
		.collect();

	let can_download = ctx.perms.can(Action::Create, Resource::ModelFile);
	let deploy = html! { (icon("plus")) "Deploy model" };
	let body = html! {
		div class="ui-page-body" data-signals="{_error: ''}" {
			header class="ui-page-head" {
				div class="ui-page-title" {
					h1 { "AI models" }
					p class="ui-lede" {
						"Open models on your own servers, reached by your apps through the podkit gateway."
					}
				}
				div class="ui-page-actions" {
					@if can_download {
						a class=(button_class(Variant::Default, Size::Md)) href=(catalog_url(ctx.team.id)) { (deploy) }
					}
				}
			}
			(section_tabs(&ctx, false))
			@if !gpus.is_empty() {
				(gpu_card(&ctx, &gpus))
			}
			@if rows.is_empty() && files.is_empty() {
				(empty_state(
					"brain",
					"No models yet",
					Some("Pick one from the catalog to download and start it."),
					can_download.then(|| html! {
						a class=(button_class(Variant::Default, Size::Md)) href=(catalog_url(ctx.team.id)) { (deploy) }
					}).as_ref(),
				))
			} @else {
				(models_card(&ctx, &rows, &project_names, &server_names))
				(downloads_card(&ctx, &files))
			}
			div class="ui-two ui-two-wide" {
				@if let Some(model) = rows.first() {
					(endpoint_card(&model.served_name))
				}
				@if let Some(configured) = token {
					(settings_card(&ctx, configured))
				}
			}
		}
	};
	Ok(app_page(&ctx, "Models", &crumbs(&ctx, vec![]), &body).into_response())
}
