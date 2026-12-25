//! Settings → Authentication: how people sign in to this team's podkit. The team policy "require
//! two-step verification for members" (with a grace period), the team's own identity providers,
//! and, for the instance administrator, the providers of the whole instance.
//!
//! A provider is `OpenID` Connect (Authentik, Keycloak, Authelia, Google, Microsoft, Dex ...) or
//! GitHub. The client secret is write-only: it is encrypted on its way in and the page never
//! shows it (an edit that leaves the field empty keeps it). Signing in through a provider may
//! create the account (just in time) only when the registration policy lets accounts be created;
//! it never links an existing account on the email alone.
//!
//! The handlers call the `sso` and `two_factor` services only; who may do what is decided there.

use crate::fmt;
use axum::Router;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chadcn::{Attributes, Label};
use chadcn_components::button::{Button, Variant};
use chadcn_components::card::Card;
use chadcn_components::choice::{Checkbox, Switch};
use chadcn_components::disclosure::Disclosure;
use chadcn_components::field::{
	Input as TextInput, InputKind, PasswordField, SelectField, TextArea,
};
use chadcn_components::icon as glyphs;
use datastar::axum::ReadSignals;
use maud::{Markup, Render, html};
use serde::Deserialize;
use serde_json::{Value, json};
use tower_cookies::Cookies;

use super::frame::{settings_body, settings_crumbs};
use crate::components::{
	Tone, badge, copy_field, glyph, later_controls, later_table, save_bar, save_bar_saved, soon_tag,
};
use crate::extract::TeamCtx;
use crate::layout::{app_page, form_error};
use crate::sse::{self, js_string};
use crate::{error, shell};
use podkit_core::auth::origin::external_base;
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::error::{AppResult, ServerError};
use podkit_core::ids::{AuthProviderId, TeamId};
use podkit_core::sso::domains::{self, Domain, Pending};
use podkit_core::sso::providers::{self, Input, Kind, Provider, Scope};
use podkit_core::sso::signin::redirect_uri;
use podkit_core::state::AppState;
use podkit_core::two_factor::policy;

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/teams/{team_id}/settings/authentication", get(page))
		.route(
			"/teams/{team_id}/settings/authentication/policy",
			post(save_policy),
		)
		.route(
			"/teams/{team_id}/settings/authentication/{scope}/providers",
			post(create),
		)
		.route(
			"/teams/{team_id}/settings/authentication/{scope}/providers/{provider_id}",
			get(edit_page).post(update),
		)
		.route(
			"/teams/{team_id}/settings/authentication/{scope}/providers/{provider_id}/delete",
			post(delete),
		)
		.route(
			"/teams/{team_id}/settings/authentication/domains/{provider_id}/{domain}/approve",
			post(approve_domain),
		)
}

fn base(team: TeamId) -> String {
	format!("/teams/{team}/settings/authentication")
}

/// The path segment of a scope, and back. Anything else is a page that does not exist.
fn scope_of(ctx: &TeamCtx, segment: &str) -> Result<Scope, ServerError> {
	match segment {
		"team" => Ok(Scope::Team(ctx.team.id)),
		"instance" => Ok(Scope::Instance),
		_ => Err(ServerError::NotFound),
	}
}

fn segment(scope: Scope) -> &'static str {
	match scope {
		Scope::Team(_) => "team",
		Scope::Instance => "instance",
	}
}

// --- the page ------------------------------------------------------------------------

