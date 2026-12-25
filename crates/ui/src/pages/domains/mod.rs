//! One custom domain: what it routes to, how its certificate is made, and the DNS record it
//! needs. It shows only what podkit knows. podkit neither reads the certificate the proxy
//! holds nor checks DNS, so those say so; the expiry appears only when an uptime check of the
//! same host has seen it. Moving a route to another application is designed and not built.

use std::net::IpAddr;

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use maud::{Markup, html};
use serde::Deserialize;
use time::OffsetDateTime;
use tower_cookies::Cookies;

use super::apps::app_url;
use crate::components::{
	BUTTON_DANGER, BannerKind, SELECT, Size, Status, Tone, Variant, button_class, card,
	card_content, card_section, dialog, dialog_cancel, dialog_open_button, icon, later_controls,
	later_notice, later_table, notice, state_mark, table, unchecked_mark,
};
use crate::extract::TeamCtx;
use crate::layout::{Crumb, app_page, form_error};
use crate::shell::flash;
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::applications::service::{self as applications, ApplicationView};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::domains::Domain;
use podkit_core::domains::service::{self as domains, DomainList, HostRoute};
use podkit_core::error::ServerError;
use podkit_core::ids::{ApplicationId, DomainId, ProjectId, TeamId};
use podkit_core::projects::{self, Project};
use podkit_core::state::AppState;

#[cfg(test)]
mod tests;

pub fn router() -> Router<AppState> {
	let one = "/teams/{team_id}/projects/{project_id}/apps/{app_id}/domains/{domain_id}";
	Router::new()
		.route(one, get(page))
		.route(&format!("{one}/remove"), post(remove))
}

type DomainPath = Path<(TeamId, ProjectId, ApplicationId, DomainId)>;

/// The remove dialog's id.
const REMOVE: &str = "domain-remove";

struct Found {
	project: Project,
	app: ApplicationView,
	list: DomainList,
	domain: Domain,
}

async fn load(s: &AppState, ctx: &TeamCtx, path: DomainPath) -> Result<Found, Response> {
	let Path((_, project, app, id)) = path;
	let fail = |e: ServerError| error::page(ctx, &e);
	let project = projects::service::find(&s.db, ctx.user.id, ctx.team.id, project)
		.await
		.map_err(fail)?;
	let app = applications::get(&s.db, ctx.user.id, ctx.team.id, project.id, app)
		.await
		.map_err(fail)?;
	let mut list = domains::list(&s.db, ctx.user.id, ctx.team.id, project.id, app.id)
		.await
		.map_err(fail)?;
	let at = list
		.domains
		.iter()
		.position(|d| d.id == id)
		.ok_or_else(|| fail(ServerError::DomainNotFound))?;
	let domain = list.domains.swap_remove(at);
	Ok(Found {
		project,
		app,
		list,
		domain,
	})
}

/// When the certificate of `hostname` ends, as the team's uptime checks last saw it: the only
/// place podkit reads a certificate. `None` without such a check, or without the right to
/// read the checks.
async fn certificate_end(s: &AppState, ctx: &TeamCtx, hostname: &str) -> Option<OffsetDateTime> {
	if !ctx.perms.can(Action::Read, Resource::Uptime) {
		return None;
	}
	let checks = podkit_core::uptime::service::checks(&s.db, ctx.user.id, ctx.team.id)
		.await
		.ok()?;
	podkit_core::uptime::certificate_end(&checks, hostname)
}

/// Who proves the certificate and how.
struct Certificate {
	served: &'static str,
	challenge: String,
	issuer: &'static str,
	mark: Markup,
}

fn certificate(
	domain: &Domain,
	provider: Option<&str>,
	acme: bool,
	own_directory: bool,
	end: Option<OffsetDateTime>,
	now: OffsetDateTime,
) -> Certificate {
	if domain.via_tunnel {
		return Certificate {
			served: "HTTPS, ended by Cloudflare",
			challenge: "Cloudflare's own".to_owned(),
			issuer: "Cloudflare",
			mark: unchecked_mark("Certificate held by Cloudflare"),
		};
	}
	if !acme {
		return Certificate {
			served: "Plain HTTP",
			challenge: "None: no ACME email is set".to_owned(),
			issuer: "None",
			mark: state_mark(Status::Stopped, "HTTP only"),
		};
	}
	let challenge = match provider {
		Some(name) => format!("DNS-01 through {name}"),
		None if domain.wildcard.is_some() => "Covered by a wildcard certificate".to_owned(),
		None => "HTTP-01".to_owned(),
	};
	let mark = match end {
		Some(end) if end <= now => state_mark(Status::Failed, "Certificate expired"),
		Some(_) => state_mark(Status::Running, "Certificate valid"),
		None => unchecked_mark("Certificate not checked"),
	};
	Certificate {
		served: "HTTPS",
		challenge,
		issuer: if own_directory {
			"The configured ACME directory"
		} else {
			"Let's Encrypt"
		},
		mark,
	}
}

