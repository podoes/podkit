//! The Infrastructure overview: a **Monitor** surface. Counts, then one row per server (state,
//! hardware, newest CPU, memory and disk; proxy, networks, residents, scanner and a day of
//! load under "Details") next to what needs attention, then the busiest resources and the table
//! that answers "what runs where". The setup checklist sits on top until it is done or
//! dismissed.

use crate::fmt;
use std::collections::HashMap;

use axum::extract::State;
use axum::response::Response;
use chadcn::Attributes;
use chadcn_components::button::{Button, Size, Variant};
use chadcn_components::card::Card;
use chadcn_components::icon as chad;
use chadcn_components::key_value::{KeyValue, Layout};
use chadcn_components::page_head::PageHead;
use maud::{Markup, Render, html};

use super::{Tab, busiest, crumbs, setup, setup_url, tabs};
use crate::charts::sparkline;
use crate::components::{
	BannerKind, Stat, Status, Tone, badge, banner, empty_state, icon, stat_strip, table,
};
use crate::error;
use crate::extract::TeamCtx;
use crate::layout::app_page;
use crate::pages::servers::kit::region_card;
use crate::pages::servers::{
	detail_url, hardware_parts, list_url, local_badge, percent, server_mark,
};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::error::ServerError;
use podkit_core::ids::{ServerId, TeamId};
use podkit_core::infrastructure::service::{
	self, NetworkLine, Overview, Place, ProjectGroup, Resident, ScannerLine, ServerCard,
};
use podkit_core::metrics::{Range, ServerPoint};
use podkit_core::servers::ServerStatus;
use podkit_core::servers::health::{self, Availability, State as Health};
use podkit_core::state::AppState;
use podkit_core::uptime::{self, Check};

/// A resource's own page.
pub(crate) fn resource_href(team: TeamId, project: i64, kind: &str, id: i64) -> String {
	let base = format!("/teams/{team}/projects/{project}");
	match kind {
		"application" => format!("{base}/apps/{id}"),
		"database" => format!("{base}/databases/{id}"),
		"model" => format!("{base}/models/{id}"),
		"bucket" => format!("{base}/buckets/{id}"),
		_ => format!("{base}/stacks/{id}"),
	}
}

pub(crate) fn kind_label(kind: &str) -> &'static str {
	match kind {
		"application" => "Application",
		"database" => "Database",
		"model" => "Model",
		"bucket" => "Storage bucket",
		_ => "Stack",
	}
}

/// The shaped dot for a resource's state, as the shared status component draws it.
pub(crate) fn state_of(status: &str) -> Status {
	match status {
		"running" => Status::Running,
		"building" => Status::Building,
		"deploying" | "starting" => Status::Deploying,
		"failed" | "crashed" => Status::Failed,
		"pending" | "queued" | "not deployed" => Status::Pending,
		_ => Status::Stopped,
	}
}

/// A dot alone, with its word for assistive technology: a chip has no room for the label.
fn dot(status: &str) -> Markup {
	let s = state_of(status);
	html! {
		span data-status=(s.key()) {
			span class="ui-dot" aria-hidden="true" {}
			span class="ui-visually-hidden" { (s.label()) }
		}
	}
}

/// A labelled sparkline with its latest value in text, so the number is not only a picture.
fn figure(label: &str, values: &[Option<f64>], xs: &[i64], from: i64, to: i64) -> Markup {
	let latest = values.iter().rev().flatten().next();
	html! {
		div class="ui-infra-fig" {
			div class="ui-infra-fig-head" {
				span { (label) }
				span class="ui-infra-fig-val" {
					@if let Some(v) = latest { (format!("{v:.0}%")) } @else { "–" }
				}
			}
			(sparkline(xs, values, from, to, Some(100.0)))
		}
	}
}

