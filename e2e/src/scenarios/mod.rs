//! The scenarios `prova.toml` names; each is one function, registered here by id.

mod apps;
mod buckets;
mod builds;
mod bundle;
mod canary;
mod canvas;
mod cli_daily;
mod common;
mod containers;
mod dataview;
mod dns;
mod dogfood;
mod egress;
mod failover;
mod fleet;
mod forgejo;
mod host_containers;
mod iac;
mod install;
mod log_teams;
mod mcp;
mod password;
mod pitr;
mod pooler;
mod predeploy;
mod proxy;
mod quadlet;
mod requests;
mod sandbox_allowlist;
mod sandboxes;
mod secrets;
mod servers;
mod sleep;
mod templates;
mod tls;
mod trusted_proxies;
mod up;
mod upgrade;
mod upgrade_faults;
mod volumes;

use anyhow::Result;
use futures_util::FutureExt;
use futures_util::future::BoxFuture;

use crate::ctx::Ctx;

/// A scenario: runs against the lab and fails with the reason.
pub type Run = for<'a> fn(&'a Ctx) -> BoxFuture<'a, Result<()>>;

macro_rules! scenario {
	($f:path) => {{
		fn run(ctx: &Ctx) -> BoxFuture<'_, Result<()>> {
			$f(ctx).boxed()
		}
		run as Run
	}};
}

/// Scenario id to function. `prova.toml` and this list must name the same ids.
pub static REGISTRY: &[(&str, Run)] = &[
	("install.local", scenario!(install::local_server_active)),
	("apps.image.deploy", scenario!(apps::image_deploy)),
	("servers.remote.rootless", scenario!(servers::rootless)),
	("servers.remote.rootful", scenario!(servers::rootful)),
	("fleet.game_panel", scenario!(fleet::game_panel)),
	(
		"tls.acme.pebble.podgate",
		scenario!(tls::acme_pebble_podgate),
	),
	(
		"tls.acme.pebble.traefik",
		scenario!(tls::acme_pebble_traefik),
	),
	("tls.acme.pebble.edge", scenario!(tls::acme_pebble_edge)),
	("domains.repoint.live", scenario!(tls::repoint_live)),
	("sleep.wake.redeploy", scenario!(sleep::wake_redeploy)),
	("sleep.agent.restart", scenario!(sleep::agent_restart)),
	("canary.promote.live", scenario!(canary::promote_live)),
	("deployments.predeploy.live", scenario!(predeploy::live)),
	("apps.requests.live", scenario!(requests::live)),
	("logs.forwarding.teams", scenario!(log_teams::live)),
	("sandboxes.live", scenario!(sandboxes::live)),
	(
		"sandboxes.allowlist.live",
		scenario!(sandbox_allowlist::live),
	),
	("servers.containers.live", scenario!(host_containers::live)),
	("secrets.openbao.rotate", scenario!(secrets::openbao)),
	("canvas.batch.apply", scenario!(canvas::batch_apply)),
	("canvas.volume.mounts", scenario!(canvas::volume_mounts)),
	("autodeploy.forgejo", scenario!(forgejo::autodeploy)),
	("previews.forgejo", scenario!(forgejo::previews)),
	("pitr.restore.garage", scenario!(pitr::restore_garage)),
	("databases.pooler.live", scenario!(pooler::live)),
	("databases.upgrade.live", scenario!(upgrade::live)),
	(
		"databases.upgrade.interrupted",
		scenario!(upgrade_faults::interrupted),
	),
	("databases.upgrade.pitr", scenario!(upgrade_faults::pitr)),
	("databases.dataview.live", scenario!(dataview::live)),
	("failover.edge", scenario!(failover::edge)),
	("proxy.switch.live", scenario!(proxy::switch_live)),
	("dns.paths.podgate", scenario!(dns::paths_podgate)),
	(
		"templates.paths.podgate",
		scenario!(templates::paths_podgate),
	),
	("iac.podgate", scenario!(iac::podgate)),
	("bundle.roundtrip", scenario!(bundle::roundtrip)),
	(
		"trusted.proxies.rootless",
		scenario!(trusted_proxies::rootless_client_address),
	),
	(
		"rootless.dns.recovery",
		scenario!(trusted_proxies::rootless_dns_recovery),
	),
	("mcp.stdio", scenario!(mcp::stdio_lists_projects)),
	("cli.daily.live", scenario!(cli_daily::live)),
	("up.deploy.live", scenario!(up::live)),
	("up.unsafe.refused", scenario!(up::refused)),
	("builds.remote", scenario!(builds::remote)),
	("egress.limit.live", scenario!(egress::limit_live)),
	("buckets.live", scenario!(buckets::live)),
	("volumes.backup.live", scenario!(volumes::backup_live)),
	("volumes.sources.live", scenario!(volumes::sources_live)),
	("quadlet.export.live", scenario!(quadlet::export_live)),
	("auth.password.change", scenario!(password::change)),
	("auth.password.reset", scenario!(password::reset)),
	("install.debian", scenario!(install::local_server_active)),
	("apps.image.deploy.debian", scenario!(apps::image_deploy)),
	(
		"trusted.proxies.forwarder.debian",
		scenario!(trusted_proxies::forwarder_on_podman_5),
	),
	(
		"dogfood.tls.letsencrypt",
		scenario!(dogfood::tls_letsencrypt),
	),
];
