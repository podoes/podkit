//! The `ServerBootstrap` job: installs or upgrades `podkit-agent` on a remote
//! server over ssh and waits until it answers with this build's version.

use std::path::{Path, PathBuf};

use proto::Stream;
use tokio_util::sync::CancellationToken;

use super::{Server, host_key_fingerprint};
use crate::agents::install::{self, FirewallHelper, Host};
use crate::agents::tunnel::{self, SshTarget};
use crate::ids::ServerId;
use crate::jobs::{self, Job, JobFailure, JobKind, LockKey, failed};
use crate::logs::JobLog;
use crate::state::AppState;

fn db_failed(e: &sqlx::Error) -> JobFailure {
	tracing::error!(error = %e, "server bootstrap database error");
	failed("database error")
}

/// Runs `fut` unless the job is cancelled first. Dropping the future kills any
/// ssh child it owns (`kill_on_drop`).
async fn cancellable<T>(
	cancel: &CancellationToken,
	fut: impl Future<Output = T>,
) -> Result<T, JobFailure> {
	tokio::select! {
		() = cancel.cancelled() => Err(JobFailure::Cancelled),
		out = fut => Ok(out),
	}
}

fn binary_candidates_for(dir: &Path, name: &str, arch: &str) -> Vec<PathBuf> {
	let mut candidates = vec![dir.join(format!("{name}-{arch}"))];
	if arch == std::env::consts::ARCH {
		candidates.push(dir.join(name));
	}
	candidates
}

async fn pick_binary(dir: &Path, arch: &str) -> Result<PathBuf, JobFailure> {
	pick_named(dir, "podkit-agent", arch).await
}

async fn pick_named(dir: &Path, name: &str, arch: &str) -> Result<PathBuf, JobFailure> {
	for candidate in binary_candidates_for(dir, name, arch) {
		if tokio::fs::try_exists(&candidate).await.unwrap_or(false) {
			return Ok(candidate);
		}
	}
	Err(failed(format!(
		"no {name} binary for {arch} in AGENT_BINARIES_DIR"
	)))
}

async fn note(log: &mut JobLog, line: &str) {
	log.push(Stream::System, line).await;
}

// --- the firewall helper (opt-in, root) ----------------------------------------------------

/// The opt-in is part of the host's one rule set, whichever of its rows bootstraps.
async fn wants_firewall_helper(db: &sqlx::PgPool, server: ServerId) -> bool {
	let Ok(kept) = crate::firewall::keeper(db, server).await else {
		return false;
	};
	crate::firewall::settings(db, kept.row)
		.await
		.is_ok_and(|s| s.install_helper)
}

/// Installs `podkit-firewall` as a root service, for a team that opted in.
async fn install_helper(
	state: &AppState,
	cancel: &CancellationToken,
	log: &mut JobLog,
	target: &SshTarget,
	arch: &str,
) -> Result<(), JobFailure> {
	note(log, "installing the firewall helper").await;
	let helper = cancellable(cancel, FirewallHelper::probe(target))
		.await?
		.map_err(|e| failed(e.to_string()))?;
	let binary = pick_named(&state.config.agent_binaries_dir, "podkit-firewall", arch).await?;
	cancellable(cancel, helper.install(target, &binary))
		.await?
		.map_err(|e| failed(e.to_string()))?;
	note(log, "the firewall helper is running").await;
	Ok(())
}