fn load(points: &[ServerPoint]) -> Markup {
	let now = time::OffsetDateTime::now_utc().unix_timestamp();
	let xs: Vec<i64> = points.iter().map(|p| p.at).collect();
	let cpu: Vec<Option<f64>> = points.iter().map(|p| p.cpu).collect();
	let disk: Vec<Option<f64>> = points
		.iter()
		.map(|p| percent(p.disk_used, p.disk_total))
		.collect();
	// The line starts at the oldest reading so a young server still fills its box.
	let day_ago = now - Range::Day.duration().whole_seconds();
	let from = xs
		.first()
		.copied()
		.map_or(day_ago, |t| t.max(day_ago).min(now - 60));
	html! {
		@if points.is_empty() {
			p class="ui-row-sub" { "No readings yet." }
		} @else {
			div class="ui-infra-spark" {
				(figure("CPU, 24 h", &cpu, &xs, from, now))
				(figure("Disk, 24 h", &disk, &xs, from, now))
			}
		}
	}
}

fn proxy_text(o: &Overview, card: &ServerCard) -> Markup {
	let p = &o.proxy;
	html! {
		@if card.proxy_running {
			(badge(Tone::Success, &format!("{} running", card.server.proxy_choice().unwrap_or(p.proxy).label())))
		} @else {
			(badge(Tone::Neutral, "Starts with the first app"))
		}
		span class="ui-infra-note" {
			"HTTP :" (p.http_port)
			@if p.acme_email.is_some() { " · HTTPS :" (p.https_port) } @else { " · HTTPS off" }
		}
	}
}

/// What a network is, for the chip's tooltip.
fn network_title(n: &NetworkLine) -> String {
	let kind = match n.kind.as_str() {
		"environment" => "Environment network",
		"system" => "System network",
		_ => "Shared network",
	};
	if n.internal {
		format!("{kind}, no outbound access")
	} else {
		kind.to_owned()
	}
}

fn networks_text(ctx: &TeamCtx, card: &ServerCard) -> Markup {
	html! {
		@if card.networks.is_empty() {
			span class="ui-infra-note" { "None yet. One appears with the first deploy." }
		} @else {
			ul class="ui-infra-chips" aria-label={ "Networks on " (card.server.name) } {
				@for n in &card.networks {
					li {
						a class="ui-infra-chip" title=(network_title(n)) href={ "/teams/" (ctx.team.id) "/infrastructure/networks#server-" (card.server.id) } {
							(n.name)
							span class="ui-infra-count" { (n.members) }
						}
					}
				}
			}
		}
	}
}

fn scanner_text(line: &ScannerLine) -> Markup {
	html! {
		@if line.enabled {
			(badge(Tone::Success, "Scanning on"))
			span class="ui-infra-note" {
				@if line.scanned == 0 { "Database downloads with the first scan" }
				@else if line.scanned == 1 { "1 image scanned" }
				@else { (line.scanned) " images scanned" }
			}
		} @else {
			(badge(Tone::Neutral, "Scanning off"))
		}
	}
}

fn residents(ctx: &TeamCtx, groups: &[ProjectGroup]) -> Markup {
	let one = |r: &Resident| {
		html! {
			li {
				a class="ui-infra-chip" href=(resource_href(ctx.team.id, r.project_id, &r.kind, r.id)) {
					(dot(&r.status))
					(r.name)
				}
			}
		}
	};
	html! {
		@if groups.is_empty() {
			p class="ui-infra-note" { "Nothing runs here yet." }
		} @else {
			div class="ui-infra-res" {
				@for g in groups {
					div class="ui-infra-proj" {
						h3 class="ui-infra-proj-name" {
							a href={ "/teams/" (ctx.team.id) "/projects/" (g.project_id) } { (g.name) }
						}
						@for e in &g.environments {
							div class="ui-infra-env" {
								span class="ui-infra-env-name" { (e.name) }
								ul class="ui-infra-chips" aria-label={ (e.name) " in " (g.name) } {
									@for r in &e.residents { (one(r)) }
								}
							}
						}
					}
				}
			}
		}
	}
}

/// A labelled bar for the newest reading of one figure; the number is text, the bar a picture.
fn meter(label: &str, value: Option<f64>) -> Markup {
	html! {
		div class="ui-infra-meter" {
			div { span { (label) } b { @if let Some(v) = value { (format!("{v:.0}%")) } @else { "–" } } }
			progress class="ui-progress" max="100" value=(format!("{:.0}", value.unwrap_or(0.0))) aria-label=(label) {}
		}
	}
}

