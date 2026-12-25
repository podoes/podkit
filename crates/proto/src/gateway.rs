use super::{Deserialize, Serialize};

/// The sidecar gateway's container name on the `podkit` network, and the DNS
/// name containers reach it by.
pub const GATEWAY_HOST: &str = "llm.podkit.internal";

/// Port the gateway listens on inside its container.
pub const GATEWAY_PORT: u16 = 8088;

/// One model a gateway key may use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayModel {
	/// Server-side model id; usage is reported against it.
	pub model_id: i64,
	/// The `model` clients send.
	pub name: String,
	/// DNS name of the engine container on the `podkit` network.
	pub host: String,
	/// Port the engine listens on.
	pub port: u16,
	/// Whether OpenAI-style streaming requests may get `stream_options.include_usage` added.
	pub stream_usage: bool,
}

/// One gateway key and the models it may use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayKey {
	/// Hex SHA-256 of the key; the key itself never reaches the agent.
	pub key_hash: String,
	/// Models the key may use.
	pub models: Vec<GatewayModel>,
}

/// `PUT /v1/gateway/config` body: every key of the server and what it routes to.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayConfig {
	/// All keys. An empty list stops serving everyone.
	pub keys: Vec<GatewayKey>,
	/// Models that exist on the server but belong to no key above, by name.
	/// Only used to tell "not allowed" (403) from "unknown" (404).
	#[serde(default)]
	pub other_models: Vec<String>,
	/// Networks the sidecar must be on: those of the apps that use a model
	/// and of the models. Absent in older payloads.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub networks: Vec<String>,
	/// Keys of application-to-MCP-server links, one server each. Absent in older payloads.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub mcp_keys: Vec<GatewayMcpKey>,
	/// Names of the MCP servers on the server that belong to no key above.
	/// Only used to tell "not allowed" (403) from "unknown" (404).
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub other_mcp: Vec<String>,
}

/// One MCP server the gateway forwards `/mcp/<name>` to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayMcp {
	/// Server-side id of the MCP server's application; usage is reported against it.
	pub server_id: i64,
	/// The `<name>` in `/mcp/<name>`.
	pub name: String,
	/// DNS name of the MCP server's container on its environment network.
	pub host: String,
	/// Port it listens on.
	pub port: u16,
	/// Path of its streamable HTTP endpoint, e.g. `/mcp`.
	pub path: String,
}

/// The key of one link, and the one MCP server it opens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayMcpKey {
	/// Hex SHA-256 of the key.
	pub key_hash: String,
	/// What the key reaches.
	pub mcp: GatewayMcp,
}

/// Token counters of one key and model during one hour.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayUsage {
	/// Hex SHA-256 of the key.
	pub key_hash: String,
	/// Server-side model id.
	pub model_id: i64,
	/// Start of the hour, unix seconds.
	pub hour: i64,
	/// Requests served.
	pub requests: u64,
	/// Prompt tokens, as far as the engine reported them.
	pub input_tokens: u64,
	/// Generated tokens, as far as the engine reported them.
	pub output_tokens: u64,
	/// An MCP link's counter: `model_id` is then the MCP server's application id and
	/// the token counts are zero. Absent in older payloads.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub mcp: bool,
}

/// `POST /v1/gateway/chat` body: one streaming chat completion sent through
/// the gateway, from a throwaway container on the `podkit` network (the host
/// cannot reach the gateway itself on rootless Podman). The answer is an
/// NDJSON stream of [`Event::Log`] lines, each the JSON the container printed:
/// `{"data": "<one SSE data payload>"}`, then `{"end": true}`, or
/// `{"error": "<why>"}`; then a terminal event.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayChatRequest {
	/// Gateway key sent as the bearer token. Never logged.
	pub key: String,
	/// The `/v1/chat/completions` JSON body.
	pub body: String,
	/// Seconds the gateway may stay silent before the request is given up on.
	pub timeout_s: u32,
}

impl std::fmt::Debug for GatewayChatRequest {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("GatewayChatRequest")
			.field("key", &"***")
			.field("body_bytes", &self.body.len())
			.field("timeout_s", &self.timeout_s)
			.finish()
	}
}

/// `POST /v1/gateway/mcp/tools` body: `initialize` and `tools/list` against one
/// MCP server through the gateway, from a throwaway container on the `podkit`
/// network. The answer is an NDJSON stream of [`Event::Log`] lines: one JSON
/// object, `{"tools": [...]}` or `{"error": "<why>"}`; then a terminal event.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayMcpToolsRequest {
	/// Gateway key sent as the bearer token. Never logged.
	pub key: String,
	/// The `<name>` of `/mcp/<name>`.
	pub name: String,
	/// Seconds each request may take.
	pub timeout_s: u32,
}

impl std::fmt::Debug for GatewayMcpToolsRequest {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("GatewayMcpToolsRequest")
			.field("key", &"***")
			.field("name", &self.name)
			.field("timeout_s", &self.timeout_s)
			.finish()
	}
}
