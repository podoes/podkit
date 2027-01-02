//! `podkit-agent`: the per-server daemon the control plane talks to over a unix socket.

pub mod aardvark;
mod backup;
pub mod bucket;
pub mod build;
pub mod build_cache;
pub mod bundle;
mod busy;
pub mod canary;
pub mod cron;
pub mod data;
pub mod dbstats;
pub mod deploy;
pub mod dns;
pub mod dns_test;
mod dns_wire;
pub mod drill;
pub mod egress;
pub mod events;
pub mod firewall;
pub mod forwarder;
pub mod gateway;
pub mod hardware;
pub mod health;
pub mod host;
pub mod ingress;
pub mod labels;
pub mod lease;
pub mod logstore;
mod logstream;
pub mod managed;
pub mod mcp_bridge;
pub mod model_download;
pub mod networks;
pub mod nixpacks;
mod oneoff;
pub mod pitr;
pub mod podgate;
pub mod podgate_events;
pub mod podman;
pub mod pooler;
pub mod predeploy;
pub mod probe;
pub mod prometheus;
pub mod railpack;
pub mod registry;
pub mod remote_routes;
pub mod replicas;
pub mod requestlog;
pub mod routes;
pub mod runtimes;
pub mod sandbox;
pub mod sandbox_proxy;
mod sandbox_stream;
pub mod scan;
pub mod source;
pub mod sources;
pub mod static_site;
pub mod stats;
pub mod supervisor;
pub mod terminal;
#[cfg(test)]
mod test_podman;
pub mod tunnel;
pub mod upgrade;
pub mod upload;
pub mod volume_backup;
pub mod work;

use std::path::PathBuf;

/// Shared state of every request handler.
pub struct Ctx {
	/// Connection to the Podman socket.
	pub docker: bollard::Docker,
	/// Agent state directory (`work/`, `backups/`, `traefik-acme/`, `desired.json`).
	pub data_dir: PathBuf,
	/// Host path of the Podman socket, bind-mounted into Traefik.
	pub podman_socket: String,
	/// Restarts desired containers when they die.
	pub supervisor: supervisor::Supervisor,
	/// HTTP client for dump uploads and restore downloads; has no total timeout.
	pub http: reqwest::Client,
}

impl Ctx {
	/// Container operations against this server's Podman.
	#[must_use]
	pub fn podman(&self) -> podman::Podman {
		podman::Podman::new(self.docker.clone()).with_socket(&self.podman_socket)
	}
}
