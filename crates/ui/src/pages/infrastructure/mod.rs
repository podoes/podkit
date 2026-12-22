//! Infrastructure: one place that shows what runs where, and the guided setup that gets a
//! team there. The sidebar lists this section's pages (Servers, Networks, Keys, Registries,
//! Git providers, Security, S3 destinations); this folder owns the pages that are not
//! anyone else's:
//!
//! - `overview`: per server its state, proxy, networks, residents, scanner and load, then
//!   the "what runs where" table. A **Monitor** surface.
//! - `networks`: every network of every server, with who is on it.
//! - `setup`: the six-step guide, a **Configure** surface, and the checklist the overview
//!   shows until it is done or dismissed.
//!
//! The page reads and acts only through `infrastructure::service`, which checks the
//! permission and the team, so another team's id is a 404 like any other.

use axum::Router;
use axum::routing::{get, post};
use maud::Markup;

use crate::components::{self, TabItem};
use crate::extract::TeamCtx;
use crate::layout::Crumb;
use podkit_core::ids::TeamId;
use podkit_core::state::AppState;

mod busiest;
mod networks;
mod overview;
pub(crate) use overview::{kind_label, resource_href, state_of};
mod setup;
#[cfg(test)]
mod tests;

const BASE: &str = "/teams/{team_id}/infrastructure";

pub fn router() -> Router<AppState> {
	let at = |path: &str| format!("{BASE}{path}");
	Router::new()
		.route(BASE, get(overview::page))
		.route(&at("/networks"), get(networks::page))
		.route(&at("/setup"), get(setup::page))
		.route(&at("/setup/dismiss"), post(setup::dismiss))
		.route(&at("/setup/reopen"), post(setup::reopen))
		.route(&at("/setup/skip/{item}"), post(setup::skip))
		.route(&at("/setup/unskip/{item}"), post(setup::unskip))
}

/// The pages of the servers area, as the tabs each of them shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tab {
	Overview,
	Servers,
	Networks,
	Firewall,
}

pub(crate) fn tabs(team: TeamId, active: Tab) -> Markup {
	let overview = overview_url(team);
	let servers = crate::pages::servers::list_url(team);
	let networks = format!("{overview}/networks");
	let firewall = format!("{overview}/firewall");
	let item = |tab, label, href| TabItem {
		label,
		href,
		current: tab == active,
	};
	components::tabs(
		"Infrastructure sections",
		&[
			item(Tab::Overview, "Overview", &overview),
			item(Tab::Servers, "Servers", &servers),
			item(Tab::Networks, "Networks", &networks),
			item(Tab::Firewall, "Firewall", &firewall),
		],
	)
}

pub(crate) fn overview_url(team: TeamId) -> String {
	format!("/teams/{team}/infrastructure")
}

pub(crate) fn setup_url(team: TeamId) -> String {
	format!("/teams/{team}/infrastructure/setup")
}

fn crumbs<'a>(ctx: &TeamCtx) -> Vec<Crumb<'a>> {
	vec![("Infrastructure", Some(overview_url(ctx.team.id)))]
}
