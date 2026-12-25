//! Settings → Policies: the guardrail rules, what breaks them and the exceptions. The core
//! service decides who may do what, so a forged request changes nothing.

use std::collections::HashMap;

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::{Value, json};
use tower_cookies::Cookies;

use super::frame::{head, settings_body_with, settings_crumbs};
use crate::components::{
	BannerKind, INPUT, LABEL, Size, Tone, Variant, badge, button_class, card, card_content,
	card_heading, link_button, notice,
};
use crate::extract::TeamCtx;
use crate::layout::{app_page, form_error};
use crate::sse::{self, js_string};
use crate::{error, shell};
use podkit_core::error::ServerError;
use podkit_core::ids::TeamId;
use podkit_core::policies::service::{self, Broken, Exception, RuleView, Setting, View};
use podkit_core::policies::{Kind, Layer, Resource, Rule};
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/teams/{team_id}/settings/policies", get(page))
		.route(
			"/teams/{team_id}/settings/policies/rules/{rule}/{layer}",
			post(save),
		)
		.route(
			"/teams/{team_id}/settings/policies/exceptions/{kind}/{id}/{rule}",
			post(grant),
		)
		.route(
			"/teams/{team_id}/settings/policies/exceptions/{kind}/{id}/{rule}/revoke",
			post(revoke),
		)
}

fn base(team: TeamId) -> String {
	format!("/teams/{team}/settings/policies")
}

fn post_to(url: &str) -> String {
	format!("@post({})", js_string(url))
}

fn kind_of(key: &str) -> Option<Kind> {
	[
		Kind::Application,
		Kind::Database,
		Kind::Stack,
		Kind::Bucket,
		Kind::Model,
		Kind::CronTask,
		Kind::GitProvider,
	]
	.into_iter()
	.find(|k| k.key() == key)
}

fn on(setting: Option<&Setting>) -> bool {
	setting.is_some_and(|s| s.enabled)
}

fn rules_card(team: TeamId, view: &View) -> Markup {
	let can_edit = view.can_edit || view.is_instance_admin;
	card(&html! {
		(card_heading("Rules", None))
		div class="ui-table-wrap" {
			table class="ui-table" {
				caption class="ui-visually-hidden" { "Policy rules" }
				thead { tr {
					th scope="col" { "Rule" }
					th scope="col" { "Scope" }
					th scope="col" { "State" }
					th scope="col" { span class="ui-visually-hidden" { "Actions" } }
				} }
				tbody {
					@for row in &view.rules {
						tr {
							th scope="row" class="ui-rule" {
								code { (row.rule.key()) }
								small { (row.description) }
								@if let Some(list) = list_of(row) { small { (list) } }
							}
							td data-label="Scope" {
								@if on(row.instance.as_ref()) { (badge(Tone::Warning, "Instance")) }
								@else { (badge(Tone::Neutral, "Team")) }
							}
							td data-label="State" {
								@if on(row.instance.as_ref()) || on(row.team.as_ref()) {
									(badge(Tone::Success, "On"))
								} @else {
									(badge(Tone::Neutral, "Off"))
								}
							}
							td {
								@if can_edit {
									(link_button(
										Variant::Ghost,
										Size::Sm,
										&format!("{}?edit={}", base(team), row.rule.key()),
										&html! { "Edit" span class="ui-visually-hidden" { " " (row.rule.key()) } },
									))
								}
							}
						}
					}
				}
			}
		}
	})
}

/// The hosts the rule allows now: the team's list, which is within the instance's.
fn list_of(row: &RuleView) -> Option<String> {
	let setting = [&row.team, &row.instance]
		.into_iter()
		.flatten()
		.find(|s| s.enabled && !s.allowed.is_empty())?;
	Some(setting.allowed.join(", "))
}

fn edit_form(team: TeamId, row: &RuleView, layer: Layer) -> Markup {
	let (prefix, setting, label) = match layer {
		Layer::Team => ("t", row.team.as_ref(), "On for this team"),
		Layer::Instance => ("i", row.instance.as_ref(), "On for every team (instance)"),
	};
	let id = format!("policy-{prefix}");
	let url = format!("{}/rules/{}/{}", base(team), row.rule.key(), layer.key());
	let signals = json!({
		format!("{prefix}_on"): on(setting),
		format!("{prefix}_list"): setting.map(|s| s.allowed.join("\n")).unwrap_or_default(),
	});
	html! {
		form class="flex flex-col gap-4" data-signals=(signals.to_string())
			"data-on:submit"={ "evt.preventDefault(); " (post_to(&url)) } {
			div class="ui-check-row" {
				input id=(id) type="checkbox" switch role="switch" class="ui-switch" data-bind=(format!("{prefix}_on"));
				div { label for=(id) class="ui-check-title" { (label) } }
			}
			@if row.takes_list {
				label class=(LABEL) {
					"Allowed hosts, one per line"
					textarea class="ui-field ui-textarea font-mono text-sm" rows="5" spellcheck="false"
						data-bind=(format!("{prefix}_list")) {}
				}
			}
			div class="flex justify-end" {
				button type="submit" class=(button_class(Variant::Default, Size::Md)) { "Save" }
			}
		}
	}
}

