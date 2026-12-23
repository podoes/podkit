//! External resources: a database or service outside podkit, named once and used by
//! applications. Designed, with no backend yet, so every page of it is inert.

use axum::Router;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::get;
use maud::{Markup, html};

use super::soon::{self, InEnv, Wiring};
use crate::components::{
	BUTTON_DANGER, INPUT, LABEL, LogoSize, SELECT, Size, Variant, button_class, icon,
	later_controls, later_notice, later_table, logo,
};
use crate::extract::TeamCtx;
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::ids::{ProjectId, TeamId};
use podkit_core::state::AppState;

#[cfg(test)]
mod tests;

pub fn router() -> Router<AppState> {
	let base = "/teams/{team_id}/projects/{project_id}/{env_slug}/external";
	Router::new()
		.route(&format!("{base}/new"), get(new_page))
		.route(&format!("{base}/preview"), get(preview_page))
		.route(&format!("{base}/preview/wire"), get(wire_page))
}

type EnvPath = Path<(TeamId, ProjectId, String)>;

/// An external resource is most often a database, so the database permissions stand for it.
async fn load(
	s: &AppState,
	ctx: &TeamCtx,
	path: EnvPath,
	action: Action,
) -> Result<InEnv, Response> {
	let Path((_, project, slug)) = path;
	InEnv::load(s, ctx, project, &slug, (action, Resource::Database)).await
}

fn meanwhile(ctx: &TeamCtx, at: &InEnv) -> Markup {
	html! {
		"add the service's address and password to each application's variables, or once for them all in "
		a href={ "/teams/" (ctx.team.id) "/projects/" (at.project.id) "/environments/" (at.env.id) "/shared-variables" } {
			"the environment's shared variables"
		}
		"."
	}
}

fn presets() -> Markup {
	html! {
		fieldset class="ui-later-chips" {
			legend { "Preset" }
			@for (key, name) in [("postgres", "postgres"), ("mysql", "mysql"), ("redis", "redis"), ("mongodb", "mongodb"), ("s3", "s3"), ("", "custom")] {
				label class="ui-later-chip" {
					input type="radio" name="preset" checked[key == "postgres"];
					@if key.is_empty() { (icon("cloud")) } @else { (logo(key, LogoSize::Sm)) }
					(name)
				}
			}
			p class="ui-hint" { "A preset will only pick the icon and fill in variable names." }
		}
	}
}

async fn new_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	path: EnvPath,
) -> Result<Markup, Response> {
	let at = load(&s, &ctx, path, Action::Create).await?;
	let base = at.url(ctx.team.id);
	let form = html! {
		label class=(LABEL) {
			"Name"
			input class=(INPUT) type="text" placeholder="billing-db";
			span class="ui-hint" { "Applications will refer to its variables by this name." }
		}
		(presets())
		div class="ui-later-vars" role="group" aria-label="Variables" {
			p class="ui-later-kind" { "Variables" }
			@for key in ["PGHOST", "PGPORT", "PGUSER", "PGPASSWORD"] {
				div class="ui-later-kv" {
					input class={ (INPUT) " font-mono" } type="text" value=(key) aria-label="Variable name";
					select class=(SELECT) aria-label={ "Source of " (key) } {
						button type="button" { selectedcontent {} }
						option { "literal" }
						option selected[key == "PGPASSWORD"] { "secret" }
					}
					input class={ (INPUT) " font-mono" } type="password" autocomplete="off" aria-label={ "Value of " (key) };
					button type="button" class=(button_class(Variant::Ghost, Size::Icon)) aria-label={ "Remove " (key) } { (icon("x")) }
				}
			}
			button type="button" class=(button_class(Variant::Ghost, Size::Md)) { (icon("plus")) "Add variable" }
		}
		p class="ui-hint" { "Literal values will be encrypted and write-only once saved. A secret row will store only the reference to your secret provider." }
	};
	let body = soon::create_sheet(
		"cloud",
		"New external resource",
		&later_notice(
			"You will name a service that runs outside podkit once, and connect applications to it.",
			Some(&meanwhile(&ctx, &at)),
		),
		&form,
		&base,
		"Create",
		&html! { p { a href={ (base) "/external/preview" } { "See the layout of an external resource's page" } } },
	);
	Ok(at.page(
		&ctx,
		"New external resource",
		"New external resource",
		&body,
	))
}

async fn preview_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	path: EnvPath,
) -> Result<Markup, Response> {
	let at = load(&s, &ctx, path, Action::Read).await?;
	let base = at.url(ctx.team.id);
	let actions = later_controls(
		"external-actions",
		&html! {
			button type="button" class=(button_class(Variant::Outline, Size::Md)) { "Edit" }
			button type="button" class=(BUTTON_DANGER) { "Delete" }
		},
	);
	let variables = html! {
		(later_table("Variables", &["Key", "Source", "Value"], "No variables."))
		p class="ui-hint" { "Literal values will be encrypted at rest and never shown again: replace them, don't read them. Secret rows only store the reference." }
		(later_controls("external-add", &html! {
			div class="ui-later-foot" {
				button type="button" class=(button_class(Variant::Outline, Size::Md)) { (icon("plus")) "Add variable" }
			}
		}))
	};
	let body = html! {
		div class="ui-wide ui-later-page" {
			(soon::head(
				&icon("cloud"),
				"External resource · layout preview",
				"An external resource's page",
				&html! { "None exists. Outside podkit, so nothing here will probe it." },
				Some(&actions),
			))
			(later_notice(
				"Its page will hold the variables, the applications that use them and who changed what.",
				Some(&meanwhile(&ctx, &at)),
			))
			p class="ui-later-links" {
				a href={ (base) "/external/new" } { "The new external resource form" }
				a href={ (base) "/external/preview/wire" } { "Connecting an application to it" }
			}
			(soon::section("Variables", None, &variables))
			div class="ui-grid-main" {
				(soon::section(
					"Used by",
					Some("Unwiring will remove the references and redeploy; the resource stays."),
					&later_table("Applications that use it", &["Application", "Gets", "As"], "No applications."),
				))
				(soon::section("Audit", None, &html! { p class="ui-hint" { "Changes will be listed here, without their values." } }))
			}
			(soon::section("Deleting", None, &html! {
				p class="ui-hint" { "podkit will refuse to delete a resource that applications still refer to, and will name them." }
			}))
		}
	};
	Ok(at.page(
		&ctx,
		"External resource preview",
		"External resource preview",
		&body,
	))
}

async fn wire_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	path: EnvPath,
) -> Result<Markup, Response> {
	let at = load(&s, &ctx, path, Action::Read).await?;
	let base = at.url(ctx.team.id);
	let body = soon::wiring(
		&Wiring {
			article: "an",
			what: "external resource",
			variables: &[
				("PGHOST", "PGHOST"),
				("PGPORT", "PGPORT"),
				("PGUSER", "PGUSER"),
				("PGPASSWORD", "PGPASSWORD"),
			],
			prefix_example: "BILLING_",
		},
		&format!("{base}/external/preview"),
	);
	Ok(at.page(&ctx, "Connect an external resource", "Connect", &body))
}
