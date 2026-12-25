//! The Domains page: the generated address, custom domains, and what each is served over.
//!
//! The generated hostname (`<slug>.<server>.sslip.io`) answers over plain HTTP through the
//! ingress. A custom domain gets a Let's Encrypt certificate when the podkit server has an
//! ACME email, and is served over plain HTTP otherwise: the page says which. A domain can name a
//! DNS provider of the team to prove its certificate over DNS-01, which a wildcard needs.

use crate::pages::public_link;
use std::net::IpAddr;

use axum::Router;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::json;

use super::{
	AppPath, Tab, app_url, close_dialog, closer, forbid_unless_allowed, load, page, saved_slot,
};
use crate::components::{
	CHECKBOX, INPUT, LABEL, SELECT, Size, Tone, Variant, badge, button_class, card, card_content,
	card_section, dialog, dialog_cancel, dialog_open_button, empty_state, icon, table,
};
use crate::extract::TeamCtx;
use crate::layout::form_error;
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::applications::service as applications;
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::dns_providers::DnsProvider;
use podkit_core::domains::Domain;
use podkit_core::domains::service as domains;
use podkit_core::error::ServerError;
use podkit_core::ids::{ApplicationId, DnsProviderId, DomainId, ProjectId, TeamId};
use podkit_core::state::AppState;

pub fn router() -> Router<AppState> {
	Router::new()
		.route(
			"/teams/{team_id}/projects/{project_id}/apps/{app_id}/domains",
			get(domains_page).post(domain_add),
		)
		.route(
			"/teams/{team_id}/projects/{project_id}/apps/{app_id}/domains/{domain_id}/delete",
			post(domain_remove),
		)
}

/// The add dialog's id.
pub(crate) const ADD: &str = "domain-add";

/// What a custom domain is served over, as a badge: the word is always there.
fn https_badge(https: bool) -> Markup {
	if https {
		badge(Tone::Success, "HTTPS")
	} else {
		badge(Tone::Warning, "HTTP only")
	}
}

/// How the certificate of a custom domain is proven.
fn challenge(domain: &Domain, providers: &[DnsProvider], https: bool) -> String {
	if let Some(id) = domain.dns_provider_id {
		let name = providers
			.iter()
			.find(|p| p.id == id)
			.map_or("provider", |p| p.name.as_str());
		format!("DNS-01 · {name}")
	} else if domain.wildcard.is_some() {
		"DNS-01 · wildcard".to_owned()
	} else if domain.via_tunnel || !https {
		"\u{2014}".to_owned()
	} else {
		"HTTP-01".to_owned()
	}
}

/// The custom domains, then the address every application is generated with (`generated`,
/// which always answers over plain HTTP).
fn domain_list(
	base: &str,
	domains: &[Domain],
	providers: &[DnsProvider],
	can_delete: bool,
	https: bool,
	generated: &str,
) -> Markup {
	let mut rows: Vec<Vec<Markup>> = domains
		.iter()
		.map(|domain| {
			vec![
				html! { a class="break-all" href={ (base) "/domains/" (domain.id) } { (domain.hostname) } },
				html! {
					span class="flex flex-wrap items-center gap-2" {
						code class="font-mono break-all" { @if domain.path_prefix.is_empty() { "/" } @else { (domain.path_prefix) } }
						@if domain.strip_prefix { (badge(Tone::Neutral, "prefix stripped")) }
					}
				},
				html! {
					@if domain.via_tunnel { (badge(Tone::Success, "Cloudflare Tunnel")) } @else { (https_badge(https)) }
				},
				html! { code class="font-mono" { (challenge(domain, providers, https)) } },
				html! {
					@if can_delete {
						button type="button" class=(button_class(Variant::Ghost, Size::Icon)) aria-label={ "Remove " (domain.address()) }
							"data-on:click"={ "@post(" (js_string(&format!("{base}/domains/{}/delete", domain.id))) ")" } {
							(icon("trash-2"))
						}
					}
				},
			]
		})
		.collect();
	rows.push(vec![
		html! {
			a href=(generated) class="inline-flex min-w-0 items-center gap-1 font-medium hover:underline" target="_blank" rel="noopener noreferrer" {
				span class="break-all" { (generated) }
				(icon("external-link"))
			}
		},
		html! { code class="font-mono" { "/" } },
		badge(Tone::Neutral, "HTTP"),
		html! { "generated" },
		html! {},
	]);
	html! {
		div id="domain-list" class="ui-card-table" {
			(table(
				"domains-table",
				"Domains of this application",
				&["Domain", "Path", "Certificate", "Challenge", ""],
				&rows,
			))
			@if domains.is_empty() {
				(empty_state(
					"globe",
					"No custom domains yet.",
					Some("Point a hostname at this application and add it here."),
					None,
				))
			}
		}
	}
}

