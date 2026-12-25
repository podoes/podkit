use super::{Deserialize, EgressStatus, Serialize};

/// `GET /v1/health` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Health {
	/// The agent's `CARGO_PKG_VERSION`.
	pub version: String,
	/// The version Podman reports.
	pub podman_version: String,
	/// What this agent can do beyond the first version, for the server to check before it
	/// relies on it (see [`FEATURE_COMMIT_PIN`]). Absent from an older agent.
	#[serde(default)]
	pub features: Vec<String>,
	/// Whether Podman runs rootless. Absent from an older agent, and when Podman does not
	/// say.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub rootless: Option<bool>,
	/// Whether the agent enforces the egress limits of limited teams. Absent from an older
	/// agent.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub egress: Option<EgressStatus>,
	/// OCI runtime classes this agent has started a probe container with, sorted
	/// (`crun`, `runc`, `runsc`). Empty from an older agent.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub runtimes: Vec<String>,
	/// Podman's own default class. Absent from an older agent.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub default_runtime: Option<String>,
	/// Containers podkit did not make that the server's Traefik routes because it is not yet
	/// limited to podkit's own. Absent from an older agent, and once it is limited.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub unfiltered_routes: Vec<String>,
}

/// A [`Health::features`] entry: the agent checks out the exact `commit` of a [`Source::Git`]
/// or a [`BuildRequest`], and fails when it cannot. An older agent ignores the field and
/// builds the branch tip.
pub const FEATURE_COMMIT_PIN: &str = "commit-pin";

/// A [`Health::features`] entry: the agent age-encrypts a dump to [`DumpRequest::age_recipient`].
/// An older agent ignores the field and writes a plain dump, so a caller that needs encryption
/// checks this before asking for one.
pub const FEATURE_DUMP_AGE: &str = "dump-age";

/// A [`Health::features`] entry: the agent keeps DNS provider credentials (`/v1/dns-providers`)
/// and checks them against [`Ingress::dns`] before it sets an ingress up.
pub const FEATURE_DNS_PROVIDERS: &str = "dns-providers";

/// A [`Health::features`] entry: the agent answers `POST /v1/dns-providers/{id}/test`, which
/// publishes and removes a TXT record through a provider it holds.
pub const FEATURE_DNS_TEST: &str = "dns-test";

/// A [`Health::features`] entry: the agent builds [`Build::Railpack`] and [`Build::Static`]. An
/// older agent cannot read those strategies and fails the request, so the control plane checks
/// this first.
pub const FEATURE_BUILD_MODES: &str = "build-modes";

/// A [`Health::features`] entry: the agent keeps a lease (`PUT /v1/lease`) and stops the services
/// it names when the lease lapses. Failover only reschedules an application off a server that
/// has proven it fences, so the control plane reads this before it extends a lease.
pub const FEATURE_LEASE: &str = "lease";

/// A [`Health::features`] entry: the agent keeps a Cloudflare Tunnel (`PUT /v1/tunnel`) and
/// routes [`Routing::tunnel_hosts`] to it.
pub const FEATURE_TUNNEL: &str = "tunnel";

/// A [`Health::features`] entry: the agent consumes podgate's event feed (wake on request, sleep
/// when idle) and serves it on `GET /v1/podgate/events`, and reports [`ContainerInfo::sleeping`].
pub const FEATURE_PODGATE_EVENTS: &str = "podgate-events";

/// A [`Health::features`] entry: the agent runs [`DeploySpec::canary`] rollouts. One that lacks it
/// ignores the field and promotes the new release at once.
pub const FEATURE_CANARY: &str = "canary";

/// A [`Health::features`] entry: the agent finishes a `POST /v1/ingress/ensure` (a proxy switch)
/// even when its caller goes away, and pulls the wanted proxy's image before it removes the running
/// one. One that lacks it stops the switch with the connection, which can leave the host without a
/// proxy until the status sync repeats the call.
pub const FEATURE_DETACHED_PROXY_SWITCH: &str = "detached-proxy-switch";

