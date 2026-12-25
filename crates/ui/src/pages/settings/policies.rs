//! Settings → Policies: the guardrail rules, what breaks them and the exceptions. The core
//! service decides who may do what, so a forged request changes nothing.

use std::collections::HashMap;

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chadcn::{Attributes, Label};
use chadcn_components::button::{Button, Size, Variant};
use chadcn_components::card::Card;
use chadcn_components::choice::Switch;
use chadcn_components::field::{Input, TextArea};
use datastar::axum::ReadSignals;
use maud::{Markup, Render, html};
use serde::Deserialize;
use serde_json::{Value, json};
use tower_cookies::Cookies;

use super::frame::{head, settings_body_with, settings_crumbs};
use crate::act;
use crate::components::{BannerKind, Tone, badge, notice, signal_error, table};
use crate::extract::TeamCtx;
use crate::layout::app_page;
use crate::{error, shell, sse};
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
	let rows: Vec<Vec<Markup>> = view
		.rules
		.iter()
		.map(|row| {
			let instance = on(row.instance.as_ref());
			let key = row.rule.key();
			vec![
				html! {
					div class="ui-rule" {
						code { (key) }
						small { (row.description) }
						@if let Some(list) = list_of(row) { small { (list) } }
					}
				},
				if instance {
					badge(Tone::Warning, "Instance")
				} else {
					badge(Tone::Neutral, "Team")
				},
				if instance || on(row.team.as_ref()) {
					badge(Tone::Success, "On")
				} else {
					badge(Tone::Neutral, "Off")
				},
				html! {
					@if can_edit {
						(Button::link("Edit", &format!("{}?edit={key}", base(team)))
							.variant(Variant::Ghost)
							.size(Size::Small)
							.attr("aria-label", format_args!("Edit {key}")))
					}
				},
			]
		})
		.collect();
	Card::new()
		.title("Rules")
		.body(table(
			"policy-rules",
			"Policy rules",
			&["Rule", "Scope", "State", ""],
			&rows,
		))
		.render()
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
		form class="flex flex-col gap-4" data-signals=(signals.to_string()) method="post" "data-on:submit"=(act::submit(&url)) {
			(Switch::new(Label(label), &id).attr("data-bind", format_args!("{prefix}_on")))
			@if row.takes_list {
				(TextArea::new(Label("Allowed hosts, one per line"), &format!("{id}-list"))
					.rows(5)
					.attr("spellcheck", "false")
					.class("font-mono")
					.attr("data-bind", format_args!("{prefix}_list")))
			}
			div class="flex justify-end" { (Button::new("Save").variant(Variant::Primary).submit()) }
		}
	}
}

fn edit_card(team: TeamId, view: &View, row: &RuleView) -> Markup {
	Card::new()
		.title(&format!("Edit {}", row.rule.key()))
		.description(row.description)
		.body(html! {
			div class="flex flex-col gap-6" {
				@if view.can_edit {
					@if on(row.instance.as_ref()) {
						p class="cn-help" { "The instance turns this on. A team can only tighten it." }
					}
					(edit_form(team, row, Layer::Team))
				}
				@if view.is_instance_admin { (edit_form(team, row, Layer::Instance)) }
				(signal_error("_error"))
			}
		})
		.render()
}

/// Where a broken resource is, for the kinds that have a page of their own.
fn resource_url(team: TeamId, broken: &Broken) -> Option<String> {
	let section = match broken.kind {
		Kind::Application => "apps",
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
	Card::new()
		.title("Violations")
		.description(
			"Each of these keeps running. Its next deploy is refused until it follows the rule.",
		)
		.body(html! {
			@if view.violations.is_empty() { p class="cn-help" { "Nothing breaks a rule." } }
			div class="flex flex-col gap-4" {
				@for (n, broken) in view.violations.iter().enumerate() {
					div class="flex flex-col gap-2" {
						(violation(team, broken))
						@if view.is_instance_admin { (grant_form(team, n, broken)) }
					}
				}
			}
		})
		.render()
}

fn violation(team: TeamId, broken: &Broken) -> Markup {
	let what = broken.kind.key().replace('_', " ");
	let open = resource_url(team, broken).map(|url| {
		Button::link(&format!("Open {}", broken.name), &url)
			.size(Size::Small)
			.render()
	});
	notice(
		BannerKind::Error,
		&html! {
			p { strong { "Can't deploy the " (what) " " (broken.name) } }
			p {
				"Blocked by " (broken.layer.key()) " policy " strong { (broken.rule.key()) }
				": " (broken.reason)
			}
		},
		open.as_ref(),
	)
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
		form class="flex flex-wrap items-end gap-3" data-signals=(json!({ &signal: "" }).to_string())
			method="post" "data-on:submit"=(act::submit(&url)) {
			(Input::new(Label("Reason for an exception"), &format!("policy-reason-{n}"))
				.required()
				.autocomplete("off")
				.attr("maxlength", 500)
				.attr("data-bind", &signal))
			(Button::new("Add exception").submit())
		}
	}
}

fn exceptions_card(team: TeamId, admin: bool, exceptions: &[Exception]) -> Markup {
	let rows: Vec<Vec<Markup>> = exceptions
		.iter()
		.map(|e| {
			let url = format!(
				"{}/exceptions/{}/{}/{}/revoke",
				base(team),
				e.resource_kind,
				e.resource_id,
				e.rule
			);
			vec![
				html! { (e.resource_kind.replace('_', " ")) " " (e.resource_id) },
				html! { code { (e.rule) } },
				html! { (e.reason) },
				html! {
					@if admin {
						(Button::new("Remove").variant(Variant::Ghost).size(Size::Small)
							.attr("data-on:click", act::post(&url)))
					}
				},
			]
		})
		.collect();
	Card::new()
		.title("Exceptions")
		.description("A rule lifted for one resource by the podkit admin.")
		.body(html! {
			@if rows.is_empty() {
				p class="cn-help" { "There are none." }
			} @else {
				(table("policy-exceptions", "Policy exceptions", &["Resource", "Rule", "Reason", ""], &rows))
			}
		})
		.render()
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

	use podkit_core::ids::TeamId;
	use podkit_core::policies::service::Broken;
	use podkit_core::policies::{Kind, Layer, Rule};

	use crate::testing::{assert_contains, get_html, page_main, ui_session};
	use crate::tests::route_table::paths;
	use crate::tests::{PgPool, app, db_test};

	#[db_test(migrator = "podkit_core::db::MIGRATOR")]
	async fn policies_a_violation_links_to_a_page_that_exists(db: PgPool) {
		let routes = paths(&app(db).await);
		for (kind, param) in [
			(Kind::Application, "app_id"),
			(Kind::Database, "database_id"),
			(Kind::Stack, "stack_id"),
		] {
			let broken = Broken {
				kind,
				id: 9,
				name: "x".to_owned(),
				project_id: Some(8),
				rule: Rule::AllowedRegistries,
				layer: Layer::Team,
				reason: String::new(),
			};
			let route = super::resource_url(TeamId(7), &broken)
				.unwrap()
				.replace("/9", &format!("/{{{param}}}"))
				.replace("/8", "/{project_id}")
				.replace("/7", "/{team_id}");
			assert!(routes.contains(&route), "{route}");
		}
	}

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
