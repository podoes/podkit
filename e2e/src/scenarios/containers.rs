//! What runs on a node, from its Podman.

use anyhow::Result;

use crate::ctx::Ctx;

const PS: &str = "podman ps -a --format '{{.Names}} {{.State}}'";

/// `(name, state)` of every container of the application on `node`, stopped ones included.
pub async fn containers(ctx: &Ctx, node: &str, app: &str) -> Result<Vec<(String, String)>> {
	let cmd = if node == "rootful" {
		PS.to_owned()
	} else {
		format!(
			"cd /tmp && runuser -u podkit -- env XDG_RUNTIME_DIR=/run/user/$(id -u podkit) {PS}"
		)
	};
	let tag = format!("app-{app}");
	Ok(ctx
		.nodes
		.ssh(node, &cmd)
		.await?
		.lines()
		.filter_map(|l| l.split_once(' '))
		.filter(|(name, _)| {
			name.match_indices(&tag)
				.any(|(i, _)| !name[i + tag.len()..].starts_with(|c: char| c.is_ascii_digit()))
		})
		.map(|(n, s)| (n.to_owned(), s.to_owned()))
		.collect())
}

pub async fn running(ctx: &Ctx, node: &str, app: &str) -> Result<usize> {
	Ok(containers(ctx, node, app)
		.await?
		.iter()
		.filter(|(_, state)| state == "running")
		.count())
}
