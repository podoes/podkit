//! What runs on a node, from its Podman.

use anyhow::Result;

use crate::ctx::Ctx;

pub const TRAEFIK: &str = "podkit-traefik";
pub const PODGATE: &str = "podkit-podgate";
/// `systemctl --user` for the `podkit` user of a node, whose agent is a user unit that restarts
/// itself two seconds after it dies.
pub const AGENT: &str = "cd /tmp && runuser -u podkit -- env XDG_RUNTIME_DIR=/run/user/$(id -u podkit) systemctl --user";
const PS: &str = "podman ps -a --format '{{.Names}} {{.State}}'";

/// `(name, state)` of every container on `node`, stopped ones included.
async fn all(ctx: &Ctx, node: &str) -> Result<Vec<(String, String)>> {
	let cmd = if node == "rootful" {
		PS.to_owned()
	} else {
		format!(
			"cd /tmp && runuser -u podkit -- env XDG_RUNTIME_DIR=/run/user/$(id -u podkit) {PS}"
		)
	};
	Ok(ctx
		.nodes
		.ssh(node, &cmd)
		.await?
		.lines()
		.filter_map(|l| l.split_once(' '))
		.map(|(n, s)| (n.to_owned(), s.to_owned()))
		.collect())
}

/// `(name, state)` of every container of the application on `node`, stopped ones included.
pub async fn containers(ctx: &Ctx, node: &str, app: &str) -> Result<Vec<(String, String)>> {
	let tag = format!("app-{app}");
	Ok(all(ctx, node)
		.await?
		.into_iter()
		.filter(|(name, _)| {
			name.match_indices(&tag)
				.any(|(i, _)| !name[i + tag.len()..].starts_with(|c: char| c.is_ascii_digit()))
		})
		.collect())
}

/// The ingress proxies running on `node` (`podkit-traefik`, `podkit-podgate`), by name.
pub async fn proxies(ctx: &Ctx, node: &str) -> Result<Vec<String>> {
	let mut names: Vec<String> = all(ctx, node)
		.await?
		.into_iter()
		.filter(|(name, state)| state == "running" && (name == TRAEFIK || name == PODGATE))
		.map(|(name, _)| name)
		.collect();
	names.sort();
	Ok(names)
}

pub async fn running(ctx: &Ctx, node: &str, app: &str) -> Result<usize> {
	Ok(containers(ctx, node, app)
		.await?
		.iter()
		.filter(|(_, state)| state == "running")
		.count())
}