fn server_row(
	ctx: &TeamCtx,
	o: &Overview,
	card: &ServerCard,
	health: Option<Health>,
	draining: bool,
) -> Markup {
	let sv = &card.server;
	let hardware = hardware_parts(sv);
	let heading = format!("infra-server-{}", sv.id);
	let last = card.points.last();
	let resources: usize = card
		.groups
		.iter()
		.flat_map(|g| &g.environments)
		.map(|e| e.residents.len())
		.sum();
	html! {
		li class="ui-infra-server" aria-labelledby=(heading) {
			div class="ui-infra-head" {
				span class="ui-pick-icon" aria-hidden="true" { (icon("server")) }
				div class="ui-row-main" {
					div class="ui-infra-title" {
						h3 id=(heading) class="ui-row-name" {
							a href=(detail_url(ctx.team.id, sv.id)) { (sv.name) }
						}
						(server_mark(sv.status, health, draining))
						@if sv.is_local { (local_badge()) }
					}
					p class="ui-row-sub" {
						@if hardware.is_empty() { "Hardware not reported yet." } @else { (hardware.join(" · ")) }
					}
					@if let Some(message) = &sv.status_message {
						@if sv.status != ServerStatus::Active { p class="ui-err" { (message) } }
					}
				}
			}
			div class="ui-infra-meters" {
				@if let Some(p) = last {
					(meter("CPU", p.cpu))
					(meter("Memory", percent(p.mem_used, p.mem_total)))
					(meter("Disk", percent(p.disk_used, p.disk_total)))
				} @else {
					p class="ui-row-sub" { "No readings yet." }
				}
				span class="ui-infra-note" { (fmt::counted(resources, "resource")) }
			}
			details class="ui-infra-more" {
				summary { "Details" span class="ui-visually-hidden" { " of " (sv.name) } }
				(KeyValue::new()
					.layout(Layout::Beside)
					.row("Proxy", html! { div class="flex flex-wrap items-center gap-x-3 gap-y-2" { (proxy_text(o, card)) } })
					.row("Networks", html! { div class="flex flex-wrap items-center gap-x-3 gap-y-2" { (networks_text(ctx, card)) } })
					.maybe_row("Scanner", card.scanner.as_ref().map(|line| html! { div class="flex flex-wrap items-center gap-x-3 gap-y-2" { (scanner_text(line)) } })))
				(residents(ctx, &card.groups))
				(load(&card.points))
			}
		}
	}
}

/// How long before its end a certificate counts as expiring, when its check sets no warning.
const EXPIRY_DAYS: i32 = 14;

/// The uptime checks whose certificate has ended or ends within the check's warning window.
fn expiring(checks: &[Check], now: time::OffsetDateTime) -> Vec<&Check> {
	checks
		.iter()
		.filter(|c| {
			let days = c.tls_warn_days.unwrap_or(EXPIRY_DAYS);
			c.tls_expires_at
				.is_some_and(|at| at <= now + time::Duration::days(days.into()))
		})
		.collect()
}

/// What is wrong, worst first: servers that do not answer or are draining, resources that
/// failed and certificates about to end. `None` when all is well, so the card is left out.
fn attention(
	ctx: &TeamCtx,
	o: &Overview,
	health: &HashMap<ServerId, Availability>,
	draining: &[ServerId],
	expiring: &[&Check],
) -> Option<Markup> {
	let team = ctx.team.id;
	let open = |href: String, name: &str| {
		Button::link("Open", &href)
			.size(Size::Small)
			.trailing(html! { span class="ui-visually-hidden" { " " (name) } })
			.render()
	};
	let mut items = Vec::new();
	for card in &o.servers {
		let sv = &card.server;
		let state = health.get(&sv.id).and_then(|a| a.state);
		let problem = if sv.status == ServerStatus::Unreachable || state == Some(Health::Down) {
			Some((BannerKind::Error, "is unreachable."))
		} else if state == Some(Health::Suspect) {
			Some((BannerKind::Warning, "missed its last check."))
		} else {
			None
		};
		if let Some((kind, text)) = problem {
			let action = open(detail_url(team, sv.id), &sv.name);
			items.push(banner(kind, Some(&sv.name), text, Some(&action)));
		}
	}
	for p in o
		.places
		.iter()
		.filter(|p| state_of(&p.status) == Status::Failed)
	{
		let action = open(resource_href(team, p.project_id, &p.kind, p.id), &p.name);
		items.push(banner(
			BannerKind::Error,
			Some(&p.name),
			"failed.",
			Some(&action),
		));
	}
	for card in o.servers.iter().filter(|c| draining.contains(&c.server.id)) {
		items.push(banner(
			BannerKind::Info,
			Some(&card.server.name),
			"is draining: new deploys go elsewhere.",
			None,
		));
	}
	for check in expiring {
		let href = format!("/teams/{team}/uptime/{}", check.id);
		let action = open(href, &check.name);
		items.push(banner(
			BannerKind::Warning,
			Some(&check.name),
			"has a TLS certificate that is about to expire or has expired.",
			Some(&action),
		));
	}
	(!items.is_empty()).then(|| {
		region_card("Needs attention")
			.body(html! { @for item in &items { (item) } })
			.render()
	})
}