/// What to put in DNS: an address record when the server is reached by IP, else an alias to
/// its name.
fn dns_help(server_host: &str) -> Markup {
	let is_ip = server_host.parse::<IpAddr>().is_ok();
	html! {
		div class="flex flex-col gap-3 text-sm" {
			@if is_ip {
				p { "At your DNS provider, add an " strong { "A" } " record (" strong { "AAAA" } " for an IPv6 address) for the hostname pointing to:" }
			} @else {
				p { "At your DNS provider, add a " strong { "CNAME" } " record for the hostname pointing to:" }
			}
			code class="w-fit rounded-[length:var(--r-xs)] border border-border bg-muted px-2 py-1 font-mono break-all" { (server_host) }
			@if !is_ip {
				p class="text-muted-foreground" { "A bare domain such as example.com can't have a CNAME; use an A record with the server's IP address instead." }
			}
			p class="text-muted-foreground" { "podkit doesn't check DNS. The domain starts to answer after the next deploy, once the record has propagated." }
		}
	}
}

fn https_banner() -> Markup {
	html! {
		div class="rounded-[length:var(--r-md)] border border-warning/30 bg-warning/15 px-4 py-3 text-sm" role="note" {
			strong { "HTTPS is off for custom domains. " }
			"No ACME email is configured on this podkit server, so custom domains are served over plain HTTP. Set "
			code class="font-mono" { "ACME_EMAIL" }
			" in the server's configuration and restart it to get automatic Let's Encrypt certificates."
		}
	}
}

/// The dialog that adds a domain: host, how its certificate is proven, and the path it serves.
/// `first` holds any field to ask before the hostname, as the canvas asks for the application.
pub(crate) fn add_domain_dialog(
	team: TeamId,
	providers: &[DnsProvider],
	tunnel: bool,
	add: &str,
	first: &Markup,
) -> Markup {
	dialog(
		ADD,
		"Add a domain",
		None,
		&html! {
			form id="domain-add-form" class="flex flex-col gap-4" "data-on:submit"=(add) {
				(closer(ADD))
				(first)
				label class=(LABEL) {
					"Hostname"
					input class={ (INPUT) " font-mono" } type="text" required autofocus placeholder="app.example.com or *.example.com" autocomplete="off" spellcheck="false" autocapitalize="off" "data-bind:domain_hostname";
				}
				label class=(LABEL) {
					"Certificate"
					select class=(SELECT) "data-bind:domain_provider" {
						button { selectedcontent {} }
						option value="" { "HTTP-01 (automatic)" }
						@for p in providers {
							option value=(p.id) { "DNS-01 via " (p.name) " (" (p.zones.join(", ")) ")" }
						}
					}
					span class="ui-hint" {
						"A wildcard such as *.example.com is only proven over DNS. "
						a class="underline" href=(crate::pages::dns_providers::url(team)) { "DNS providers" }
					}
				}
				label class=(LABEL) {
					"Path prefix (optional)"
					input class={ (INPUT) " font-mono" } type="text" placeholder="/api" autocomplete="off" spellcheck="false" autocapitalize="off" "data-bind:domain_path";
					span class="ui-hint" {
						"Serve only this path of the host, so applications can share it: example.com/api here, example.com for another. The longest prefix that matches a request answers it."
					}
				}
				label class="flex items-center gap-2 text-sm" {
					input type="checkbox" class=(CHECKBOX) "data-bind:domain_strip";
					"Strip the prefix before the request reaches the application"
				}
				@if tunnel {
					label class="flex flex-col gap-1 text-sm" {
						span class="flex items-center gap-2" {
							input type="checkbox" class=(CHECKBOX) "data-bind:domain_tunnel";
							"Serve through the Cloudflare Tunnel"
						}
						span class="ui-hint" {
							"A whole host in a zone of the tunnel's Cloudflare account, with no DNS provider and no path. Cloudflare serves its HTTPS and podkit makes the DNS record. Rules on the caller's address do not work through the tunnel."
						}
					}
				}
				(form_error())
			}
		},
		&html! {
			(dialog_cancel(&button_class(Variant::Outline, Size::Md), &html! { "Cancel" }))
			button type="submit" form="domain-add-form" class=(button_class(Variant::Default, Size::Md))
				"data-indicator:_busy" "data-attr:disabled"="$_busy" { "Add domain" }
		},
	)
}