fn policy_card(
	ctx: &TeamCtx,
	policy: &policy::Policy,
	without: &[String],
	can_edit: bool,
) -> Markup {
	let save = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{}/policy", base(ctx.team.id)))
	);
	let body = html! {
		@if can_edit {
			form class="flex flex-col gap-4" method="post" "data-on:submit"=(save) {
				(Switch::new(Label("Require two-step verification for members"), "require")
					.id("p-require")
					.help("A member needs an authenticator app or a passkey. Until they have one they can reach only their own Account pages.")
					.flag("data-bind:require"))
				(TextInput::new(Label("Grace period (days)"), "grace")
					.id("p-grace")
					.kind(InputKind::Number)
					.required()
					.help("How long members have to set it up after you switch it on. 0 shuts them out at once.")
					.class("max-w-32")
					.attr("min", 0)
					.attr("max", policy::MAX_GRACE_DAYS)
					.attr("inputmode", "numeric")
					.flag("data-bind:grace"))
				(status_line(policy, without))
				(save_bar(&["require", "grace"]))
			}
		} @else {
			p class="text-sm" { @if policy.required { "Required for members of this team." } @else { "Not required." } }
			(status_line(policy, without))
			p class="mt-2 text-sm text-muted-foreground" { "Only people who can update the team may change it." }
		}
	};
	Card::new()
		.title("Two-step verification")
		.description("Ask every member of this team for a second step when they sign in.")
		.body(body)
		.render()
}

fn status_line(policy: &policy::Policy, without: &[String]) -> Markup {
	html! {
		@if policy.required {
			p class="text-sm text-muted-foreground" {
				@if without.is_empty() {
					"Every member has a second step."
				} @else {
					(without.len()) " of the members have none yet: " (without.join(", ")) "."
				}
				@if let Some(deadline) = policy.deadline {
					" Their time runs out " (fmt::utc(deadline)) "."
				}
			}
		}
	}
}

fn provider_list(
	ctx: &TeamCtx,
	scope: Scope,
	list: &[Provider],
	title: &str,
	text: &str,
	add: &Markup,
) -> Markup {
	let base = base(ctx.team.id);
	let adding = if matches!(scope, Scope::Instance) {
		"Add an instance provider"
	} else {
		"Add a team provider"
	};
	let body = html! {
		div class="flex flex-col gap-4" {
		@if list.is_empty() {
			p class="cn-help" { "No providers yet." }
		} @else {
			ul class="ui-sec-list" aria-label=(title) {
				@for p in list {
					li class="ui-sec-item" {
						div class="ui-sec-main" {
							b { (p.name) }
							small class="cn-help" { (p.kind.label()) @if let Some(issuer) = &p.issuer { " · " (issuer) } }
						}
						div class="ui-actions" {
							@if !p.enabled { (badge(Tone::Warning, "Off")) }
							(Button::link("Edit", &format!("{base}/{}/providers/{}", segment(scope), p.id)))
						}
					}
				}
			}
		}
		// Open when there is nothing to show yet, so the form is what the page offers.
		(Disclosure::new(Label(adding), add.clone()).open(list.is_empty()))
		}
	};
	Card::new()
		.title(title)
		.description(text)
		.body(body)
		.render()
}

/// The designed controls that nothing backs yet: requiring SSO and SCIM provisioning.
fn coming(ctx: &TeamCtx) -> Markup {
	let help = format!(
		"Members of {} will sign in through your provider only.",
		ctx.team.name
	);
	let require = later_controls(
		"require-sso",
		&Switch::new(
			Label("Require SSO for everyone except Owners"),
			"require-sso-switch",
		)
		.help(html! { (help) " " (soon_tag()) })
		.render(),
	);
	let scim = html! {
		div class="flex flex-col gap-4" {
		(later_table("SCIM tokens", &["Token", "Created", "Last sync"], "No SCIM tokens: this is not available yet."))
		(later_controls("scim", &html! {
			div {
				(Button::new("New SCIM token")

					.icon(glyph("key-round"))
					.trailing(soon_tag()))
			}
		}))
		}
	};
	html! {
		(Card::new().title("Require single sign-on").body(require))
		(Card::new()
			.title("SCIM provisioning")
			.description("Your identity provider will add and remove members here by itself.")
			.body(scim))
	}
}

