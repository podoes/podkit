//! The Previews page of an application cloned from a repository: the settings (a form with the
//! save bar, posted to the Git page's route) and the list of previews with a button to remove
//! one.
//!
//! Everything is read and written through `previews::service`, which authorizes and scopes.
//! The card says what a preview gets, in one screen: a fresh empty database, only the
//! variables marked "available to previews", caps lower than production.

use crate::fmt;
use axum::Router;
use axum::extract::{Path, State};
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use chadcn::{Attributes, Label};
use chadcn_components::button::{Button, Size};
use chadcn_components::disclosure::Disclosure;
use chadcn_components::field::{Input, SelectField};
use maud::Render;
use maud::{Markup, html};
use serde_json::{Value, json};

use super::chrome::dot;
use crate::components::{
	Status as Shape, Tone, badge, copy_field, empty_state, save_bar, soon_tag, table,
};
use crate::error;
use crate::extract::TeamCtx;
use crate::sse::js_string;
use podkit_core::applications::SourceKind;
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::ids::{ApplicationId, PreviewId, ProjectId, TeamId};
use podkit_core::previews::service::{self, View};
use podkit_core::previews::{PREVIEW_USER, Preview, Settings, State as PreviewState};
use podkit_core::state::AppState;

use super::{
	AppPath, Tab, app_url, bleed_card, forbid_unless_allowed, load, page, switch_row, titled,
	toast_ok,
};

const HELP: &str = "cn-help";

pub fn router() -> Router<AppState> {
	Router::new().route(
		"/teams/{team_id}/projects/{project_id}/apps/{app_id}/previews",
		get(previews_page),
	)
}

/// The signals of the previews fields; the save bar watches all of them.
const FIELDS: &[&str] = &[
	"pv_enabled",
	"pv_command",
	"pv_max",
	"pv_ttl",
	"pv_mem",
	"pv_cpu",
	"pv_fork",
	"pv_domain",
	"pv_provider",
];

/// The fields' starting values.
fn signals(s: &Settings) -> Value {
	json!({
		"pv_enabled": s.enabled,
		"pv_command": s.command,
		"pv_max": s.max_concurrent.to_string(),
		"pv_ttl": s.ttl_days.to_string(),
		"pv_mem": s.memory_limit_mb.map(|n| n.to_string()).unwrap_or_default(),
		"pv_cpu": s.cpu_limit.map(|n| n.to_string()).unwrap_or_default(),
		"pv_fork": s.fork_variables,
		"pv_domain": s.wildcard_domain.clone().unwrap_or_default(),
		"pv_provider": s.dns_provider_id.map(|p| p.to_string()).unwrap_or_default(),
	})
}

fn number_field(label: &str, signal: &str, help: &str, placeholder: &str) -> Markup {
	Input::new(Label(label), signal)
		.autocomplete("off")
		.placeholder(placeholder)
		.help(help)
		.attr("inputmode", "decimal")
		.attr("enterkeyhint", "done")
		.attr("data-bind", signal)
		.render()
}

/// The wildcard domain and the DNS provider that proves its certificate.
fn wildcard_fields(view: &View) -> Markup {
	let providers: Vec<(String, String)> = view
		.providers
		.iter()
		.map(|p| {
			(
				p.id.to_string(),
				format!("{} ({})", p.name, p.zones.join(", ")),
			)
		})
		.collect();
	let provider = providers.iter().fold(
		SelectField::new(Label("DNS provider"), "pv_provider")
			.option("", "None")
			.help(html! {
				"Proves the wildcard certificate over DNS-01. Its zones must hold the domain. "
				a class="underline" href=(crate::pages::dns_providers::url(view.team)) { "DNS providers" }
			})
			.attr("data-bind", "pv_provider"),
		|select, (id, text)| select.option(id, text),
	);
	html! {
		div class="ui-pair" {
			(Input::new(Label("Wildcard domain"), "pv_domain")
				.autocomplete("off")
				.placeholder("preview.example.com")
				.help("Empty: previews answer at their generated address over plain HTTP. With a domain, each is served at pr-<number>-<name>.<domain> over HTTPS, all under one wildcard certificate, so opening pull requests orders none. Point *.<domain> at this server in DNS.")
				.class("font-mono")
				.attr("autocapitalize", "none")
				.attr("autocorrect", "off")
				.attr("spellcheck", "false")
				.attr("data-bind", "pv_domain"))
			(provider)
		}
	}
}

