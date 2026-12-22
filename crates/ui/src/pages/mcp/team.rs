//! The team's MCP page, the second tab of Models: where AI clients reach podkit, the
//! caller's API tokens and the MCP server applications of every project.
//!
//! It only reads. A token is made on the API tokens page, and revoked through that page's
//! route and dialog. Which applications may be seen is decided by
//! [`service::list_team`]; the tokens are the caller's own.

use axum::Router;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::get;
use maud::{Markup, html};
use time::OffsetDateTime;

use super::mcp_url;
use crate::components::{
	BUTTON_DANGER, BannerKind, Size, Tone, Variant, badge, banner, button_class, card,
	card_content, card_section, icon, table,
};
use crate::error;
use crate::extract::TeamCtx;
use crate::layout::app_page;
use crate::pages::models::section_tabs;
use crate::pages::projects::cards::relative_time;
use crate::pages::settings::{revoke_dialog, revoke_open};
use podkit_core::auth::origin::external_base;
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::auth::tokens::{ApiToken, PREFIX, service as tokens};
use podkit_core::ids::ProjectId;
use podkit_core::mcp_servers::{self, TeamListed, service};
use podkit_core::projects;
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new().route("/teams/{team_id}/models/mcp", get(page))
}

fn endpoint_card(endpoint: &str) -> Markup {
	let tools = podkit_core::mcp::tool_names();
	html! {
		(card(&html! {
			(card_section("Team MCP server", Some("Built into podkit. Point an AI client at the address and give it a token."), None))
			(card_content(&html! {
				dl class="ui-mcp-facts" {
					div {
						dt { "podkit MCP endpoint" }
						dd { code { (endpoint) } }
					}
					div {
						dt { "Tools" }
						dd {
							code {
								@for (i, (name, _)) in tools.iter().enumerate() {
									@if i > 0 { ", " }
									(name)
								}
							}
						}
					}
				}
				(banner(
					BannerKind::Info,
					None,
					"A token can only do what its scopes allow: with read alone it changes nothing. Secrets are never returned.",
					None,
				))
			}))
		}))
	}
}

fn scope_cell(token: &ApiToken, names: &[(ProjectId, String)]) -> Markup {
	html! {
		span class="ui-chips" {
			@for scope in &token.scopes {
				span class="ui-tag ui-tag-neutral" { (scope.as_str()) }
			}
			@for id in &token.project_ids {
				span class="ui-tag ui-tag-neutral" {
					@match names.iter().find(|(p, _)| p == id) {
						Some((_, name)) => { (name) }
						None => { "Project " (id.0) }
					}
				}
			}
		}
	}
}

fn tokens_card(tokens: &[ApiToken], names: &[(ProjectId, String)]) -> Markup {
	let now = OffsetDateTime::now_utc();
	let rows: Vec<Vec<Markup>> = tokens
		.iter()
		.map(|t| {
			vec![
				html! { code class="ui-mono" { (PREFIX) (t.prefix) "_…" } },
				html! {
					(t.name)
					@if t.expires_at.is_some_and(|at| at <= now) { " " (badge(Tone::Warning, "Expired")) }
				},
				scope_cell(t, names),
				html! {
					@match t.last_used_at {
						Some(at) => { (relative_time(at, now)) }
						None => { "Never" }
					}
				},
				html! {
					button type="button" class={ (BUTTON_DANGER) " ui-button-sm" }
						aria-label={ "Revoke " (t.name) } command="show-modal" commandfor="revoke-token-dialog"
						aria-haspopup="dialog" "data-on:click"=(revoke_open(t)) {
						"Revoke"
					}
				},
			]
		})
		.collect();
	card(&html! {
		(card_section("Your tokens", Some("Your API tokens in this team. Each of them works at the address above."), None))
		(card_content(&html! {
			@if rows.is_empty() {
				p class="text-sm text-muted-foreground" { "No token yet. An AI client signs in with one." }
			} @else {
				(table("mcp-tokens", "Your API tokens", &["Token", "Name", "Scope", "Last used", ""], &rows))
			}
		}))
	})
}

fn apps_card(ctx: &TeamCtx, servers: &[TeamListed]) -> Markup {
	let rows: Vec<Vec<Markup>> = servers
		.iter()
		.map(|m| {
			vec![
				html! { a class="hover:underline" href=(mcp_url(ctx.team.id, m.project_id, m.application_id)) { (m.name) } },
				html! { (m.project_name) },
				html! { code class="ui-mono break-all" { (mcp_servers::gateway_url(&m.slug)) } },
				html! { (m.links) },
			]
		})
		.collect();
	card(&html! {
		(card_section("Apps that serve MCP", Some("Reached only by the apps linked to them, never from the internet."), None))
		(card_content(&html! {
			@if rows.is_empty() {
				p class="text-sm text-muted-foreground" {
					"No project runs an MCP server yet. Make one from a project's new resource page."
				}
			} @else {
				(table("mcp-apps", "Apps that serve MCP", &["App", "Project", "Endpoint", "Linked apps"], &rows))
			}
		}))
	})
}

async fn page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	headers: HeaderMap,
) -> Result<Markup, Response> {
	let fail = |e| error::page(&ctx, &e);
	let servers = service::list_team(&s, ctx.user.id, ctx.team.id)
		.await
		.map_err(fail)?;
	let tokens = tokens::list(&s.db, ctx.user.id, ctx.team.id)
		.await
		.map_err(fail)?;
	// Names are only needed for a token that is limited to some projects.
	let names: Vec<(ProjectId, String)> = if tokens.iter().any(|t| !t.project_ids.is_empty())
		&& ctx.perms.can(Action::Read, Resource::Project)
	{
		projects::service::list(&s.db, ctx.user.id, ctx.team.id)
			.await
			.map_err(fail)?
			.into_iter()
			.map(|p| (p.project.id, p.project.name))
			.collect()
	} else {
		Vec::new()
	};
	let endpoint = format!("{}/mcp", external_base(&s.config, &headers));
	let new_token = format!("/teams/{}/settings/api-tokens", ctx.team.id);
	let body = html! {
		div class="ui-page-body" data-signals="{_rev_id: '', _rev_name: '', _rev_error: ''}" {
			header class="ui-page-head" {
				div class="ui-page-title" {
					h1 { "MCP servers" }
					p class="ui-lede" {
						"Let AI clients work with your podkit using tokens you control, and see the MCP servers your own apps run."
					}
				}
				div class="ui-page-actions" {
					a class=(button_class(Variant::Default, Size::Md)) href=(new_token) {
						(icon("key-round")) "New token"
					}
				}
			}
			(section_tabs(&ctx, true))
			(endpoint_card(&endpoint))
			(tokens_card(&tokens, &names))
			(apps_card(&ctx, &servers))
			(revoke_dialog(ctx.team.id, true))
		}
	};
	Ok(app_page(
		&ctx,
		"MCP servers",
		&[
			("Models", Some(format!("/teams/{}/models", ctx.team.id))),
			("MCP", None),
		],
		&body,
	))
}
