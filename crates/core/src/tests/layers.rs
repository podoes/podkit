//! Which module of this crate may use which. The modules stand in layers, and one may use its own
//! layer and those before it. What points up today is listed in `UPWARD`, which only gets shorter.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;

use regex::Regex;

/// Lowest first.
const LAYERS: [(&str, &str); 6] = [
	(
		"base",
		"change client_ip config db error ids keygen run_flag validate",
	),
	("fleet", "agents"),
	(
		"platform",
		"audit auth avatars billing control_plane_backup egress jobs logos logs members net notifications openapi quotas scanning scope secret_rotation ssh_keys sso state teams throttle two_factor",
	),
	(
		"servers",
		"cloudflare dns_providers edge firewall health_gate log_search placement request_log servers",
	),
	(
		"resources",
		"access_rules admin applications auto_update autodeploy backups buckets builds canary cron databases deployments domains env_vars environments external_resources failover git_providers infrastructure links mcp_servers metrics model_files models networks policies predeploy projects registries replicas sandboxes secret_providers shared_env sleep stacks tailscale terminal uploads uptime volume_backups volume_sources volumes",
	),
	(
		"features",
		"bundle catalog iac importers maintenance mcp moves presets previews quadlet routes search sidebar templates webhooks",
	),
];

/// Today's exceptions: a module, and the one it uses from a layer above its own. Sorted.
const UPWARD: &[(&str, &str)] = &[
	("agents", "quotas"),
	("agents", "sandboxes"),
	("agents", "servers"),
	("agents", "ssh_keys"),
	("agents", "state"),
	("applications", "moves"),
	("applications", "previews"),
	("audit", "projects"),
	("auth", "sandboxes"),
	("auth", "servers"),
	("auth", "terminal"),
	("backups", "moves"),
	("backups", "routes"),
	("builds", "moves"),
	("cloudflare", "applications"),
	("control_plane_backup", "backups"),
	("control_plane_backup", "servers"),
	("databases", "moves"),
	("deployments", "moves"),
	("deployments", "previews"),
	("dns_providers", "backups"),
	("dns_providers", "domains"),
	("domains", "moves"),
	("edge", "applications"),
	("edge", "deployments"),
	("egress", "servers"),
	("environments", "moves"),
	("error", "throttle"),
	("failover", "moves"),
	("git_providers", "previews"),
	("git_providers", "webhooks"),
	("health_gate", "applications"),
	("health_gate", "deployments"),
	("jobs", "autodeploy"),
	("jobs", "backups"),
	("jobs", "buckets"),
	("jobs", "bundle"),
	("jobs", "canary"),
	("jobs", "cron"),
	("jobs", "databases"),
	("jobs", "deployments"),
	("jobs", "environments"),
	("jobs", "model_files"),
	("jobs", "models"),
	("jobs", "moves"),
	("jobs", "previews"),
	("jobs", "secret_providers"),
	("jobs", "servers"),
	("jobs", "stacks"),
	("jobs", "tailscale"),
	("jobs", "uptime"),
	("jobs", "volume_backups"),
	("logos", "templates"),
	("logs", "secret_providers"),
	("model_files", "moves"),
	("notifications", "applications"),
	("notifications", "cron"),
	("notifications", "servers"),
	("placement", "moves"),
	("policies", "templates"),
	("projects", "templates"),
	("quotas", "applications"),
	("quotas", "buckets"),
	("quotas", "builds"),
	("quotas", "canary"),
	("quotas", "databases"),
	("quotas", "policies"),
	("quotas", "projects"),
	("quotas", "replicas"),
	("request_log", "applications"),
	("scope", "applications"),
	("scope", "backups"),
	("scope", "cron"),
	("scope", "databases"),
	("scope", "environments"),
	("scope", "git_providers"),
	("scope", "models"),
	("scope", "projects"),
	("scope", "registries"),
	("scope", "servers"),
	("scope", "stacks"),
	("servers", "applications"),
	("servers", "canary"),
	("servers", "databases"),
	("servers", "failover"),
	("servers", "links"),
	("servers", "replicas"),
	("servers", "sleep"),
	("servers", "terminal"),
	("shared_env", "previews"),
	("ssh_keys", "servers"),
	("stacks", "moves"),
	("state", "servers"),
	("teams", "admin"),
	("teams", "networks"),
	("teams", "sandboxes"),
	("teams", "servers"),
	("uploads", "bundle"),
	("uploads", "moves"),
	("volume_backups", "moves"),
	("volumes", "moves"),
];

