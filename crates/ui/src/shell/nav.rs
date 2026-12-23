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
	/// The page is a preview of something that is coming later.
	pub soon: bool,
}

pub fn item(label: &'static str, href: String, icon: &'static str) -> NavItem {
	NavItem {
		label,
		href,
		icon,
		soon: false,
	}
}

fn soon(label: &'static str, href: String, icon: &'static str) -> NavItem {
	NavItem {
		soon: true,
		..item(label, href, icon)
	}
}

/// A collapsible group of a place's sidebar ("Connections", "Scale").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaceGroup {
	pub label: &'static str,
	pub icon: &'static str,
	pub items: Vec<NavItem>,
}

/// The sidebar's top places. Monitoring is one entry for what the team watches, whose pages
/// are listed under it ([`monitoring_items`]); Servers' own pages are tabs of it too.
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
	if can(Resource::Project) {
		items.push(soon("Sandboxes", format!("{base}/sandboxes"), "terminal"));
	}
	if let Some(first) = monitoring_items(ctx).into_iter().next() {
		items.push(item("Monitoring", first.href, "activity"));
	}
	items
}

/// The pages Monitoring stands for, the one it opens first.
pub fn monitoring_items(ctx: &TeamCtx) -> Vec<NavItem> {
	let base = format!("/teams/{}", ctx.team.id);
	let can = |resource| ctx.perms.can(Action::Read, resource);
	[
		(Resource::Logs, "Logs", "logs", "scroll-text"),
		(Resource::Uptime, "Uptime", "uptime", "globe"),
		(Resource::Cron, "Scheduled jobs", "cron", "clock"),
	]
	.into_iter()
	.filter(|(resource, ..)| can(*resource))
	.map(|(_, label, page, icon)| item(label, format!("{base}/{page}"), icon))
	.collect()
}

/// The pages that belong to Servers, which are tabs of its page.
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

