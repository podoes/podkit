use super::{Deserialize, Serialize};

/// Name prefix of the per-environment networks podkit creates.
pub const ENV_NETWORK_PREFIX: &str = "podkit-env-";

/// Name prefix of the user networks podkit creates.
pub const USER_NETWORK_PREFIX: &str = "podkit-net-";

/// Name prefix of the per-stack networks podkit creates.
pub const STACK_NETWORK_PREFIX: &str = "podkit-stack-";

/// The shared network of system containers (Traefik, the gateway).
pub const SYSTEM_NETWORK: &str = "podkit";

/// `POST /v1/networks` body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkCreate {
	/// A name with one of the podkit prefixes.
	pub name: String,
	/// No outbound access.
	#[serde(default)]
	pub internal: bool,
}

/// A Podman network as `GET /v1/networks` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkInfo {
	/// Network name.
	pub name: String,
	/// No outbound access.
	pub internal: bool,
	/// Network driver, e.g. `bridge`.
	pub driver: String,
	/// Names of the containers on it.
	pub containers: Vec<String>,
}

/// `GET /v1/ingress/connections`: how many connections are open to the proxy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct IngressConnections {
	/// Established TCP connections on the proxy's published ports. `None` when the agent cannot
	/// tell: no proxy runs, or the host's socket tables cannot be read.
	pub open: Option<u32>,
}

/// `POST /v1/networks/{name}/connect` body; `disconnect` ignores `aliases`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkMember {
	/// Container name.
	pub container: String,
	/// DNS aliases on the network.
	#[serde(default)]
	pub aliases: Vec<String>,
}