/// The page's figures. `expiring` is `None` for someone who may not see uptime checks.
fn figures(
	o: &Overview,
	health: &HashMap<ServerId, Availability>,
	draining: usize,
	expiring: Option<usize>,
) -> Markup {
	let online = o
		.servers
		.iter()
		.filter(|c| {
			c.server.status == ServerStatus::Active
				&& health.get(&c.server.id).and_then(|a| a.state) != Some(Health::Down)
		})
		.count();
	let kinds: Vec<String> = [
		("application", "application"),
		("database", "database"),
		("model", "model"),
		("stack", "stack"),
	]
	.iter()
	.filter_map(|(kind, word)| {
		let n = o.places.iter().filter(|p| p.kind == *kind).count();
		(n > 0).then(|| fmt::counted(n, word))
	})
	.collect();
	let networks = o.servers.iter().flat_map(|c| &c.networks);
	let environment = networks.clone().filter(|n| n.kind == "environment").count();
	let total = networks.count();

	let servers = o.servers.len().to_string();
	let server_sub = if draining > 0 {
		format!("{online} online, {draining} draining")
	} else {
		format!("{online} online")
	};
	let resources = o.places.len().to_string();
	let resource_sub = if kinds.is_empty() {
		"none yet".to_owned()
	} else {
		kinds.join(", ")
	};
	let network_count = total.to_string();
	let network_sub = format!(
		"{environment} for environments, {} others",
		total - environment
	);
	let expiring_count = expiring.map(|n| n.to_string());
	let mut stats = vec![
		Stat {
			label: "Servers",
			value: &servers,
			sub: Some(&server_sub),
		},
		Stat {
			label: "Resources",
			value: &resources,
			sub: Some(&resource_sub),
		},
		Stat {
			label: "Networks",
			value: &network_count,
			sub: Some(&network_sub),
		},
	];
	if let Some(count) = &expiring_count {
		stats.push(Stat {
			label: "Expiring",
			value: count,
			sub: Some("TLS certificates of uptime checks"),
		});
	}
	stat_strip("Infrastructure figures", &stats)
}

fn place_row(ctx: &TeamCtx, p: &Place) -> Vec<Markup> {
	let team = ctx.team.id;
	vec![
		html! {
			span class="ui-infra-what" {
				span class="ui-infra-what-name" {
					(dot(&p.status))
					a class="font-medium underline-offset-4 hover:underline" href=(resource_href(team, p.project_id, &p.kind, p.id)) { (p.name) }
				}
				span class="ui-row-sub" { (kind_label(&p.kind)) " · " (p.project_name) " / " (p.environment_name) }
			}
		},
		html! { a class="underline-offset-4 hover:underline" href=(detail_url(team, p.server_id)) { (p.server_name) } },
		html! {
			@if p.networks.is_empty() {
				span class="text-muted-foreground" { "None" }
			} @else {
				(p.networks.join(", "))
			}
		},
		html! {
			@if let Some(url) = &p.url {
				a class="font-mono text-xs underline-offset-4 hover:underline" href=(url) { (url.trim_start_matches("http://")) }
			} @else {
				span class="text-muted-foreground" { "Internal only" }
			}
		},
	]
}

