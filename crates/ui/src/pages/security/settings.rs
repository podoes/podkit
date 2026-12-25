//! A server's image scanning settings, a section of the server's page: scanning on or off
//! (on by default), and the CPU and memory its scanner containers may use.

use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use chadcn::{Attributes, Label};
use chadcn_components::button::Button;
use chadcn_components::choice::Switch;
use chadcn_components::field::{Input, InputKind};
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};

use crate::extract::TeamCtx;
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::error::ServerError;
use podkit_core::ids::{ServerId, TeamId};
use podkit_core::scanning::service::{self, Settings};
use podkit_core::state::AppState;

/// The signals the section starts with: what is saved.
fn signals(settings: Settings) -> String {
	json!({
		"scan_enabled": settings.enabled,
		"scan_cpus": settings.cpus,
		"scan_memory": settings.memory_mb,
		"scan_retention": settings.retention_days,
		"_scan_error": "",
		"_scan_busy": false,
	})
	.to_string()
}

/// A required number of the section, bound to `signal`.
fn number_field<'a>(
	label: &'a str,
	signal: &'a str,
	min: &str,
	max: &str,
	step: &str,
) -> Input<'a> {
	Input::new(Label(label), signal)
		.kind(InputKind::Number)
		.required()
		.attr("min", min)
		.attr("max", max)
		.attr("step", step)
}

/// The section for the server's page. Without `update scan` it shows the values and cannot
/// change them; a forged post is refused by the service anyway.
pub fn settings_card(ctx: &TeamCtx, server: ServerId, settings: Settings) -> Markup {
	let can_update = ctx.perms.can(Action::Update, Resource::Scan);
	let post = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("/teams/{}/security/servers/{server}", ctx.team.id))
	);
	html! {
		section class="ui-stack" aria-labelledby="scan-title" data-signals=(signals(settings)) {
			h2 id="scan-title" class="ui-sec-h" { "Image scanning" }
			p class="ui-lede" {
				"Every image this server runs is scanned for known vulnerabilities when it deploys and once a day. "
				"The scanner runs in a container with the limits below. A finding warns; it never blocks a deploy. "
				"Each resource keeps its newest scan; older results are deleted after the retention below."
			}
			form class="flex max-w-md flex-col gap-4" method="post" "data-on:submit"=(post) {
				fieldset class="m-0 flex min-w-0 flex-col gap-4 border-0 p-0" disabled[!can_update] {
					legend class="ui-visually-hidden" { "Image scanning" }
					(Switch::new(Label("Scan images"), "scan_enabled")
						.id("scan-enabled")
						.help("Turn it off to stop scanning on this server. Earlier results stay.")
						.flag("data-bind:scan_enabled"))
					div class="grid gap-4 sm:grid-cols-2" {
						(number_field("CPUs", "scan_cpus", "0.25", "8", "0.25")
							.attr("inputmode", "decimal")
							.flag("data-bind:scan_cpus"))
						(number_field("Memory (MiB)", "scan_memory", "256", "16384", "64")
							.attr("inputmode", "numeric")
							.flag("data-bind:scan_memory"))
					}
					(number_field("Keep older results (days)", "scan_retention", "1", "3650", "1")
						.attr("inputmode", "numeric")
						.flag("data-bind:scan_retention"))
				}
				p class="text-sm text-destructive" role="alert" "data-show"="$_scan_error" "data-text"="$_scan_error" style="display: none" {}
				@if can_update {
					div {
						(Button::new("Save")
							.submit()
							.flag("data-indicator:_scan_busy")
							.attr("data-attr:disabled", "$_scan_busy"))
					}
				} @else {
					p class="text-sm text-muted-foreground" { "Only people who can update scanning may change these." }
				}
			}
		}
	}
}

/// A number or a numeric string: a number input's signal is one or the other.
fn as_number(value: Value) -> Result<f64, &'static str> {
	match value {
		Value::Number(n) => n.as_f64().ok_or("number"),
		Value::String(s) => s.trim().parse().map_err(|_| "not a number"),
		_ => Err("not a number"),
	}
}

fn number<'de, D: Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
	as_number(Value::deserialize(d)?).map_err(serde::de::Error::custom)
}

/// [`number`], or `None` when the signal is left out: the page then keeps what is saved.
fn optional_number<'de, D: Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
	match Option::<Value>::deserialize(d)? {
		None | Some(Value::Null) => Ok(None),
		Some(v) => as_number(v).map(Some).map_err(serde::de::Error::custom),
	}
}

#[derive(Deserialize)]
#[allow(
	clippy::struct_field_names,
	reason = "the names are the form's signals, which share the `scan_` prefix"
)]
pub(super) struct Signals {
	scan_enabled: bool,
	#[serde(deserialize_with = "number")]
	scan_cpus: f64,
	#[serde(deserialize_with = "number")]
	scan_memory: f64,
	#[serde(default, deserialize_with = "optional_number")]
	scan_retention: Option<f64>,
}

fn refuse(message: &str) -> Response {
	sse::signals(&json!({ "_scan_error": message })).into_response()
}

pub(super) async fn update(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, server)): Path<(TeamId, ServerId)>,
	ReadSignals(sig): ReadSignals<Signals>,
) -> Response {
	if !(256.0..=16_384.0).contains(&sig.scan_memory) || sig.scan_memory.fract() != 0.0 {
		return refuse("Memory must be a whole number of MiB from 256 to 16384.");
	}
	#[allow(
		clippy::cast_possible_truncation,
		reason = "checked to be a whole number from 256 to 16384 just above"
	)]
	let memory_mb = sig.scan_memory as i32;
	let retention_days = match sig.scan_retention {
		Some(days) if (1.0..=3650.0).contains(&days) && days.fract() == 0.0 => {
			#[allow(
				clippy::cast_possible_truncation,
				reason = "checked to be a whole number from 1 to 3650 just above"
			)]
			let days = days as i32;
			days
		}
		Some(_) => return refuse("Retention must be a whole number of days from 1 to 3650."),
		None => match service::settings(&s.db, ctx.user.id, ctx.team.id, server).await {
			Ok(saved) => saved.retention_days,
			Err(e) => return refuse(&error::message(&e)),
		},
	};
	let new = Settings {
		enabled: sig.scan_enabled,
		cpus: sig.scan_cpus,
		memory_mb,
		retention_days,
	};
	match service::update_settings(&s.db, ctx.user.id, ctx.team.id, server, new).await {
		Ok(()) => sse::signals(&json!({ "_scan_error": "" }))
			.and(sse::toast("Scanning settings saved."))
			.into_response(),
		Err(ServerError::ServerNotFound) => error::page(&ctx, &ServerError::ServerNotFound),
		Err(e) => refuse(&error::message(&e)),
	}
}