pub async fn run(
	state: &AppState,
	job: &Job,
	cancel: &CancellationToken,
	log: &mut JobLog,
) -> Result<(), JobFailure> {
	let mut server = super::find(&state.db, job.server_id)
		.await
		.map_err(|e| db_failed(&e))?
		.ok_or_else(|| failed("server no longer exists"))?;
	if server.is_local {
		return Err(failed("local server agent is managed by the operator"));
	}

	pin_host_key(state, cancel, log, &mut server).await?;
	let key = server
		.ssh_key_id
		.ok_or_else(|| failed("server has no ssh key"))?;
	let sealed = crate::ssh_keys::sealed_private_key(&state.db, key)
		.await
		.map_err(|e| db_failed(&e))?
		.ok_or_else(|| failed("the server's ssh key no longer exists"))?;
	let target = crate::agents::ssh_target(&server, &sealed, &state.secrets)
		.map_err(|e| failed(e.to_string()))?;
	let _ = crate::ssh_keys::touch(&state.db, key).await;

	note(log, "probing server").await;
	let host = cancellable(cancel, Host::probe(&target))
		.await?
		.map_err(|e| failed(e.to_string()))?;
	note(log, &format!("arch {}, home {}", host.arch(), host.home())).await;

	let binary = pick_binary(&state.config.agent_binaries_dir, host.arch()).await?;
	note(log, &format!("uploading {}", binary.display())).await;
	cancellable(cancel, install::upload_agent(&target, &binary))
		.await?
		.map_err(|e| failed(e.to_string()))?;

	note(log, "installing systemd unit").await;
	cancellable(
		cancel,
		install::install_unit(&target, &host, &server.podman_socket_path),
	)
	.await?
	.map_err(|e| failed(e.to_string()))?;

	let socket = host.agent_socket();
	super::set_agent_socket_path(&state.db, server.id, &socket)
		.await
		.map_err(|e| db_failed(&e))?;
	server.agent_socket_path = Some(socket);
	// A cached tunnel still points at the previous socket path or process.
	state.agents.forget(server.id);

	note(log, "waiting for the agent").await;
	cancellable(
		cancel,
		install::await_agent(|| state.agents.client(state, &server)),
	)
	.await?
	.map_err(|e| failed(e.to_string()))?;
	let version = install::VERSION;

	super::mark_bootstrapped(&state.db, server.id, version, host.arch())
		.await
		.map_err(|e| db_failed(&e))?;
	note(log, &format!("agent {version} is running")).await;
	// Also after a reinstall, which leaves the agent without the files. Best effort: `resend`
	// repeats it, and a deploy that needs a provider the agent lacks says so.
	match crate::dns_providers::sync_server(state, &server).await {
		Ok(0) => {}
		Ok(sent) => note(log, &format!("sent {sent} DNS provider(s)")).await,
		Err(why) => note(log, &format!("DNS providers were not sent: {why}")).await,
	}
	// Opt-in: the root helper of the server firewall. Its failure leaves the agent running.
	if wants_firewall_helper(&state.db, server.id).await {
		match install_helper(state, cancel, log, &target, host.arch()).await {
			Ok(()) => {}
			Err(JobFailure::Cancelled) => return Err(JobFailure::Cancelled),
			Err(JobFailure::Failed(why)) => {
				note(
					log,
					&format!("the firewall helper was not installed: {why}"),
				)
				.await;
			}
		}
	}
	// Best effort; the sync loop retries.
	if let Ok(client) = state.agents.client(state, &server).await {
		super::hardware::refresh(&state.db, server.id, &client).await;
	}
	Ok(())
}

async fn pin_host_key(
	state: &AppState,
	cancel: &CancellationToken,
	log: &mut JobLog,
	server: &mut Server,
) -> Result<(), JobFailure> {
	if server.host_key.is_none() {
		note(log, "scanning host key").await;
		let port = u16::try_from(server.ssh_port).map_err(|_| failed("invalid ssh port"))?;
		// The policy may have changed since the server was added, and the name's answer with it.
		state
			.outbound
			.resolve(&server.hostname, port)
			.await
			.map_err(|_| failed("podkit may not connect to this server's address"))?;
		let key = cancellable(cancel, tunnel::keyscan(&server.hostname, port))
			.await?
			.map_err(|e| failed(e.to_string()))?;
		super::set_host_key(&state.db, server.id, Some(&key))
			.await
			.map_err(|e| db_failed(&e))?;
		server.host_key = Some(key);
	}
	if let Some(fingerprint) = server.host_key.as_deref().and_then(host_key_fingerprint) {
		note(log, &format!("host key {fingerprint}")).await;
	}
	Ok(())
}

/// Enqueues a bootstrap for every remote server whose agent differs from this
/// build, which is how agents are upgraded.
pub async fn enqueue_outdated(state: &AppState) -> Result<(), sqlx::Error> {
	let ids = sqlx::query_scalar!(
		r#"
			SELECT id AS "id: ServerId" FROM servers
			WHERE NOT is_local AND agent_version IS DISTINCT FROM $1
		"#,
		install::VERSION
	)
	.fetch_all(&state.db)
	.await?;

	for id in ids {
		if jobs::active_exists(&state.db, JobKind::ServerBootstrap, id.0).await? {
			continue;
		}
		jobs::enqueue(
			state,
			JobKind::ServerBootstrap,
			id,
			id.0,
			LockKey::Server(id),
		)
		.await?;
	}
	Ok(())
}

/// A server whose agent was not installed cannot be reached.
pub(crate) async fn job_failed(
	state: &AppState,
	id: i64,
	failure: &JobFailure,
) -> Result<(), sqlx::Error> {
	sqlx::query(
		"UPDATE servers SET status = 'unreachable', status_message = $2, updated_at = NOW()
				WHERE id = $1",
	)
	.bind(id)
	.bind(failure.message("agent bootstrap cancelled"))
	.execute(&state.db)
	.await?;
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn binary_falls_back_to_the_unsuffixed_name_only_for_the_host_arch() {
		let dir = Path::new("/opt/podkit");
		let host = std::env::consts::ARCH;
		assert_eq!(
			binary_candidates_for(dir, "podkit-agent", host),
			vec![
				dir.join(format!("podkit-agent-{host}")),
				dir.join("podkit-agent")
			]
		);
		assert_eq!(
			binary_candidates_for(dir, "podkit-agent", "riscv64gc"),
			vec![dir.join("podkit-agent-riscv64gc")]
		);
	}

	#[test]
	fn the_firewall_binary_is_found_beside_the_agent() {
		let dir = Path::new("/opt/podkit");
		let host = std::env::consts::ARCH;
		assert_eq!(
			binary_candidates_for(dir, "podkit-firewall", host),
			vec![
				dir.join(format!("podkit-firewall-{host}")),
				dir.join("podkit-firewall")
			]
		);
	}
}