fn what_runs_where(ctx: &TeamCtx, places: &[Place]) -> Markup {
	let rows: Vec<Vec<Markup>> = places.iter().map(|p| place_row(ctx, p)).collect();
	if rows.is_empty() {
		let can_create = ctx.perms.can(Action::Create, Resource::Project);
		let projects = format!("/teams/{}/projects", ctx.team.id);
		let go = can_create.then(|| {
			Button::link("Go to projects", &projects)
				.variant(Variant::Primary)
				.render()
		});
		return region_card("What runs where")
			.body(empty_state(
				"rocket",
				"Nothing runs yet",
				Some("A resource shows up here with its server, its networks and its address as soon as you make one."),
				go.as_ref(),
			))
			.render();
	}
	// The card is the fold: its own padding moves inside it.
	Card::new()
		.flush()
		.class("[&>.cn-card-body]:p-0")
		.body(html! {
			details class="ui-infra-where" {
				summary class="cn-card-head px-[22px] pt-5 pb-2" {
					h2 class="cn-card-title" { "What runs where" }
					span class="ui-infra-note" { (fmt::counted(places.len(), "resource")) }
				}
				div class="grid gap-5 px-[var(--card-pad)] pt-1 pb-[var(--card-pad)]" {
					(table(
						"what-runs-where",
						"Every resource with its server, networks and address",
						&["Resource", "Server", "Networks", "Address"],
						&rows,
					))
				}
			}
		})
		.render()
}

pub(super) async fn page(State(s): State<AppState>, ctx: TeamCtx) -> Result<Markup, Response> {
	let overview = service::overview(&s, ctx.user.id, ctx.team.id)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	let top = podkit_core::metrics::service::busiest(&s.db, ctx.user.id, ctx.team.id)
		.await
		.unwrap_or_default();
	let health = health::for_team(&s.db, ctx.team.id)
		.await
		.map_err(|e| error::page(&ctx, &ServerError::from(e)))?;
	let draining = podkit_core::moves::draining_servers(&s.db, ctx.team.id)
		.await
		.map_err(|e| error::page(&ctx, &ServerError::from(e)))?;
	let checks = if ctx.perms.can(Action::Read, Resource::Uptime) {
		Some(
			uptime::service::checks(&s.db, ctx.user.id, ctx.team.id)
				.await
				.map_err(|e| error::page(&ctx, &e))?,
		)
	} else {
		None
	};
	let expiring = checks
		.as_deref()
		.map(|c| expiring(c, time::OffsetDateTime::now_utc()));
	let attention = attention(
		&ctx,
		&overview,
		&health,
		&draining,
		expiring.as_deref().unwrap_or_default(),
	);
	let servers_url = list_url(ctx.team.id);
	let all_servers = Button::link("All servers", &servers_url)
		.size(Size::Small)
		.render();
	let server_rows = html! {
		ul class="ui-infra-list" {
			@for card in &overview.servers {
				(server_row(
					&ctx,
					&overview,
					card,
					health.get(&card.server.id).and_then(|a| a.state),
					draining.contains(&card.server.id),
				))
			}
		}
	};
	let setup_url = setup_url(ctx.team.id);
	let add_url = format!("{servers_url}?add=true");
	let body = html! {
		div class="ui-page-body" {
			(PageHead::new("Infrastructure")
				.description("The servers and networks your projects run on.")
				.actions(html! {
					@if !overview.setup.steps.is_empty() && !overview.setup.shown() {
						(Button::link("Setup", &setup_url))
					}
					@if ctx.perms.can(Action::Create, Resource::Server) {
						(Button::link("Add server", &add_url).variant(Variant::Primary).icon(chad::PLUS))
					}
				}))
			(tabs(ctx.team.id, Tab::Overview))
			(figures(&overview, &health, draining.len(), expiring.as_ref().map(Vec::len)))
			@if overview.setup.shown() { (setup::checklist(&ctx, &overview.setup)) }
			div class=(if attention.is_some() { "ui-infra-cols" } else { "ui-infra" }) {
				(region_card("Servers")
					.action(html! { div class="ui-card-action" { (all_servers) } })
					.body(server_rows))
				@if let Some(attention) = &attention { (attention) }
			}
			(busiest::section(&ctx, &top))
			(what_runs_where(&ctx, &overview.places))
		}
	};
	Ok(app_page(&ctx, "Infrastructure", &crumbs(&ctx), &body))
}