fn facts(rows: &[(&str, Markup)]) -> Markup {
	html! {
		dl class="ui-domain-facts" {
			@for (label, value) in rows {
				div { dt { (label) } dd { (value) } }
			}
		}
	}
}

/// The record to make at the DNS provider, or why there is none to make.
fn dns_record(domain: &Domain, server_host: &str) -> Markup {
	if domain.via_tunnel {
		return html! {
			p class="cn-help" { "podkit made the record that points at the Cloudflare Tunnel. There is nothing to set." }
		};
	}
	let kind = match server_host.parse::<IpAddr>() {
		Ok(IpAddr::V4(_)) => "A",
		Ok(IpAddr::V6(_)) => "AAAA",
		Err(_) => "CNAME",
	};
	html! {
		(facts(&[
			("Type", html! { code { (kind) } }),
			("Name", html! { code { (domain.hostname) } }),
			("Value", html! { code { (server_host) } }),
		]))
		@if kind == "CNAME" {
			p class="cn-help" { "A bare domain such as example.com can't have a CNAME; use an A record with the server's IP address instead." }
		}
		p class="cn-help" { "The domain starts to answer after the next deploy, once the record has propagated." }
	}
}

fn routes_table(team: TeamId, routes: &[HostRoute], here: DomainId) -> Markup {
	let rows: Vec<Vec<Markup>> = routes
		.iter()
		.map(|r| {
			let path = if r.path_prefix.is_empty() {
				"/"
			} else {
				r.path_prefix.as_str()
			};
			let base = app_url(team, r.project_id, r.application_id);
			vec![
				html! {
					@if r.domain_id == here {
						code { (path) } " (this route)"
					} @else {
						a href={ (base) "/domains/" (r.domain_id) } { code { (path) } }
					}
				},
				html! { a href=(base) { (r.application) } },
				html! { @if r.strip_prefix { "Stripped" } @else { "Kept" } },
			]
		})
		.collect();
	table(
		"domain-routes",
		"Routes of this hostname",
		&["Path", "Goes to", "Prefix"],
		&rows,
	)
}

fn remove_dialog(domain: &Domain, app: &str, base: &str) -> Markup {
	let action = format!(
		"@post({})",
		js_string(&format!("{base}/domains/{}/remove", domain.id))
	);
	let address = domain.address();
	dialog(
		REMOVE,
		&format!("Remove {address}?"),
		None,
		&html! {
			p { strong { (address) } " will stop routing to " strong { (app) } ". The change applies on the application's next deploy." }
			(form_error())
		},
		&html! {
			(dialog_cancel(&button_class(Variant::Outline, Size::Md), &html! { "Cancel" }))
			button type="button" class=(button_class(Variant::Destructive, Size::Md)) "data-on:click"=(action) { "Remove domain" }
		},
	)
}

/// What is designed and not built: the DNS check, renewing on demand and moving a route.
fn coming(app: &str) -> Markup {
	html! {
		(later_notice(
			"podkit will check the DNS records of a domain, renew its certificate on demand and move a route to another application.",
			Some(&html! { "check the record with your DNS tool, and move a route by removing it and adding it to the other application." }),
		))
		div class="ui-grid-2" {
			(card(&html! {
				(card_section("DNS check", None, None))
				(card_content(&html! {
					(later_table("DNS check", &["Result", "Record", "Points to"], "Not checked."))
					(later_controls("domain-renew", &html! {
						div class="ui-later-foot" {
							button type="button" class=(button_class(Variant::Outline, Size::Md)) { "Renew certificate" }
						}
					}))
				}))
			}))
			(card(&html! {
				(card_section("Point elsewhere", None, None))
				(card_content(&later_controls("domain-move", &html! {
					label class="cn-field cn-label" {
						"Application"
						select class=(SELECT) {
							button type="button" { selectedcontent {} }
							option { (app) }
						}
					}
					div class="ui-later-foot" {
						button type="button" class=(button_class(Variant::Outline, Size::Md)) { "Move route" }
					}
				})))
			}))
		}
	}
}

/// The hostname with its certificate state, and what may be done with the route.
fn head(ctx: &TeamCtx, domain: &Domain, cert: &Certificate, list_url: &str) -> Markup {
	html! {
		header class="ui-later-head" {
			span class="ui-later-mark" aria-hidden="true" { (icon("globe")) }
			div class="ui-later-head-id" {
				p class="ui-later-kind" { "Domain" }
				div class="ui-domain-title" {
					h1 { (domain.address()) }
					(cert.mark)
				}
				p class="ui-later-sub" { (cert.served) " · " (cert.challenge) }
			}
			div class="ui-later-acts ui-later-foot" {
				@if ctx.perms.can(Action::Create, Resource::Domain) {
					a class=(button_class(Variant::Outline, Size::Md)) href=(list_url) { (icon("plus")) "Add route" }
				}
				@if ctx.perms.can(Action::Delete, Resource::Domain) {
					(dialog_open_button(REMOVE, BUTTON_DANGER, &html! { "Remove domain" }))
				}
			}
		}
	}
}