fn fields(view: &View) -> Markup {
	let command = Input::new(Label("After it starts, run"), "pv_command")
		.autocomplete("off")
		.placeholder("npm run migrate && npm run seed")
		.help("Runs once inside the preview, for migrations and seed data. The preview's database starts empty, so this is how it gets its tables.")
		.attr("maxlength", 500)
		.attr("autocapitalize", "none")
		.attr("autocorrect", "off")
		.attr("spellcheck", "false")
		.attr("data-bind", "pv_command");
	let limits = html! {
		div class="flex flex-col gap-4" {
			(command)
			(number_field("Open previews at most", "pv_max", "More pull requests wait for a free place.", "3"))
			div class="ui-pair" {
				(number_field("Memory (MB)", "pv_mem", "Empty: half of this application's limit, or 512.", "512"))
				(number_field("CPU cores", "pv_cpu", "Empty: half of this application's limit, or 0.5.", "0.5"))
			}
			(switch_row("pv-fork", "pv_fork", "Give approved pull requests from forks the preview variables too", Some("Off: a fork gets no variables at all. Either way a fork waits until someone with write access comments /preview."), false))
		}
	};
	html! {
		(switch_row("pv-enabled", "pv_enabled", "A preview environment for each pull request", Some("Each pull request gets its own copy of this application at pr-<number>-<name>, with a fresh empty database. podkit comments the link on the pull request and removes everything when it closes."), false))
		div class="flex flex-col gap-4" "data-show"="$pv_enabled" {
			(wildcard_fields(view))
			(number_field("Delete previews: when the pull request closes, or after this many idle days", "pv_ttl", "A preview with no new commit for this long is removed too.", "7"))
			(SelectField::new(Label("Databases for previews"), "pv_databases")
				.disabled(true)
				.option("", "A fresh, empty database")
				.help(html! { "Copying another environment's schema is coming later. " (soon_tag()) }))
			(Disclosure::new(Label("Commands and limits"), limits))
		}
	}
}

fn summary(view: &View) -> Markup {
	let s = &view.settings;
	html! {
		p class="text-sm" {
			@if s.enabled {
				"On: up to " (s.max_concurrent) " open previews, removed after " (s.ttl_days) " idle days."
			} @else {
				"Off."
			}
		}
	}
}

/// The settings card; for someone who may edit it, a form that posts to `base`, the Git
/// page's route.
fn settings_card(base: &str, view: &View, can_edit: bool) -> Markup {
	let edit = can_edit && view.has_provider;
	let body = titled(
		"Previews",
		None,
		html! {
			div class="flex flex-col gap-4" {
				@if !view.has_provider {
					p class="text-sm text-muted-foreground" {
						"This application is not cloned through a git provider, so podkit can't see pull requests or comment on them."
					}
				} @else if can_edit {
					(fields(view))
					p class=(HELP) {
						"Only variables marked \u{201c}available to previews\u{201d} on the Variables page are copied"
						@if view.shared_variables > 0 { " (" (view.shared_variables) " now)" }
						". Previews never join your networks."
					}
				} @else {
					(summary(view))
				}
			}
		},
	);
	if !edit {
		return body;
	}
	let mut signals = signals(&view.settings);
	signals["_error"] = json!("");
	let save = format!("evt.preventDefault(); @post({})", js_string(base));
	html! {
		form class="flex flex-col gap-6" "data-signals"=(signals.to_string()) method="post" "data-on:submit"=(save) {
			(body)
			(save_bar(FIELDS))
		}
	}
}