async fn domains_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app)): Path<(TeamId, ProjectId, ApplicationId)>,
) -> Result<Markup, Response> {
	forbid_unless_allowed(&ctx, Tab::Domains)?;
	let (project, app) = load(&s, &ctx, project, app).await?;
	let list = domains::list(&s.db, ctx.user.id, ctx.team.id, project.id, app.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let base = app_url(ctx.team.id, project.id, app.id);
	let can_create = ctx.perms.can(Action::Create, Resource::Domain);
	let can_delete = ctx.perms.can(Action::Delete, Resource::Domain);
	let https = s.config.acme_email.is_some();
	let generated = public_link(&s, &app.url);
	let add = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{base}/domains"))
	);
	let signals = json!({
		"domain_hostname": "", "domain_provider": "", "domain_path": "",
		"domain_strip": false, "domain_tunnel": false, "_error": "",
	});
	let content = html! {
		div class="flex flex-col gap-6" data-signals=(signals.to_string()) {
			div class="ui-page-actions" {
				@if can_create {
					(dialog_open_button(
						ADD,
						&button_class(Variant::Default, Size::Md),
						&html! { (icon("plus")) "Add domain" },
					))
				}
				a class=(button_class(Variant::Outline, Size::Md)) href=(generated) target="_blank" rel="noopener noreferrer" {
					(icon("link")) "Generated URL"
				}
			}
			@if !https { (https_banner()) }
			(saved_slot(&ctx, &base, false))
			(card(&html! {
				(card_section("Domains", Some("Hostnames that route to this application, besides its generated one."), None))
				div class="ui-card-list" {
					div class="ui-card-slot" { (form_error()) }
					(domain_list(&base, &list.domains, &list.providers, can_delete, https, &generated))
				}
			}))
			(card(&html! {
				(card_section("DNS setup", None, None))
				(card_content(&dns_help(&list.server_host)))
			}))
			@if can_create { (add_domain_dialog(ctx.team.id, &list.providers, list.tunnel, &add, &html! {})) }
		}
	};
	Ok(page(&s, &ctx, &project, &app, Tab::Domains, &content).await)
}

#[derive(Deserialize, Default)]
#[serde(default)]
#[allow(
	clippy::struct_field_names,
	reason = "the names are the page's Datastar signals"
)]
pub(crate) struct DomainSignals {
	domain_hostname: String,
	/// A DNS provider id, or empty for HTTP-01.
	domain_provider: String,
	domain_path: String,
	domain_strip: bool,
	domain_tunnel: bool,
}

/// Adds what the dialog's signals ask for to `app`.
pub(crate) async fn create_from(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	app: ApplicationId,
	sig: &DomainSignals,
) -> Result<(), ServerError> {
	let dns_provider = match sig.domain_provider.trim() {
		"" => None,
		id => Some(DnsProviderId(id.parse().map_err(|_| {
			ServerError::Validation("unknown DNS provider".into())
		})?)),
	};
	domains::create(
		s,
		ctx.user.id,
		ctx.team.id,
		project,
		app,
		&domains::NewDomain {
			hostname: sig.domain_hostname.trim(),
			dns_provider,
			path_prefix: &sig.domain_path,
			strip_prefix: sig.domain_strip,
			via_tunnel: sig.domain_tunnel,
		},
	)
	.await?;
	Ok(())
}

async fn domain_add(
	State(s): State<AppState>,
	ctx: TeamCtx,
	path: AppPath,
	ReadSignals(sig): ReadSignals<DomainSignals>,
) -> Response {
	let Path((_, project, app)) = path;
	let result = async {
		create_from(&s, &ctx, project, app, &sig).await?;
		refreshed_list(&s, &ctx, project, app).await
	}
	.await;
	match result {
		Ok(list) => sse::patch(&list)
			.and(sse::patch(&saved_slot(
				&ctx,
				&app_url(ctx.team.id, project, app),
				true,
			)))
			.and(close_dialog(ADD))
			.and(sse::signals(&json!({
				"domain_hostname": "",
				"domain_provider": "",
				"domain_path": "",
				"domain_strip": false,
				"domain_tunnel": false,
				"_error": ""
			})))
			.and(sse::toast("Domain added"))
			.into_response(),
		Err(e) => error::action(&e),
	}
}

/// The list as it is now, for the two actions that change it.
async fn refreshed_list(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	app: ApplicationId,
) -> Result<Markup, ServerError> {
	let list = domains::list(&s.db, ctx.user.id, ctx.team.id, project, app).await?;
	let found = applications::get(&s.db, ctx.user.id, ctx.team.id, project, app).await?;
	Ok(domain_list(
		&app_url(ctx.team.id, project, app),
		&list.domains,
		&list.providers,
		ctx.perms.can(Action::Delete, Resource::Domain),
		s.config.acme_email.is_some(),
		&public_link(s, &found.url),
	))
}

async fn domain_remove(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, app, id)): Path<(TeamId, ProjectId, ApplicationId, DomainId)>,
) -> Response {
	let result = async {
		domains::remove(&s, ctx.user.id, ctx.team.id, project, app, id).await?;
		refreshed_list(&s, &ctx, project, app).await
	}
	.await;
	match result {
		Ok(list) => sse::patch(&list)
			.and(sse::patch(&saved_slot(
				&ctx,
				&app_url(ctx.team.id, project, app),
				true,
			)))
			.and(sse::signals(&json!({ "_error": "" })))
			.and(sse::toast("Domain removed"))
			.into_response(),
		Err(e) => error::action(&e),
	}
}

#[cfg(test)]
mod tests {
	use super::dns_help;

	#[test]
	fn dns_help_asks_for_an_a_record_when_the_server_is_an_ip() {
		let ip = dns_help("203.0.113.7").into_string();
		assert!(ip.contains("<strong>A</strong> record"), "{ip}");
		assert!(ip.contains("203.0.113.7"));
		assert!(!ip.contains("CNAME"));
		let name = dns_help("box.example.com").into_string();
		assert!(name.contains("<strong>CNAME</strong> record"), "{name}");
	}
}
