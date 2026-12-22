//! The places a team member can go from anywhere: what the sidebar lists, what the settings
//! sidebar and the phone's tab bar hold, and what the command palette offers as pages. One
//! source, so they never disagree. A link the user may not use is not in it.

use crate::extract::TeamCtx;
use podkit_core::auth::permission::{Action, Resource};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NavItem {
	pub label: &'static str,
	pub href: String,
	pub icon: &'static str,
}

pub fn item(label: &'static str, href: String, icon: &'static str) -> NavItem {
	NavItem { label, href, icon }
}

/// A collapsible group of a place's sidebar ("Connections", "Scale").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaceGroup {
	pub label: &'static str,
	pub icon: &'static str,
	pub items: Vec<NavItem>,
}

/// The sidebar's top places: projects, servers, models and templates, then what the team
/// watches.
pub fn main_items(ctx: &TeamCtx) -> Vec<NavItem> {
	let base = format!("/teams/{}", ctx.team.id);
	let can = |resource| ctx.perms.can(Action::Read, resource);
	let mut items = Vec::new();
	if can(Resource::Project) {
		items.push(item("Projects", format!("{base}/projects"), "layout-grid"));
	}
	if can(Resource::Server) {
		items.push(item("Servers", format!("{base}/servers"), "server"));
	}
	if can(Resource::Model) {
		items.push(item("Models", format!("{base}/models"), "brain"));
	}
	if can(Resource::Project) {
		items.push(item("Templates", format!("{base}/templates"), "package"));
	}
	if can(Resource::Uptime) {
		items.push(item("Uptime", format!("{base}/uptime"), "globe"));
	}
	if can(Resource::Logs) {
		items.push(item("Logs", format!("{base}/logs"), "scroll-text"));
	}
	if can(Resource::Cron) {
		items.push(item("Scheduled jobs", format!("{base}/cron"), "clock"));
	}
	items
}

/// The pages that belong to Servers, listed under it while the request is on one of them.
pub fn server_items(ctx: &TeamCtx) -> Vec<NavItem> {
	let base = format!("/teams/{}", ctx.team.id);
	if !ctx.perms.can(Action::Read, Resource::Server) {
		return Vec::new();
	}
	vec![
		item("Overview", format!("{base}/infrastructure"), "activity"),
		item(
			"Networks",
			format!("{base}/infrastructure/networks"),
			"network",
		),
		item(
			"Firewall",
			format!("{base}/infrastructure/firewall"),
			"shield",
		),
	]
}

/// Servers, its pages and what the team watches: what the phone's "Servers" tab opens into, as
/// one row.
pub fn area_items(ctx: &TeamCtx) -> Vec<NavItem> {
	let main = main_items(ctx);
	let take = |label| main.iter().find(|i| i.label == label).cloned();
	take("Servers")
		.into_iter()
		.chain(server_items(ctx))
		.chain(take("Uptime"))
		.chain(take("Logs"))
		.chain(take("Scheduled jobs"))
		.collect()
}

/// The settings sidebar: the team, what it connects to, this installation and the person.
/// The one list of settings pages; a group with nothing the role may open is left out.
pub fn settings_groups(ctx: &TeamCtx) -> Vec<PlaceGroup> {
	let base = format!("/teams/{}", ctx.team.id);
	let can = |resource| ctx.perms.can(Action::Read, resource);
	let to = |path: &str| format!("{base}{path}");

	let mut team = vec![item("General", to("/settings"), "settings")];
	if can(Resource::Membership) {
		team.push(item("Members", to("/members"), "users"));
	}
	if can(Resource::Role) {
		team.push(item("Roles", to("/settings/roles"), "key-round"));
	}
	team.push(item("Registration", to("/settings/registration"), "shield"));
	team.push(item(
		"Authentication",
		to("/settings/authentication"),
		"lock",
	));
	team.push(item("API tokens", to("/settings/api-tokens"), "terminal"));
	if can(Resource::EnvVar) {
		team.push(item(
			"Shared variables",
			to("/settings/shared-variables"),
			"layers",
		));
	}
	if can(Resource::Quota) {
		team.push(item("Usage & limits", to("/settings/usage"), "activity"));
	}
	if can(Resource::Audit) {
		team.push(item("Audit log", to("/settings/audit"), "history"));
	}

	let mut connections = Vec::new();
	if can(Resource::GitProvider) {
		connections.push(item("Git providers", to("/git-providers"), "git-branch"));
	}
	if can(Resource::Registry) {
		connections.push(item("Registries", to("/registries"), "container"));
	}
	if can(Resource::SshKey) {
		connections.push(item("Keys", to("/keys"), "key-round"));
	}
	if can(Resource::Domain) {
		connections.push(item("DNS providers", to("/dns-providers"), "globe"));
		connections.push(item("Cloudflare", to("/cloudflare"), "cloud"));
	}
	if can(Resource::Backup) {
		connections.push(item("S3 destinations", to("/backup-targets"), "cloud"));
	}
	connections.push(item("Tailscale", to("/settings/tailscale"), "network"));
	if can(Resource::Model) {
		connections.push(item(
			"Hugging Face token",
			to("/models/settings"),
			"key-round",
		));
	}
	if can(Resource::Notification) {
		connections.push(item("Notifications", to("/settings/notifications"), "bell"));
	}

	let mut here = Vec::new();
	if can(Resource::Scan) {
		here.push(item("Security", to("/security"), "shield"));
	}
	if can(Resource::Server) {
		here.push(item("Builds", to("/settings/builds"), "wrench"));
	}
	if ctx.perms.can(Action::Create, Resource::Project) {
		here.push(item("Import", to("/settings/import"), "upload"));
	}
	if ctx.instance_admin {
		here.push(item(
			"Administration",
			to("/settings/administration"),
			"shield",
		));
	}

	let you = vec![
		item("Profile", to("/account"), "user"),
		item("Sign-in and security", to("/account/security"), "lock"),
		item("Appearance", to("/settings/appearance"), "sun"),
	];

	[
		("Team", "users", team),
		("Connections", "network", connections),
		("This podkit", "server", here),
		("You", "user", you),
	]
	.into_iter()
	.filter(|(_, _, items)| !items.is_empty())
	.map(|(label, icon, items)| PlaceGroup { label, icon, items })
	.collect()
}