async fn previews_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app)): AppPath,
) -> Result<Markup, Response> {
	forbid_unless_allowed(&ctx, Tab::Previews)?;
	let (project, app) = load(&s, &ctx, project, app).await?;
	if app.source_kind != SourceKind::Git {
		let content = super::git_tab::no_repository(
			&app_url(ctx.team.id, project.id, app.id),
			"are no pull requests to preview",
		);
		return Ok(page(&s, &ctx, &project, &app, Tab::Previews, &content).await);
	}
	let view = service::get(&s, ctx.user.id, ctx.team.id, project.id, app.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let base = app_url(ctx.team.id, project.id, app.id) + "/git";
	let content = html! {
		(settings_card(&base, &view, ctx.perms.can(Action::Update, Resource::Application)))
		@if view.has_provider || !view.previews.is_empty() {
			(list_card(&base, &view.previews, Rights::of(&ctx)))
		}
	};
	Ok(page(&s, &ctx, &project, &app, Tab::Previews, &content).await)
}

fn shape(state: PreviewState) -> Shape {
	match state {
		PreviewState::Ready => Shape::Running,
		PreviewState::Building | PreviewState::Queued => Shape::Building,
		PreviewState::Failed => Shape::Failed,
		PreviewState::AwaitingApproval | PreviewState::Limited => Shape::Pending,
		PreviewState::Removing => Shape::Stopped,
	}
}

/// Only a link podkit itself made is shown as one.
fn safe_link(url: &str) -> Option<&str> {
	(url.starts_with("http://") || url.starts_with("https://")).then_some(url)
}

/// What the member looking at the list may do with a preview.
#[derive(Debug, Clone, Copy)]
pub struct Rights {
	pub remove: bool,
	pub reveal: bool,
}

impl Rights {
	fn of(ctx: &TeamCtx) -> Self {
		Self {
			remove: ctx.perms.can(Action::Delete, Resource::Application),
			reveal: ctx.perms.can(Action::Update, Resource::Application),
		}
	}
}

/// The login of a fork's preview: who it is for, and the button that shows its password.
fn login(base: &str, p: &Preview, can_reveal: bool) -> Markup {
	let show = format!(
		"@post({})",
		js_string(&format!("{base}/previews/{}/password", p.id))
	);
	html! {
		div id={ "preview-secret-" (p.id) } class="flex flex-col items-start gap-2" {
			span class="text-muted-foreground" { "Sign in as " code { (PREVIEW_USER) } }
			@if can_reveal {
				(Button::new("Show password").size(Size::Small).attr("data-on:click", &show))
			}
		}
	}
}

/// The previews card. Its id is what the handlers patch.
pub fn list_card(base: &str, previews: &[Preview], rights: Rights) -> Markup {
	let rows: Vec<Vec<Markup>> = previews
		.iter()
		.map(|p| {
			vec![
				html! {
					span class="flex min-w-0 flex-col gap-1" {
						span class="font-medium" { "#" (p.number) }
						@if !p.title.is_empty() { span class="text-muted-foreground break-words" { (p.title) } }
					}
				},
				html! {
					@if let Some(url) = safe_link(&p.url) {
						a class="break-all underline" href=(url) target="_blank" rel="noopener noreferrer" { (url) }
					}
					@if p.has_password { (login(base, p, rights.reveal)) }
				},
				html! {
					span class="flex flex-col gap-1" {
						span class="flex flex-wrap items-center gap-2" {
							(dot(shape(p.state()), p.state().label()))
							@if p.from_fork { (badge(Tone::Warning, "Fork")) }
						}
						@if !p.detail.is_empty() { span class="text-muted-foreground break-words" { (p.detail) } }
					}
				},
				html! { time datetime=(fmt::utc(p.last_activity_at)) { (fmt::utc(p.last_activity_at)) } },
				html! {
					@if rights.remove && p.state() != PreviewState::Removing {
						(Button::new("Remove")
							.size(Size::Small)
							.attr("data-on:click", format!("@post({})", js_string(&format!("{base}/previews/{}/remove", p.id)))))
					}
				},
			]
		})
		.collect();
	html! {
		div id="previews-list" {
			(bleed_card("Open previews", html! {
				@if rows.is_empty() {
					(empty_state("git-branch", "No previews", Some("Open a pull request against this repository and its preview shows up here."), None))
				} @else {
					div class="ui-card-table" {
						(table("previews-table", "Open previews", &["Pull request", "URL", "Status", "Updated", ""], &rows))
					}
				}
			})
			.description("Pull requests that have a preview, or are waiting for one."))
		}
	}
}

pub async fn remove(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app, preview)): Path<(TeamId, ProjectId, ApplicationId, PreviewId)>,
) -> Response {
	let result = async {
		service::remove(&s, ctx.user.id, ctx.team.id, project, app, preview).await?;
		service::get(&s, ctx.user.id, ctx.team.id, project, app).await
	}
	.await;
	match result {
		Ok(view) => {
			let base = app_url(ctx.team.id, project, app) + "/git";
			crate::sse::patch(&list_card(&base, &view.previews, Rights::of(&ctx)))
				.and(toast_ok("Preview is being removed"))
				.into_response()
		}
		Err(e) => error::action(&e),
	}
}

