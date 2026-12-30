//! The crate `podkit-fleet` without podkit: its example runs a game server on a host of its own.

use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use tokio::process::Command;

use crate::ctx::Ctx;

const NODE: &str = "rootless";
/// Not `podkit`, whose agent on this node belongs to the other scenarios.
const USER: &str = "panel";

async fn run(program: &PathBuf, args: &[&str]) -> Result<String> {
	let out = Command::new(program)
		.args(args)
		.output()
		.await
		.with_context(|| format!("run {}", program.display()))?;
	let printed = String::from_utf8_lossy(&out.stdout).into_owned();
	println!("{printed}");
	ensure!(
		out.status.success(),
		"{}: {}",
		program.display(),
		String::from_utf8_lossy(&out.stderr).trim()
	);
	Ok(printed)
}

pub async fn game_panel(ctx: &Ctx) -> Result<()> {
	let bins = std::env::current_exe()?
		.parent()
		.context("the scenarios have no folder")?
		.to_owned();
	let tmp = std::env::temp_dir().join(format!("game-panel-{}", ctx.run_id));
	std::fs::create_dir_all(&tmp)?;
	let (key, backup) = (tmp.join("key"), tmp.join("world.tar.gz"));
	let text = |p: &PathBuf| p.to_string_lossy().into_owned();
	run(
		&"ssh-keygen".into(),
		&["-q", "-t", "ed25519", "-N", "", "-f", &text(&key)],
	)
	.await?;
	let public = std::fs::read_to_string(tmp.join("key.pub"))?;
	ctx.nodes
		.ssh(
			NODE,
			&format!(
				"install -d -m 700 -o {USER} /home/{USER}/.ssh \
				 && echo '{}' > /home/{USER}/.ssh/authorized_keys \
				 && chown {USER} /home/{USER}/.ssh/authorized_keys",
				public.trim()
			),
		)
		.await
		.context("authorize the key")?;

	run(
		&bins.join("game-panel"),
		&[
			ctx.nodes.ip(NODE)?,
			USER,
			&text(&key),
			&text(&bins),
			&text(&backup),
		],
	)
	.await?;

	let archive = std::fs::File::open(&backup).context("open the backup")?;
	let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(archive));
	let mut world = String::new();
	for entry in archive.entries()? {
		let mut entry = entry?;
		if entry.path()?.ends_with("world") {
			std::io::Read::read_to_string(&mut entry, &mut world)?;
		}
	}
	ensure!(world == "a castle\n", "the backup holds {world:?}");

	let left = ctx
		.nodes
		.ssh(
			NODE,
			&format!(
				"cd /tmp && runuser -u {USER} -- env XDG_RUNTIME_DIR=/run/user/$(id -u {USER}) \
				 sh -c 'podman ps -aq && podman volume ls -q'"
			),
		)
		.await?;
	ensure!(left.trim().is_empty(), "left on the server: {left}");
	Ok(())
}