fn edit_card(team: TeamId, view: &View, row: &RuleView) -> Markup {
	card(&html! {
		(card_heading(&format!("Edit {}", row.rule.key()), Some(row.description)))
		(card_content(&html! {
			div class="flex flex-col gap-6" {
				@if view.can_edit {
					@if on(row.instance.as_ref()) {
						p class="ui-hint" { "The instance turns this on. A team can only tighten it." }
					}
					(edit_form(team, row, Layer::Team))
				}
				@if view.is_instance_admin { (edit_form(team, row, Layer::Instance)) }
				(form_error())
			}
		}))
	})
}

/// Where a broken resource is, for the kinds that have a page of their own.
fn resource_url(team: TeamId, broken: &Broken) -> Option<String> {
	let section = match broken.kind {
		Kind::Application => "applications",
		Kind::Database => "databases",
		Kind::Stack => "stacks",
		Kind::Bucket | Kind::Model | Kind::CronTask | Kind::GitProvider => return None,
	};
	let project = broken.project_id?;
	Some(format!(
		"/teams/{team}/projects/{project}/{section}/{}",
		broken.id
	))
}

fn violations_card(team: TeamId, view: &View) -> Markup {
	card(&html! {
		(card_heading(
			"Violations",
			Some("Each of these keeps running. Its next deploy is refused until it follows the rule."),
		))
		(card_content(&html! {
			@if view.violations.is_empty() {
				p class="ui-hint" { "Nothing breaks a rule." }
			}
			div class="flex flex-col gap-4" {
				@for (n, broken) in view.violations.iter().enumerate() {
					@let what = broken.kind.key().replace('_', " ");
					@let open = resource_url(team, broken).map(|url| {
						link_button(Variant::Outline, Size::Sm, &url, &html! { "Open " (broken.name) })
					});
					div class="flex flex-col gap-2" {
						(notice(
							BannerKind::Error,
							&html! {
								p { strong { "Can't deploy the " (what) " " (broken.name) } }
								p {
									"Blocked by " (broken.layer.key()) " policy " strong { (broken.rule.key()) }
									": " (broken.reason)
								}
							},
							open.as_ref(),
						))
						@if view.is_instance_admin {
							(grant_form(team, n, broken))
						}
					}
				}
			}
		}))
	})
}

fn grant_form(team: TeamId, n: usize, broken: &Broken) -> Markup {
	let signal = format!("x{n}");
	let url = format!(
		"{}/exceptions/{}/{}/{}?n={n}",
		base(team),
		broken.kind.key(),
		broken.id,
		broken.rule.key()
	);
	html! {
		form class="flex items-end gap-3" data-signals=(json!({ &signal: "" }).to_string())
			"data-on:submit"={ "evt.preventDefault(); " (post_to(&url)) } {
			label class=(LABEL) {
				"Reason for an exception"
				input class=(INPUT) type="text" required maxlength="500" autocomplete="off" data-bind=(signal);
			}
			button type="submit" class=(button_class(Variant::Outline, Size::Md)) { "Add exception" }
		}
	}
}

fn exceptions_card(team: TeamId, admin: bool, exceptions: &[Exception]) -> Markup {
	card(&html! {
		(card_heading(
			"Exceptions",
			Some("A rule lifted for one resource by the podkit admin."),
		))
		@if exceptions.is_empty() {
			(card_content(&html! { p class="ui-hint" { "There are none." } }))
		} @else {
			div class="ui-table-wrap" {
				table class="ui-table" {
					caption class="ui-visually-hidden" { "Policy exceptions" }
					thead { tr {
						th scope="col" { "Resource" }
						th scope="col" { "Rule" }
						th scope="col" { "Reason" }
						th scope="col" { span class="ui-visually-hidden" { "Actions" } }
					} }
					tbody {
						@for e in exceptions {
							tr {
								th scope="row" { (e.resource_kind.replace('_', " ")) " " (e.resource_id) }
								td data-label="Rule" { code { (e.rule) } }
								td data-label="Reason" { (e.reason) }
								td {
									@if admin {
										@let url = format!(
											"{}/exceptions/{}/{}/{}/revoke",
											base(team), e.resource_kind, e.resource_id, e.rule
										);
										button type="button" class=(button_class(Variant::Ghost, Size::Sm))
											"data-on:click"=(post_to(&url)) { "Remove" }
									}
								}
							}
						}
					}
				}
			}
		}
	})
}

#[derive(Deserialize)]
struct PageQuery {
	edit: Option<String>,
}