/// The password of a fork preview's login, patched over its button and not to be stored.
pub async fn reveal(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app, preview)): Path<(TeamId, ProjectId, ApplicationId, PreviewId)>,
) -> Response {
	let found = service::reveal_password(&s, ctx.user.id, ctx.team.id, project, app, preview).await;
	match found {
		Ok(password) => {
			let shown = html! {
				div id={ "preview-secret-" (preview) } class="flex flex-col items-start gap-2" {
					span class="text-muted-foreground" { "Sign in as " code { (PREVIEW_USER) } }
					(copy_field(&format!("preview-password-{preview}"), "Password", &password))
				}
			};
			let mut response = crate::sse::patch(&shown).into_response();
			response
				.headers_mut()
				.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
			response
		}
		Err(e) => error::action(&e),
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use time::OffsetDateTime;

	fn preview(state: &str) -> Preview {
		Preview {
			id: PreviewId(9),
			team_id: TeamId(1),
			project_id: ProjectId(1),
			application_id: ApplicationId(1),
			number: 4,
			title: "<script>alert(1)</script>".to_owned(),
			head_sha: "abc".to_owned(),
			head_ref: "x".to_owned(),
			head_repo: "o/r".to_owned(),
			from_fork: true,
			has_password: false,
			approved: false,
			approved_sha: String::new(),
			state: state.to_owned(),
			detail: "<img src=x>".to_owned(),
			environment_id: None,
			preview_application_id: None,
			url: "javascript:alert(1)".to_owned(),
			comment_id: None,
			last_activity_at: OffsetDateTime::now_utc(),
			created_at: OffsetDateTime::now_utc(),
		}
	}

	const ALL: Rights = Rights {
		remove: true,
		reveal: true,
	};
	const NONE: Rights = Rights {
		remove: false,
		reveal: false,
	};

	#[test]
	fn a_fork_preview_names_its_login_and_shows_the_password_only_on_request() {
		let mut fork = preview("ready");
		fork.has_password = true;
		let shown = list_card("/b", std::slice::from_ref(&fork), ALL).into_string();
		assert!(shown.contains("/b/previews/9/password"), "{shown}");
		let hidden = list_card("/b", &[fork], NONE).into_string();
		assert!(!hidden.contains("/password"), "{hidden}");
		assert!(hidden.contains("Sign in as"), "{hidden}");
	}

	#[test]
	fn previews_card_escapes_text_and_refuses_script_links() {
		let html = list_card("/b", &[preview("ready")], ALL).into_string();
		assert!(
			!html.contains("<script>") && !html.contains("<img"),
			"{html}"
		);
		assert!(html.contains("&lt;script&gt;"), "{html}");
		assert!(!html.contains("javascript:"), "{html}");
		assert!(html.contains("/b/previews/9/remove"), "{html}");
	}

	#[test]
	fn previews_card_has_no_remove_button_without_the_right_or_while_removing() {
		let html = list_card("/b", &[preview("ready")], NONE).into_string();
		assert!(!html.contains("/remove"), "{html}");
		let html = list_card("/b", &[preview("removing")], ALL).into_string();
		assert!(!html.contains("/remove"), "{html}");
	}

	#[test]
	fn previews_signals_cover_every_field_the_save_bar_watches() {
		let map = signals(&Settings::default());
		for field in FIELDS {
			assert!(map.get(*field).is_some(), "{field}");
		}
		assert_eq!(
			map.as_object().map_or(0, serde_json::Map::len),
			FIELDS.len()
		);
		assert_eq!(map["pv_max"], "3");
		assert_eq!(map["pv_ttl"], "7");
	}

	#[test]
	fn previews_card_offers_the_wildcard_domain_and_the_teams_providers() {
		let provider = crate::testing::dns_provider(7, "<b>edge</b>", "example.com");
		let settings = Settings {
			enabled: true,
			wildcard_domain: Some("preview.example.com".to_owned()),
			dns_provider_id: Some(provider.id),
			..Settings::default()
		};
		let map = signals(&settings);
		assert_eq!(map["pv_domain"], "preview.example.com");
		assert_eq!(map["pv_provider"], "7");
		let view = View {
			settings,
			previews: Vec::new(),
			has_provider: true,
			shared_variables: 0,
			providers: vec![provider],
			team: TeamId(1),
		};
		let html = settings_card("/b", &view, true).into_string();
		assert!(html.contains(r#"data-bind="pv_domain""#), "{html}");
		assert!(html.contains(r#"data-bind="pv_provider""#), "{html}");
		assert!(
			html.contains(r#"<option value="7">&lt;b&gt;edge&lt;/b&gt; (example.com)</option>"#),
			"{html}"
		);
		assert!(html.contains("/teams/1/dns-providers"), "{html}");
	}
}