#[derive(Debug, Default, Deserialize)]
struct PageQuery {
	/// The canvas's "Delete domain…": the page opens on the question.
	delete: Option<String>,
}

async fn page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Query(q): Query<PageQuery>,
	path: DomainPath,
) -> Result<Markup, Response> {
	if !ctx.perms.can(Action::Read, Resource::Domain) {
		return Err(error::page(&ctx, &ServerError::Forbidden));
	}
	let Found {
		project,
		app,
		list,
		domain,
	} = load(&s, &ctx, path).await?;
	let routes = domains::routes_of_host(&s.db, ctx.user.id, ctx.team.id, &domain.hostname)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let end = certificate_end(&s, &ctx, &domain.hostname).await;
	let provider = domain.dns_provider_id.map(|id| {
		list.providers
			.iter()
			.find(|p| p.id == id)
			.map_or("a DNS provider", |p| p.name.as_str())
	});
	let cert = certificate(
		&domain,
		provider,
		s.config.acme_email.is_some(),
		s.config.acme_directory.is_some(),
		end,
		OffsetDateTime::now_utc(),
	);
	let base = app_url(ctx.team.id, project.id, app.id);
	let list_url = format!("{base}/domains");
	let http_only = s.config.acme_email.is_none() && !domain.via_tunnel;
	let can_delete = ctx.perms.can(Action::Delete, Resource::Domain);
	let expiry = end.map_or_else(
		|| html! { "Not read by podkit" },
		|end| html! { (end.date()) " (seen by an uptime check)" },
	);
	let body = html! {
		div class="ui-wide ui-later-page" data-signals="{_error: ''}" {
			(head(&ctx, &domain, &cert, &list_url))
			@if http_only {
				(notice(
					BannerKind::Warning,
					&html! { b class="ui-banner-title" { "HTTPS is off for custom domains" } "No ACME email is configured on this podkit server. Set " code { "ACME_EMAIL" } " in its configuration and restart it to get certificates." },
					None,
				))
			}
			(card(&html! {
				(card_section("Routes", Some("The longest matching path answers a request."), None))
				div class="ui-card-table" { (routes_table(ctx.team.id, &routes, domain.id)) }
			}))
			div class="ui-grid-2" {
				(card(&html! {
					(card_section("Certificate", None, None))
					(card_content(&html! {
						(facts(&[
							("Served over", html! { (cert.served) }),
							("Challenge", html! { (cert.challenge) }),
							("Issuer", html! { (cert.issuer) }),
							("Valid until", expiry),
						]))
						@if end.is_none() && !http_only && !domain.via_tunnel && ctx.perms.can(Action::Read, Resource::Uptime) {
							p class="cn-help" {
								"An " a class="underline" href={ "/teams/" (ctx.team.id) "/uptime" } { "uptime check" }
								" of https://" (domain.hostname) " reads the expiry and warns before it."
							}
						}
					}))
				}))
				(card(&html! {
					(card_section("DNS record", Some("Set this at your DNS provider."), None))
					(card_content(&dns_record(&domain, &list.server_host)))
				}))
			}
			(coming(&app.name))
			@if can_delete {
				(remove_dialog(&domain, &app.name, &base))
				@if q.delete.is_some() {
					span hidden "data-init"={ "document.getElementById(" (js_string(REMOVE)) ").showModal()" } {}
				}
			}
		}
	};
	let crumbs: Vec<Crumb<'_>> = vec![
		("Projects", Some(format!("/teams/{}/projects", ctx.team.id))),
		(
			project.name.as_str(),
			Some(format!("/teams/{}/projects/{}", ctx.team.id, project.id)),
		),
		(app.name.as_str(), Some(base)),
		(domain.hostname.as_str(), None),
	];
	Ok(app_page(&ctx, &domain.address(), &crumbs, &body))
}

/// The same removal as the list's, which then leaves this page: it has nothing left to show.
async fn remove(
	State(s): State<AppState>,
	ctx: TeamCtx,
	cookies: Cookies,
	Path((_, project, app, id)): DomainPath,
) -> Response {
	match domains::remove(&s, ctx.user.id, ctx.team.id, project, app, id).await {
		Ok(_) => {
			flash(&cookies, Tone::Success, "Domain removed");
			sse::redirect(&format!("{}/domains", app_url(ctx.team.id, project, app)))
				.into_response()
		}
		Err(e) => error::action(&e),
	}
}