/// The fields of the form, bound to signals `p_*`. `team` is the scope for the group mapping.
fn fields(scope: Scope, editing: bool) -> Markup {
	// Both the team's form and the instance's are on the page: ids are per scope.
	let id = |field: &str| format!("p-{field}-{}", segment(scope));
	html! {
		div class="ui-pair" {
			(SelectField::new(Label("Kind"), "p_kind")
				.id(&id("kind"))
				.option("oidc", "OpenID Connect")
				.option("github", "GitHub")
				.disabled(editing)
				.flag("data-bind:p_kind"))
			(text("Name", "p_name", &id("name"))
				.placeholder("Authentik")
				.required()
				.attr("maxlength", 60)
				.flag("data-bind:p_name"))
		}
		div class="ui-pair" {
			(text("Slug", "p_slug", &id("slug"))
				.placeholder("authentik")
				.required()
				.attr("maxlength", 40)
				.attr("pattern", "[a-z0-9\\-]+")
				.flag("data-bind:p_slug"))
			(text("Issuer URL (OpenID Connect) or GitHub Enterprise address", "p_issuer", &id("issuer"))
				.kind(InputKind::Url)
				.placeholder("https://auth.example.com/application/o/podkit/")
				.flag("data-bind:p_issuer"))
		}
		div class="ui-pair" {
			(text("Client ID", "p_client_id", &id("client-id"))
				.required()
				.flag("data-bind:p_client_id"))
			(PasswordField::new(Label("Client secret"), "p_secret")
				.id(&id("secret"))
				.new_password()
				.help("Write-only: podkit stores it encrypted and never shows it again.")
				.attr("placeholder", if editing { "Unchanged" } else { "" })
				.flag("data-bind:p_secret"))
		}
		(text("Scopes", "p_scopes", &id("scopes"))
			.placeholder("openid email profile")
			.flag("data-bind:p_scopes"))
		(Checkbox::new(Label("Create an account on first sign-in, when the instance's registration policy allows new accounts"), "p_jit")
			.id(&id("jit"))
			.flag("data-bind:p_jit"))
		@if matches!(scope, Scope::Instance) {
			(Checkbox::new(Label("Trust the provider's email even when it does not say it was verified (Microsoft)"), "p_unverified")
				.id(&id("unverified"))
				.flag("data-bind:p_unverified"))
		}
		@if matches!(scope, Scope::Team(_)) {
			(TextArea::new(Label("Email domains it may create accounts for (one per line)"), "p_domains")
				.id(&id("domains"))
				.rows(2)
				.help("A team provider creates an account only for an address on one of these domains, once the instance administrator approved the domain. Without one, it only signs in people who already have an account.")
				.class("font-mono text-sm")
				.attr("spellcheck", "false")
				.attr("autocapitalize", "none")
				.attr("autocorrect", "off")
				.attr("placeholder", "example.com")
				.flag("data-bind:p_domains"))
			div class="ui-pair" {
				(text("Groups claim", "p_claim", &id("claim"))
					.placeholder("groups")
					.flag("data-bind:p_claim"))
				(TextArea::new(Label("Group to role (one per line: group = Role)"), "p_groups")
					.id(&id("groups"))
					.rows(3)
					.class("font-mono text-sm")
					.attr("placeholder", "ops = Owner")
					.flag("data-bind:p_groups"))
			}
		}
		(Checkbox::new(Label("Show it on the sign-in page"), "p_enabled")
			.id(&id("enabled"))
			.flag("data-bind:p_enabled"))
	}
}

/// A one-line field of the provider form.
fn text<'a>(label: &'a str, name: &'a str, id: &'a str) -> TextInput<'a> {
	TextInput::new(Label(label), name)
		.id(id)
		.autocomplete("off")
}

/// Which of a team provider's domains the instance administrator approved.
fn domain_status(list: &[Domain]) -> Markup {
	if list.is_empty() {
		return html! {};
	}
	let body = html! {
		ul class="ui-sec-list" aria-label="Email domains" {
			@for d in list {
				li class="ui-sec-item" {
					div class="ui-sec-main" { code { (d.name) } }
					div class="ui-actions" {
						@if d.approved { (badge(Tone::Success, "Approved")) } @else { (badge(Tone::Warning, "Waiting for approval")) }
					}
				}
			}
		}
	};
	Card::new()
		.title("Email domains")
		.description(
			"A domain waits for the instance administrator before this provider may create accounts on it.",
		)
		.body(body)
		.render()
}