/// What `POST /v1/ingress/ensure?if_idle=true` answers with `409` while the agent is still
/// running a proxy setup, so the status sync asks again at its next check instead of queueing.
pub const INGRESS_SETUP_BUSY: &str = "A proxy setup is already running on this host.";

/// A [`Health::features`] entry: the agent applies the egress limits of [`DeploySpec::egress`] and
/// reports [`Health::egress`], and `PUT /v1/egress` changes the rules in force. An older agent
/// ignores the stamp and starts the container unlimited, so the control plane checks this first.
pub const FEATURE_EGRESS: &str = "egress";

/// A [`Health::features`] entry: the agent mounts [`VolumeMount::source`] other than
/// [`VolumeSource::Named`] and answers `POST /v1/volume-sources/probe`. An older agent ignores the
/// field and would create a named volume, so the control plane checks this first.
pub const FEATURE_VOLUME_SOURCES: &str = "volume-sources";

/// A [`Health::features`] entry: the agent runs a given argv in a container over
/// `GET /v1/containers/{id}/command`, with or without a TTY.
pub const FEATURE_TERMINAL_EXEC: &str = "terminal-exec";

/// A [`Health::features`] entry: the agent answers `PUT /v1/containers/{id}/pooler-auth`, which
/// manages the login role a connection pooler looks passwords up with.
pub const FEATURE_POOLER: &str = "database-pooler";

/// A [`Health::features`] entry: the agent runs sandboxes (`/v1/sandboxes`).
pub const FEATURE_SANDBOXES: &str = "sandboxes";

/// A [`Health::features`] entry: the agent runs `allowlist` sandboxes and their proxy, with
/// credential injection.
pub const FEATURE_SANDBOX_ALLOWLIST: &str = "sandbox-allowlist";

/// A [`Health::features`] entry: the agent runs [`DeploySpec::predeploy`]. An older agent ignores
/// the field and would skip the command without a word, so the control plane checks this first.
pub const FEATURE_PREDEPLOY: &str = "predeploy";

/// A [`Health::features`] entry: the agent answers `/v1/database-upgrades`, which moves a
/// Postgres database to a newer major version by dump and restore into a new volume.
pub const FEATURE_DATABASE_UPGRADE: &str = "database-upgrade";

/// [`Health::features`] value of an agent that records request logs: the `/v1/requests` routes
/// and [`Routing::request_log`].
pub const FEATURE_REQUEST_LOG: &str = "request-log";

/// Every feature this version has, as its agent reports them in [`Health::features`].
pub const FEATURES: &[&str] = &[
	FEATURE_COMMIT_PIN,
	FEATURE_DUMP_AGE,
	FEATURE_DNS_PROVIDERS,
	FEATURE_DNS_TEST,
	FEATURE_BUILD_MODES,
	FEATURE_LEASE,
	FEATURE_TUNNEL,
	FEATURE_PODGATE_EVENTS,
	FEATURE_CANARY,
	FEATURE_EGRESS,
	FEATURE_DETACHED_PROXY_SWITCH,
	FEATURE_VOLUME_SOURCES,
	FEATURE_POOLER,
	crate::data::FEATURE_DATA_VIEW,
	FEATURE_PREDEPLOY,
	FEATURE_SANDBOXES,
	FEATURE_SANDBOX_ALLOWLIST,
	FEATURE_DATABASE_UPGRADE,
	FEATURE_REQUEST_LOG,
	crate::FEATURE_LOG_TEAMS,
	crate::bundle::FEATURE_BUNDLE,
	crate::upload::FEATURE_UPLOAD,
	crate::host::FEATURE_HOST_CONTAINERS,
	FEATURE_TERMINAL_EXEC,
	crate::bucket::FEATURE_BUCKETS,
];