async fn page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Query(q): Query<PageQuery>,
) -> Result<Markup, Response> {
	let team = ctx.team.id;
	let view = service::view(&s, ctx.user.id, team)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let editing = q
		.edit
		.as_deref()
		.and_then(Rule::parse)
		.filter(|_| view.can_edit || view.is_instance_admin)
		.and_then(|rule| view.rules.iter().find(|r| r.rule == rule));
	let content = html! {
		(rules_card(team, &view))
		@if let Some(row) = editing { (edit_card(team, &view, row)) }
		(violations_card(team, &view))
		(exceptions_card(team, view.is_instance_admin, &view.exceptions))
	};
	let (title, lede) = head(&ctx);
	Ok(app_page(
		&ctx,
		title,
		&settings_crumbs(&ctx, title),
		&settings_body_with(title, &lede, None, &content),
	))
}

fn done(cookies: &Cookies, team: TeamId, message: &str) -> Response {
	shell::flash(cookies, Tone::Success, message);
	sse::redirect(&base(team)).into_response()
}

async fn save(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	Path((_, rule, layer)): Path<(TeamId, String, String)>,
	ReadSignals(sig): ReadSignals<HashMap<String, Value>>,
) -> Response {
	let Some(rule) = Rule::parse(&rule) else {
		return error::action(&ServerError::NotFound);
	};
	let prefix = if layer == Layer::Instance.key() {
		"i"
	} else {
		"t"
	};
	let setting = Setting {
		enabled: matches!(sig.get(&format!("{prefix}_on")), Some(Value::Bool(true))),
		allowed: sig
			.get(&format!("{prefix}_list"))
			.and_then(Value::as_str)
			.unwrap_or_default()
			.split([',', '\n', ' ', '\t', '\r'])
			.filter(|w| !w.is_empty())
			.map(str::to_owned)
			.collect(),
	};
	let saved = if layer == Layer::Instance.key() {
		service::set_instance(&s, ctx.user.id, rule, setting).await
	} else {
		service::set_team(&s, ctx.user.id, ctx.team.id, rule, setting).await
	};
	match saved {
		Ok(()) => done(&cookies, ctx.team.id, "Policy saved."),
		Err(e) => error::action(&e),
	}
}

fn target(kind: &str, id: i64, rule: &str) -> Result<(Resource, Rule), ServerError> {
	let (Some(kind), Some(rule)) = (kind_of(kind), Rule::parse(rule)) else {
		return Err(ServerError::NotFound);
	};
	Ok((Resource::new(kind, id), rule))
}

#[derive(Deserialize)]
struct Row {
	n: usize,
}

async fn grant(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	Path((_, kind, id, rule)): Path<(TeamId, String, i64, String)>,
	Query(row): Query<Row>,
	ReadSignals(sig): ReadSignals<HashMap<String, Value>>,
) -> Response {
	let reason = sig
		.get(&format!("x{}", row.n))
		.and_then(Value::as_str)
		.unwrap_or_default();
	let granted = match target(&kind, id, &rule) {
		Ok((resource, rule)) => {
			service::grant(&s, ctx.user.id, ctx.team.id, resource, rule, reason).await
		}
		Err(e) => Err(e),
	};
	match granted {
		Ok(()) => done(&cookies, ctx.team.id, "Exception added."),
		Err(e) => error::action(&e),
	}
}

async fn revoke(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	Path((_, kind, id, rule)): Path<(TeamId, String, i64, String)>,
) -> Response {
	let revoked = match target(&kind, id, &rule) {
		Ok((resource, rule)) => service::revoke(&s, ctx.user.id, ctx.team.id, resource, rule).await,
		Err(e) => Err(e),
	};
	match revoked {
		Ok(()) => done(&cookies, ctx.team.id, "Exception removed."),
		Err(e) => error::action(&e),
	}
}

#[cfg(test)]
mod tests {
	use axum::http::StatusCode;

	use crate::testing::{assert_contains, get_html, page_main, ui_session};
	use crate::tests::{PgPool, app, db_test};

	#[db_test(migrator = "podkit_core::db::MIGRATOR")]
	async fn policies_lists_every_rule_for_members_only(db: PgPool) {
		let app = app(db).await;
		let (alice, team) = ui_session(&app, "alice").await;
		let (bob, _) = ui_session(&app, "bob").await;
		let url = format!("/teams/{team}/settings/policies?edit=allowed_registries");
		let (status, _, body) = get_html(&app, &url, Some(&alice)).await;
		assert_eq!(status, StatusCode::OK, "{url}");
		let main = page_main(&body);
		for rule in podkit_core::policies::Rule::ALL {
			assert_contains(main, rule.key());
		}
		assert_contains(main, "settings/policies/rules/allowed_registries/team");

		let (status, _, _) = get_html(&app, &url, Some(&bob)).await;
		assert_eq!(status, StatusCode::NOT_FOUND, "another team's {url}");
	}
}