/// The instance administrator's queue of domains to approve.
fn approvals(ctx: &TeamCtx, pending: &[Pending]) -> Markup {
	if pending.is_empty() {
		return html! {};
	}
	let b = base(ctx.team.id);
	let body = html! {
		ul class="ui-sec-list" aria-label="Domains waiting for approval" {
			@for p in pending {
				li class="ui-sec-item" {
					div class="ui-sec-main" {
						b { (p.domain) }
						small class="cn-help" { (p.provider) " · team " (p.team) }
					}
					div class="ui-actions" {
						(Button::new("Approve")
							.attr("data-on:click", format_args!("@post({})", js_string(&format!("{b}/domains/{}/{}/approve", p.provider_id, p.domain)))))
					}
				}
			}
		}
	};
	Card::new()
		.title("Domains waiting for approval")
		.description("Team providers may create accounts only for domains you approve. Approve one when you know the team owns the domain.")
		.body(body)
		.render()
}

fn signals_for(p: Option<&Provider>, groups: &str, domains: &str) -> Value {
	match p {
		Some(p) => json!({
			"p_kind": p.kind.as_str(), "p_name": p.name, "p_slug": p.slug,
			"p_issuer": p.issuer.clone().unwrap_or_default(), "p_client_id": p.client_id,
			"p_secret": "", "p_scopes": p.scopes, "p_jit": p.jit, "p_unverified": p.allow_unverified_email, "p_domains": domains,
			"p_claim": p.group_claim.clone().unwrap_or_default(), "p_groups": groups,
			"p_enabled": p.enabled, "_error": "",
		}),
		None => json!({
			"p_kind": "oidc", "p_name": "", "p_slug": "", "p_issuer": "", "p_client_id": "",
			"p_secret": "", "p_scopes": "openid email profile", "p_jit": true, "p_unverified": false, "p_domains": "",
			"p_claim": "", "p_groups": "", "p_enabled": true, "_error": "",
		}),
	}
}

fn add_form(ctx: &TeamCtx, scope: Scope) -> Markup {
	let post = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!(
			"{}/{}/providers",
			base(ctx.team.id),
			segment(scope)
		))
	);
	// The team's own form is the page's main action; the instance's is the quieter one.
	let variant = match scope {
		Scope::Team(_) => Variant::Primary,
		Scope::Instance => Variant::Secondary,
	};
	html! {
		// `method="post"` keeps the client secret out of the address bar if the form is sent
		// before the scripts run.
		form class="ui-pref-list" method="post" "data-on:submit"=(post) data-signals=(signals_for(None, "", "").to_string()) {
			p class="cn-help" { "Register podkit with the provider first; the redirect URL to give it is on the provider's page once you save." }
			(fields(scope, false))
			(form_error())
			div class="ui-actions justify-end" {
				(Button::new("Add provider")
					.variant(variant)
					.icon(glyphs::PLUS)
					.submit()
					.flag("data-indicator:_busy")
					.attr("data-attr:disabled", "$_busy"))
			}
		}
	}
}

async fn page(State(s): State<AppState>, ctx: TeamCtx) -> axum::response::Result<Markup, Response> {
	let result: AppResult<Markup> = async {
		let can_edit = ctx.perms.can(Action::Update, Resource::Team);
		let pol = policy::get(&s.db, ctx.user.id, ctx.team.id).await?;
		let without = if ctx.perms.can(Action::Read, Resource::Membership) && pol.required {
			policy::members_without(&s.db, ctx.user.id, ctx.team.id).await?
		} else {
			Vec::new()
		};
		let team_scope = Scope::Team(ctx.team.id);
		let team_providers = if can_edit { providers::list(&s.db, ctx.user.id, team_scope).await? } else { Vec::new() };
		let admin = podkit_core::quotas::service::is_instance_admin(&s.db, ctx.user.id).await?;
		let pending = if admin { domains::pending(&s.db, ctx.user.id).await? } else { Vec::new() };
		let instance_providers = if admin { providers::list(&s.db, ctx.user.id, Scope::Instance).await? } else { Vec::new() };

		let signals = json!({ "require": pol.required, "grace": pol.grace_days.to_string(), "_error": "" });
		let content = html! {
			div class="flex flex-col gap-6" data-signals=(signals.to_string()) {
				@if can_edit {
					(provider_list(&ctx, team_scope, &team_providers, "Team providers", "Members of this team can sign in with these. People who sign in through one join the team.", &add_form(&ctx, team_scope)))
				}
				(coming(&ctx))
				(policy_card(&ctx, &pol, &without, can_edit))
				@if admin {
					(provider_list(&ctx, Scope::Instance, &instance_providers, "Instance providers", "Offered on the sign-in page for everyone on this podkit. Only the administrator, the oldest account, manages them.", &add_form(&ctx, Scope::Instance)))
					(approvals(&ctx, &pending))
				}
			}
		};
		Ok(app_page(&ctx, "Single sign-on", &settings_crumbs(&ctx, "Single sign-on"), &settings_body(&ctx, &content)))
	}
	.await;
	result.map_err(|e| error::page(&ctx, &e))
}

