//! What runs on a node, from its Podman.

use anyhow::Result;

use crate::ctx::Ctx;

pub const TRAEFIK: &str = "podkit-traefik";
pub const PODGATE: &str = "podkit-podgate";
const PS: &str = "ps -a --format '{{.Names}} {{.State}}'";

/// Runs a `podman` command line on `node`, as root on the rootful node and as `podkit` elsewhere.
pub async fn podman(ctx: &Ctx, node: &str, args: &str) -> Result<String> {
	let cmd = if node == "rootful" {
		format!("podman {args}")
	} else {
		format!(
			"cd /tmp && runuser -u podkit -- env XDG_RUNTIME_DIR=/run/user/$(id -u podkit) podman {args}"
		)
	};
	ctx.nodes.ssh(node, &cmd).await
}

/// `repository:tag` of every image on `node`.
pub async fn images(ctx: &Ctx, node: &str) -> Result<Vec<String>> {
	Ok(
		podman(ctx, node, "images --format '{{.Repository}}:{{.Tag}}'")
			.await?
			.lines()
			.map(str::to_owned)
			.collect(),
	)
}

/// `(name, state)` of every container on `node`, stopped ones included.
async fn all(ctx: &Ctx, node: &str) -> Result<Vec<(String, String)>> {
	Ok(podman(ctx, node, PS)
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