/// Every settings page, in sidebar order.
pub fn settings_items(ctx: &TeamCtx) -> Vec<NavItem> {
	settings_groups(ctx)
		.into_iter()
		.flat_map(|g| g.items)
		.collect()
}

/// The places outside settings that the palette offers: the sidebar's and the server pages.
pub fn places(ctx: &TeamCtx) -> Vec<NavItem> {
	let mut items = main_items(ctx);
	items.extend(server_items(ctx));
	items
}

/// The sidebar's place or settings page the request is on: the longest match of both lists, so
/// `/models/settings` is a settings page and not Models. The flag says it is a settings page.
pub fn location(ctx: &TeamCtx) -> Option<(String, bool)> {
	let places = places(ctx);
	let settings = settings_items(ctx);
	// Presets is the second tab of Templates and has no entry of its own.
	let templates = format!("/teams/{}/templates", ctx.team.id);
	let presets = format!("/teams/{}/presets", ctx.team.id);
	let path = if is_on(&ctx.path, &presets) {
		&templates
	} else {
		&ctx.path
	};
	let best = current(places.iter().chain(&settings), path)?;
	Some((best.to_owned(), settings.iter().any(|i| i.href == best)))
}

/// The entry that stands for the settings pages: the sliders button and the phone tab.
pub fn settings_entry(ctx: &TeamCtx) -> NavItem {
	item(
		"Settings",
		format!("/teams/{}/settings", ctx.team.id),
		"settings",
	)
}

/// The phone tab for the servers area: Servers, or the first page of it the person may read.
fn area_entry(ctx: &TeamCtx) -> Option<NavItem> {
	area_items(ctx).into_iter().next()
}

/// The phone's tab bar: projects, the servers area, models, templates and settings.
pub fn tab_items(ctx: &TeamCtx) -> Vec<NavItem> {
	let main = main_items(ctx);
	let take = |label| main.iter().find(|i| i.label == label).cloned();
	take("Projects")
		.into_iter()
		.chain(area_entry(ctx))
		.chain(take("Models"))
		.chain(take("Templates"))
		.chain([settings_entry(ctx)])
		.collect()
}

/// The entry of [`tab_items`] the request is on: every settings page marks "Settings" and
/// every page of the servers area marks its tab.
pub fn tab_current(ctx: &TeamCtx) -> Option<String> {
	let (best, settings) = location(ctx)?;
	if settings {
		Some(settings_entry(ctx).href)
	} else if area_items(ctx).iter().any(|i| i.href == best) {
		area_entry(ctx).map(|i| i.href)
	} else {
		Some(best)
	}
}

/// The item whose page `path` is on: the longest href that is `path` or a parent of it,
/// so `/models/settings` marks the token page and not Models.
pub fn current<'a>(items: impl IntoIterator<Item = &'a NavItem>, path: &str) -> Option<&'a str> {
	items
		.into_iter()
		.filter(|i| is_on(path, &i.href))
		.max_by_key(|i| i.href.len())
		.map(|i| i.href.as_str())
}

/// Whether `path` is `href` or a page under it.
pub fn is_on(path: &str, href: &str) -> bool {
	path.strip_prefix(href)
		.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

#[cfg(test)]
mod tests {
	use super::*;

	fn items() -> Vec<NavItem> {
		vec![
			item("Models", "/teams/1/models".to_owned(), "brain"),
			item("Token", "/teams/1/models/settings".to_owned(), "key-round"),
			item("Projects", "/teams/1/projects".to_owned(), "folder"),
		]
	}

	#[test]
	fn the_longest_matching_href_is_current() {
		let items = items();
		assert_eq!(
			current(&items, "/teams/1/models/settings"),
			Some("/teams/1/models/settings")
		);
		assert_eq!(
			current(&items, "/teams/1/models/catalog/x"),
			Some("/teams/1/models")
		);
		assert_eq!(
			current(&items, "/teams/1/projects/7/apps/3"),
			Some("/teams/1/projects")
		);
	}

	#[test]
	fn a_longer_name_sharing_a_prefix_is_not_a_match() {
		let items = items();
		assert_eq!(current(&items, "/teams/1/projects-old"), None);
		assert_eq!(current(&items, "/teams/10/projects"), None);
	}
}