async fn edit_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	headers: HeaderMap,
	Path((_, segment_name, id)): Path<(TeamId, String, AuthProviderId)>,
) -> axum::response::Result<Markup, Response> {
	let result: AppResult<Markup> = async {
		let scope = scope_of(&ctx, &segment_name)?;
		let p = providers::find(&s.db, ctx.user.id, scope, id).await?;
		let groups = match scope {
			Scope::Team(team) => providers::group_roles_text(&s.db, team, &p.group_roles).await?,
			Scope::Instance => String::new(),
		};
		let listed = domains::list(&s.db, p.id).await?;
		let domain_text = domains::text(&listed);
		let b = base(ctx.team.id);
		let save = format!("evt.preventDefault(); @post({})", js_string(&format!("{b}/{segment_name}/providers/{id}")));
		let delete = format!("@post({})", js_string(&format!("{b}/{segment_name}/providers/{id}/delete")));
		let redirect = redirect_uri(&s, &headers, p.id);
		let _ = external_base(&s.config, &headers);
		let content = html! {
			div class="flex flex-col gap-6" data-signals=(signals_for(Some(&p), &groups, &domain_text).to_string()) {
				(Card::new()
					.title("Redirect URL")
					.description("Give this to the provider as the redirect (callback) URL of the application you made for podkit.")
					.body(copy_field("sso-redirect", "Redirect URL", &redirect)))
				@if matches!(scope, Scope::Team(_)) {
					(domain_status(&listed))
				}
				form class="flex flex-col gap-6" method="post" "data-on:submit"=(save) {
					(Card::new()
						.title(&p.name)
						.description("Leave the client secret empty to keep the one podkit has.")
						.body(html! { div class="flex flex-col gap-4" { (fields(scope, true)) } }))
					(save_bar(&["p_name", "p_slug", "p_issuer", "p_client_id", "p_secret", "p_scopes", "p_jit", "p_unverified", "p_domains", "p_claim", "p_groups", "p_enabled"]))
				}
				(Card::new()
					.title("Remove this provider")
					.description("People who signed in through it can still sign in with their password. Accounts it created have none, so they would be locked out.")
					.footer(Button::new("Remove provider")
						.variant(Variant::DangerSolid)
						.icon(glyphs::TRASH)
						.attr("data-on:click", &delete)
						.render()))
			}
		};
		Ok(app_page(&ctx, "Single sign-on", &[("Settings", Some(format!("/teams/{}/settings", ctx.team.id))), ("Single sign-on", Some(b)), (&p.name, None)], &settings_body(&ctx, &content)))
	}
	.await;
	result.map_err(|e| error::page(&ctx, &e))
}

// --- actions -------------------------------------------------------------------------

#[derive(Deserialize, Default)]
#[serde(default)]
struct PolicySignals {
	require: bool,
	grace: String,
}

async fn save_policy(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	ReadSignals(sig): ReadSignals<PolicySignals>,
) -> Response {
	let result = async {
		let grace = sig.grace.trim().parse::<i32>().map_err(|_| {
			ServerError::Validation("The grace period is a number of days.".to_owned())
		})?;
		policy::set(&s.db, ctx.user.id, ctx.team.id, sig.require, grace).await
	}
	.await;
	match result {
		Ok(_) => {
			shell::flash(
				&cookies,
				Tone::Success,
				"Two-step verification policy saved.",
			);
			sse::signals(&json!({ "_error": "" }))
				.and(save_bar_saved())
				.and(sse::redirect(&base(ctx.team.id)))
				.into_response()
		}
		Err(e) => error::action(&e),
	}
}