/// The settings sidebar: the team, what it connects to, this installation and the person.
/// The one list of settings pages; a group with nothing the role may open is left out.
#[allow(clippy::too_many_lines, reason = "one table of the settings pages")]
pub fn settings_groups(ctx: &TeamCtx) -> Vec<PlaceGroup> {
	let base = format!("/teams/{}", ctx.team.id);
	let can = |resource| ctx.perms.can(Action::Read, resource);
	let to = |path: &str| format!("{base}{path}");

	let mut team = vec![item("General", to("/settings"), "settings")];
	if can(Resource::Membership) {
		team.push(item("Members", to("/members"), "users"));
	}
	team.push(soon("Policies", to("/settings/policies"), "shield"));
	team.push(item(
		"Single sign-on",
		to("/settings/authentication"),
		"lock",
	));
	team.push(item("API tokens", to("/settings/api-tokens"), "terminal"));
	if can(Resource::SecretProvider) {
		team.push(item(
			"Secret providers",
			to("/settings/secret-providers"),
			"key-round",
		));
	}
	if can(Resource::Role) {
		team.push(item("Roles", to("/settings/roles"), "key-round"));
	}
	team.push(item("Registration", to("/settings/registration"), "shield"));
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
	}
	if can(Resource::Backup) {
		connections.push(item("S3 destinations", to("/backup-targets"), "cloud"));
	}
	if can(Resource::Volume) {
		connections.push(soon("Volume sources", to("/volume-sources"), "hard-drive"));
	}
	if can(Resource::Notification) {
		connections.push(item("Notifications", to("/settings/notifications"), "bell"));
	}
	if can(Resource::Domain) {
		connections.push(item("Cloudflare", to("/cloudflare"), "cloud"));
	}
	connections.push(item("Tailscale", to("/settings/tailscale"), "network"));
	if can(Resource::Model) {
		connections.push(item(
			"Hugging Face token",
			to("/models/settings"),
			"key-round",
		));
	}

	let mut here = Vec::new();
	if ctx.instance_admin {
		here.push(item(
			"Administration",
			to("/settings/administration"),
			"shield",
		));
	}
	if can(Resource::Scan) {
		here.push(item("Security", to("/security"), "shield"));
	}
	if ctx.perms.can(Action::Create, Resource::Project) {
		here.push(item("As code", to("/import"), "file-text"));
		here.push(item("Import", to("/settings/import"), "upload"));
	}
	if can(Resource::Server) {
		here.push(item("Builds", to("/settings/builds"), "wrench"));
	}

	let you = vec![
		item("Profile", to("/account"), "user"),
		item("Sign-in and security", to("/account/security"), "lock"),
		item("Appearance", to("/settings/appearance"), "sun"),
	];

	[
		("Team", "users", team),
		("Connections", "link", connections),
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

/// The places outside settings that the palette offers: the sidebar's, with Monitoring's pages
/// by name, and the server pages.
pub fn places(ctx: &TeamCtx) -> Vec<NavItem> {
	let mut items: Vec<NavItem> = main_items(ctx)
		.into_iter()
		.filter(|i| i.label != "Monitoring")
		.collect();
	items.extend(monitoring_items(ctx));
	items.extend(server_items(ctx));
	items
}

/// The sidebar's place or settings page the request is on: the longest match of both lists, so
/// `/models/settings` is a settings page and not Models. The flag says it is a settings page.
pub fn location(ctx: &TeamCtx) -> Option<(String, bool)> {
	location_of(ctx, &ctx.path)
}

/// [`location`] for another path than the request's: what re-renders the sidebar is told the
/// page it is on.
pub fn location_of(ctx: &TeamCtx, at: &str) -> Option<(String, bool)> {
	let places = places(ctx);
	let settings = settings_items(ctx);
	// Presets is the second tab of Templates and has no entry of its own.
	let templates = format!("/teams/{}/templates", ctx.team.id);
	let presets = format!("/teams/{}/presets", ctx.team.id);
	let path = if is_on(at, &presets) { &templates } else { at };
	let best = current(places.iter().chain(&settings), path)?;
	Some((best.to_owned(), settings.iter().any(|i| i.href == best)))
}

/// The entry that stands for the settings pages: the sliders button and the phone tab.
pub fn settings_entry(ctx: &TeamCtx) -> NavItem {
	item(
		"Settings",
		format!("/teams/{}/settings", ctx.team.id),
		"sliders-horizontal",
	)
}

/// The sidebar place that stands for the page `href` of the palette's lists: a page of
/// Monitoring or of Servers marks its one entry.
pub fn main_entry(ctx: &TeamCtx, href: &str) -> String {
	let stands_for = |label: &str| {
		main_items(ctx)
			.into_iter()
			.find(|i| i.label == label)
			.map(|i| i.href)
	};
	let entry = if monitoring_items(ctx).iter().any(|i| i.href == href) {
		stands_for("Monitoring")
	} else if server_items(ctx).iter().any(|i| i.href == href) {
		stands_for("Servers")
	} else {
		None
	};
	entry.unwrap_or_else(|| href.to_owned())
}

/// The phone's tab bar: projects, servers, models, monitoring and settings. Templates and
/// Sandboxes are a row over the projects (`header::phone_strip`).
pub fn tab_items(ctx: &TeamCtx) -> Vec<NavItem> {
	let main = main_items(ctx);
	let take = |label| main.iter().find(|i| i.label == label).cloned();
	["Projects", "Servers", "Models", "Monitoring"]
		.into_iter()
		.filter_map(take)
		.chain([settings_entry(ctx)])
		.collect()
}

/// The entry of [`tab_items`] the request is on: every settings page marks "Settings", a
/// page of Servers or Monitoring its tab, and Templates and Sandboxes mark "Projects".
pub fn tab_current(ctx: &TeamCtx) -> Option<String> {
	let (best, settings) = location(ctx)?;
	if settings {
		return Some(settings_entry(ctx).href);
	}
	let base = format!("/teams/{}", ctx.team.id);
	if best == format!("{base}/templates") || best == format!("{base}/sandboxes") {
		return Some(format!("{base}/projects"));
	}
	Some(main_entry(ctx, &best))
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