/// Paths relative to `src` and the text of every file that is not a test.
fn sources() -> Vec<(String, String)> {
	fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, String)>) {
		for entry in std::fs::read_dir(dir).unwrap() {
			let path = entry.unwrap().path();
			let name = path.strip_prefix(root).unwrap().to_string_lossy();
			if name.to_lowercase().contains("test") {
				continue;
			}
			if path.is_dir() {
				walk(root, &path, out);
			} else if path.extension().is_some_and(|e| e == "rs") {
				let text = std::fs::read_to_string(&path).unwrap();
				out.push((name.into_owned(), text));
			}
		}
	}
	let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
	let mut out = Vec::new();
	walk(&root, &root, &mut out);
	out
}

/// The first segment of each item directly inside every `use crate::{…}`.
fn grouped(text: &str) -> Vec<&str> {
	let mut out = Vec::new();
	for (at, open) in text.match_indices("use crate::{") {
		let body = &text[at + open.len()..];
		let (mut depth, mut start) = (0, 0);
		for (i, c) in body.char_indices() {
			let ends = depth == 0 && matches!(c, ',' | '}');
			if ends {
				out.push(body[start..i].trim().split("::").next().unwrap());
				start = i + 1;
			}
			match c {
				'{' => depth += 1,
				'}' if ends => break,
				'}' => depth -= 1,
				_ => {}
			}
		}
	}
	out
}

#[test]
fn a_module_uses_no_layer_above_its_own() {
	let layer: HashMap<&str, usize> = LAYERS
		.iter()
		.enumerate()
		.flat_map(|(i, (_, modules))| modules.split(' ').map(move |m| (m, i)))
		.collect();
	let files = sources();
	let lib = &files.iter().find(|(name, _)| name == "lib.rs").unwrap().1;
	let modules: BTreeSet<&str> = lib
		.lines()
		.filter_map(|l| l.strip_prefix("pub mod ")?.strip_suffix(';'))
		.filter(|m| *m != "tests")
		.collect();
	for name in &modules {
		assert!(
			layer.contains_key(name),
			"{name} is in no layer: add it to LAYERS"
		);
	}

	let inline_tests = Regex::new(r"#\[cfg\(test\)\]\s*(pub )?mod \w+ \{").unwrap();
	let comment = Regex::new(r"(?m)^\s*//.*$").unwrap();
	let path = Regex::new(r"crate::(\w+)").unwrap();
	let mut found = BTreeSet::new();
	for (file, text) in &files {
		let user = file.split('/').next().unwrap().trim_end_matches(".rs");
		if !modules.contains(user) {
			continue;
		}
		let end = inline_tests.find(text).map_or(text.len(), |m| m.start());
		let text = comment.replace_all(&text[..end], "");
		let direct = path
			.captures_iter(&text)
			.map(|c| c.get(1).unwrap().as_str());
		for used in direct.chain(grouped(&text)) {
			if modules.contains(used) && layer[used] > layer[user] {
				found.insert((user.to_owned(), used.to_owned()));
			}
		}
	}

	let listed: BTreeSet<(String, String)> = UPWARD
		.iter()
		.map(|(user, used)| ((*user).to_owned(), (*used).to_owned()))
		.collect();
	let mut wrong = Vec::new();
	for (user, used) in found.difference(&listed) {
		wrong.push(format!(
			"{user} uses {used}, a layer above it: move the shared part down, or pass it in"
		));
	}
	for (user, used) in listed.difference(&found) {
		wrong.push(format!(
			"{user} no longer uses {used}: delete it from UPWARD"
		));
	}
	assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
