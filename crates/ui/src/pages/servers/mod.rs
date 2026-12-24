//! Servers: the team's podman hosts as cards with live figures, adding one in a stepped
//! dialog, and a server's pages: Overview (status, hardware, load, drain, bootstrap log),
//! Containers, Networks, Volumes, Firewall and Settings, with the sampler's charts one step
//! behind the Overview.
//!
//! The SSH private key is write-only: it travels from the form to the create action and is
//! never rendered back, into HTML or into a signal.

use axum::Router;
use maud::{Markup, html};

use crate::components::{Status, TabItem, Tone, state_mark, tabs};
use crate::extract::TeamCtx;
use crate::layout::Crumb;
use podkit_core::ids::{ServerId, TeamId};
use podkit_core::servers::health::State as Health;
use podkit_core::servers::{Server, ServerStatus};
use podkit_core::state::AppState;

mod address;
mod availability;
mod detail;
pub(crate) use detail::header;
pub(crate) use usage::percent;
mod contents;
mod drain;
mod grants;
mod host;
#[cfg(test)]
mod host_tests;
mod key_picker;
mod list;
mod monitoring;
mod proxy;
mod settings_page;
#[cfg(test)]
mod tests;
mod tunnel;
mod usage;

pub fn router() -> Router<AppState> {
	Router::new()
		.merge(list::router())
		.merge(detail::router())
		.merge(contents::router())
		.merge(host::router())
		.merge(settings_page::router())
		.merge(drain::router())
		.merge(grants::router())
		.merge(monitoring::router())
		.merge(proxy::router())
		.merge(tunnel::router())
		.merge(availability::router())
		.merge(address::router())
}

pub(crate) fn list_url(team: TeamId) -> String {
	format!("/teams/{team}/servers")
}

pub(crate) fn detail_url(team: TeamId, server: ServerId) -> String {
	format!("/teams/{team}/servers/{server}")
}

fn settings_url(team: TeamId, server: ServerId) -> String {
	format!("/teams/{team}/servers/{server}/settings")
}

fn monitoring_url(team: TeamId, server: ServerId) -> String {
	format!("/teams/{team}/servers/{server}/monitoring")
}

pub(crate) fn crumbs<'a>(ctx: &TeamCtx) -> Vec<Crumb<'a>> {
	vec![("Servers", Some(list_url(ctx.team.id)))]
}

fn host_port(server: &Server) -> String {
	if server.is_local {
		"this host".to_owned()
	} else {
		format!("{}:{}", server.hostname, server.ssh_port)
	}
}

pub(crate) fn local_badge() -> Markup {
	html! {
		span class=(Tone::Neutral.badge_class()) { "Local" }
	}
}

/// The one word for how a server is doing. What is wrong wins over what was asked for: an
/// unreachable server that is also draining reads as unreachable, because that is the thing
/// to act on.
pub(crate) fn server_state(
	status: ServerStatus,
	health: Option<Health>,
	draining: bool,
) -> (Status, &'static str) {
	match (status, health) {
		(ServerStatus::Unreachable, _) | (_, Some(Health::Down)) => {
			(Status::Unreachable, "Unreachable")
		}
		(ServerStatus::Pending, _) => (Status::Pending, "Pending"),
		(_, Some(Health::Suspect)) => (Status::Unreachable, "Suspect"),
		_ if draining => (Status::Unreachable, "Draining"),
		_ => (Status::Running, "Online"),
	}
}

pub(crate) fn server_mark(status: ServerStatus, health: Option<Health>, draining: bool) -> Markup {
	let (shape, word) = server_state(status, health, draining);
	state_mark(shape, word)
}

/// `512 MB`, `16 GB`, `1.5 TB`: sizes as the agent reports them, in MB.
fn human_mb(mb: u64) -> String {
	const GB: f64 = 1024.0;
	let v = mb as f64;
	let fmt = |x: f64, unit: &str| {
		let s = format!("{x:.1}");
		format!("{} {unit}", s.trim_end_matches('0').trim_end_matches('.'))
	};
	if v >= GB * GB {
		fmt(v / (GB * GB), "TB")
	} else if v >= GB {
		fmt(v / GB, "GB")
	} else {
		format!("{mb} MB")
	}
}

/// The hardware the agent last reported, one short phrase each: threads, RAM, disk and
/// GPUs. Empty until the agent has reported.
pub(crate) fn hardware_parts(server: &Server) -> Vec<String> {
	let Some(hw) = server.hardware.as_ref().map(|h| &h.0) else {
		return Vec::new();
	};
	let mut parts = Vec::new();
	if hw.cpu.threads > 0 {
		parts.push(format!("{} threads", hw.cpu.threads));
	}
	if hw.memory.total_mb > 0 {
		parts.push(format!("{} RAM", human_mb(hw.memory.total_mb)));
	}
	if let Some(disk) = hw.disks.iter().max_by_key(|d| d.total_mb) {
		parts.push(format!("{} disk", human_mb(disk.total_mb)));
	}
	for gpu in &hw.gpus {
		parts.push(format!("{} {}", gpu.name, human_mb(gpu.vram_mb)));
	}
	parts
}

/// The sections of a server's page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ServerTab {
	Overview,
	Containers,
	Networks,
	Volumes,
	Firewall,
	Settings,
}

fn server_tabs(team: TeamId, server: ServerId, active: ServerTab) -> Markup {
	let base = detail_url(team, server);
	let pages = [
		(ServerTab::Overview, "Overview", base.clone()),
		(
			ServerTab::Containers,
			"Containers",
			format!("{base}/containers"),
		),
		(ServerTab::Networks, "Networks", format!("{base}/networks")),
		(ServerTab::Volumes, "Volumes", format!("{base}/volumes")),
		(ServerTab::Firewall, "Firewall", format!("{base}/firewall")),
		(ServerTab::Settings, "Settings", settings_url(team, server)),
	];
	let items: Vec<TabItem<'_>> = pages
		.iter()
		.map(|(tab, label, href)| TabItem {
			label,
			href,
			current: *tab == active,
		})
		.collect();
	tabs("Server sections", &items)
}

#[cfg(test)]
mod unit {
	use super::*;

	#[test]
	fn sizes_read_in_the_largest_whole_unit() {
		assert_eq!(human_mb(512), "512 MB");
		assert_eq!(human_mb(16 * 1024), "16 GB");
		assert_eq!(human_mb(1536), "1.5 GB");
		assert_eq!(human_mb(2 * 1024 * 1024), "2 TB");
	}

	#[test]
	fn a_server_gets_one_word_and_trouble_wins() {
		let word = |status, health, draining| server_state(status, health, draining).1;
		assert_eq!(word(ServerStatus::Active, None, false), "Online");
		assert_eq!(
			word(ServerStatus::Active, Some(Health::Recovering), false),
			"Online"
		);
		assert_eq!(
			word(ServerStatus::Active, Some(Health::Suspect), true),
			"Suspect"
		);
		assert_eq!(
			word(ServerStatus::Active, Some(Health::Down), true),
			"Unreachable"
		);
		assert_eq!(
			word(ServerStatus::Active, Some(Health::Healthy), true),
			"Draining"
		);
		assert_eq!(word(ServerStatus::Pending, None, false), "Pending");
		assert_eq!(word(ServerStatus::Unreachable, None, true), "Unreachable");
	}
}