#[derive(Deserialize, Default)]
#[serde(default)]
#[allow(clippy::struct_field_names)]
struct ProviderSignals {
	p_kind: String,
	p_name: String,
	p_slug: String,
	p_issuer: String,
	p_client_id: String,
	p_secret: String,
	p_scopes: String,
	p_jit: bool,
	p_unverified: bool,
	p_domains: String,
	p_claim: String,
	p_groups: String,
	p_enabled: bool,
}

impl ProviderSignals {
	fn input(self, kind: Option<Kind>) -> Result<Input, ServerError> {
		let kind = kind
			.or_else(|| Kind::parse(&self.p_kind))
			.ok_or_else(|| ServerError::Validation("Pick a kind of provider.".to_owned()))?;
		Ok(Input {
			kind,
			name: self.p_name,
			slug: self.p_slug,
			issuer: self.p_issuer,
			client_id: self.p_client_id,
			client_secret: self.p_secret,
			scopes: self.p_scopes,
			jit: self.p_jit,
			allow_unverified_email: self.p_unverified,
			domains: self.p_domains,
			group_claim: self.p_claim,
			group_roles: self.p_groups,
			enabled: self.p_enabled,
		})
	}
}

async fn create(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	Path((_, segment_name)): Path<(TeamId, String)>,
	ReadSignals(sig): ReadSignals<ProviderSignals>,
) -> Response {
	let result = async {
		let scope = scope_of(&ctx, &segment_name)?;
		let input = sig.input(None)?;
		providers::create(&s, ctx.user.id, scope, &input).await
	}
	.await;
	match result {
		Ok(p) => {
			shell::flash(
				&cookies,
				Tone::Success,
				&format!("{} added. Register the redirect URL below with it.", p.name),
			);
			sse::redirect(&format!(
				"{}/{segment_name}/providers/{}",
				base(ctx.team.id),
				p.id
			))
			.into_response()
		}
		Err(e) => error::action(&e),
	}
}

async fn update(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	Path((_, segment_name, id)): Path<(TeamId, String, AuthProviderId)>,
	ReadSignals(sig): ReadSignals<ProviderSignals>,
) -> Response {
	let result = async {
		let scope = scope_of(&ctx, &segment_name)?;
		let current = providers::find(&s.db, ctx.user.id, scope, id).await?;
		let input = sig.input(Some(current.kind))?;
		providers::update(&s, ctx.user.id, scope, id, &input).await
	}
	.await;
	match result {
		Ok(p) => {
			shell::flash(&cookies, Tone::Success, &format!("{} saved.", p.name));
			sse::signals(&json!({ "_error": "" }))
				.and(save_bar_saved())
				.and(sse::redirect(&format!(
					"{}/{segment_name}/providers/{}",
					base(ctx.team.id),
					p.id
				)))
				.into_response()
		}
		Err(e) => error::action(&e),
	}
}

async fn delete(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	Path((_, segment_name, id)): Path<(TeamId, String, AuthProviderId)>,
) -> Response {
	let result = async {
		let scope = scope_of(&ctx, &segment_name)?;
		providers::delete(&s, ctx.user.id, scope, id).await
	}
	.await;
	match result {
		Ok(()) => {
			shell::flash(&cookies, Tone::Success, "Provider removed.");
			sse::redirect(&base(ctx.team.id)).into_response()
		}
		Err(e) => error::action(&e),
	}
}

async fn approve_domain(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	Path((_, id, domain)): Path<(TeamId, AuthProviderId, String)>,
) -> Response {
	match domains::approve(&s, ctx.user.id, id, &domain).await {
		Ok(()) => {
			shell::flash(&cookies, Tone::Success, &format!("{domain} approved."));
			sse::redirect(&base(ctx.team.id)).into_response()
		}
		Err(e) => error::action(&e),
	}
}
