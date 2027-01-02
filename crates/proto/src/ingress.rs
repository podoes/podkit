use super::{BTreeMap, Deserialize, Serialize};

/// Traefik hosts for a service.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Routing {
	/// Hosts served on the HTTP entrypoint.
	pub http_hosts: Vec<String>,
	/// Hosts served on the HTTPS entrypoint with ACME certs proven over HTTP-01.
	pub https_hosts: Vec<String>,
	/// Hosts served on the HTTPS entrypoint with certs proven over DNS-01, by the provider each
	/// names. A host `*.example.com` is a wildcard. Absent in older payloads.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub dns_hosts: Vec<DnsHost>,
	/// Hosts served only under a path prefix, each its own HTTPS router. Absent in older payloads.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub paths: Vec<PathRoute>,
	/// The other spellings of custom domains that the `redirect_www` rule sends to the domain,
	/// chosen by the control plane among the names nobody else holds.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub www: Vec<WwwRedirect>,
	/// The HTTPS port of the ingress when it is not 443, for the redirects that name it.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub https_port: Option<u16>,
	/// Who may reach the hosts and how; `None` adds no middleware. Absent in older payloads.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub access: Option<AccessRules>,
	/// Hosts served on the proxy's private entrypoint ([`Ingress::private`]) to the proxy of
	/// another server, which holds their certificates and access rules. A name `*.example.com`
	/// is a wildcard. Absent in older payloads.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub edge_hosts: Vec<String>,
	/// Hosts served through the server's Cloudflare Tunnel: a router on the tunnel entrypoint
	/// with no TLS, since Cloudflare serves HTTPS. Exact names only. Absent in older payloads.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub tunnel_hosts: Vec<String>,
	/// Whether the proxy records each request of these hosts for the request log. Absent in
	/// older payloads.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub request_log: bool,
}

/// A host served under a path prefix: `host` and the requests whose path is `prefix` or below it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathRoute {
	/// An exact host, never a wildcard.
	pub host: String,
	/// `/api`: slash-led segments, no trailing slash.
	pub prefix: String,
	/// Whether the service sees the path without the prefix.
	#[serde(default)]
	pub strip: bool,
	/// Id of the [`DnsResolver`] that proves the host's certificate; `None` is HTTP-01.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub provider: Option<i64>,
	/// The `Host` header the service sees in place of the one the client sent. Only for buckets,
	/// whose agent feature gates it.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub upstream_host: Option<String>,
}

/// A host whose certificate a DNS provider proves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DnsHost {
	/// `app.example.com`, or `*.example.com` for a wildcard.
	pub host: String,
	/// Id of the [`DnsResolver`] in the [`Ingress`] that answers its challenge.
	pub provider: i64,
	/// The wildcard certificate (`*.example.com`) that already covers this host. The proxy asks
	/// for that one and never orders a certificate for the host, so any number of hosts under
	/// the wildcard share one order. Absent: the host gets a certificate of its own.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub cert: Option<String>,
}

/// What Traefik does to requests before they reach a service: the middlewares the agent
/// writes as labels, in the order they run (IP lists, rate limit, basic auth, body size,
/// security headers).
#[allow(
	clippy::struct_excessive_bools,
	reason = "independent switches, each a middleware"
)]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessRules {
	/// Source ranges that may connect (CIDR or single addresses); empty allows everyone.
	#[serde(default)]
	pub allow: Vec<String>,
	/// Source ranges refused. Traefik has no deny list, so the agent subtracts these from
	/// `allow` (see [`cidr::effective_allow`]).
	#[serde(default)]
	pub deny: Vec<String>,
	/// Requests per second one client may average; `None` has no limit.
	#[serde(default)]
	pub rate_average: Option<u32>,
	/// Requests above the average a client may send in a burst.
	#[serde(default)]
	pub rate_burst: Option<u32>,
	/// `user:hash` entries for HTTP basic auth (a bcrypt hash); empty asks for no login.
	#[serde(default)]
	pub basic_auth: Vec<String>,
	/// HSTS, frame-deny, nosniff and a referrer policy on every response.
	#[serde(default)]
	pub security_headers: bool,
	/// Largest request body in bytes; `None` has no limit.
	#[serde(default)]
	pub max_body_bytes: Option<u64>,
	/// Send plain HTTP requests for the custom domains to HTTPS.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub redirect_https: bool,
	/// Send the other spelling of each custom domain (`www.` added or removed) to the domain.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub redirect_www: bool,
	/// 301 for the redirects above and below, 302 otherwise.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub redirect_permanent: bool,
	/// Redirects by regular expression over the whole URL, in order.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub redirect_rules: Vec<RegexRedirect>,
	/// Headers added to every request on its way to the application; an empty value removes it.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub request_headers: BTreeMap<String, String>,
	/// Headers added to every response; an empty value removes it.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub response_headers: BTreeMap<String, String>,
	/// Traefik labels (`key=value`) an administrator set by hand, checked by
	/// [`access::check_raw_label`].
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub raw_labels: Vec<String>,
}

/// A name that is sent to a custom domain: the other spelling (`www.` added or removed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WwwRedirect {
	/// The name that is redirected; it gets a router and a certificate.
	pub from: String,
	/// The custom domain it goes to.
	pub to: String,
}

/// A redirect by regular expression: Traefik's `redirectregex` over the whole request URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegexRedirect {
	/// Go (RE2) syntax, matched against `scheme://host/path?query`.
	pub regex: String,
	/// Where to send the request; `${1}` is the first group.
	pub replacement: String,
}

impl AccessRules {
	/// Whether any middleware would be written.
	#[must_use]
	pub fn is_empty(&self) -> bool {
		self.allow.is_empty()
			&& self.deny.is_empty()
			&& self.rate_average.is_none()
			&& self.basic_auth.is_empty()
			&& !self.security_headers
			&& self.max_body_bytes.is_none()
			&& !self.redirect_https
			&& !self.redirect_www
			&& self.redirect_rules.is_empty()
			&& self.request_headers.is_empty()
			&& self.response_headers.is_empty()
			&& self.raw_labels.is_empty()
	}
}

/// The name of Traefik's container on a server.
pub const TRAEFIK_CONTAINER: &str = "podkit-traefik";

/// The name of podgate's container on a server.
pub const PODGATE_CONTAINER: &str = "podkit-podgate";

/// The port of Traefik's `tunnel` entrypoint, which `cloudflared` forwards to over the `podkit`
/// network. It is never published on the host.
pub const TUNNEL_PORT: u16 = 8081;

/// The reverse proxy a server runs in front of routed containers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum Proxy {
	/// Traefik.
	#[default]
	Traefik,
	/// podgate (experimental).
	Podgate,
}

impl Proxy {
	/// Serde's `skip_serializing_if` hands over a reference.
	#[allow(clippy::trivially_copy_pass_by_ref)]
	fn is_traefik(&self) -> bool {
		*self == Self::Traefik
	}

	/// The proxy's name as stored and as `INGRESS_PROXY` spells it.
	#[must_use]
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Traefik => "traefik",
			Self::Podgate => "podgate",
		}
	}

	/// The proxy's name as the UI shows it.
	#[must_use]
	pub fn label(self) -> &'static str {
		match self {
			Self::Traefik => "Traefik",
			Self::Podgate => "podgate",
		}
	}
}

impl std::str::FromStr for Proxy {
	type Err = String;

	fn from_str(s: &str) -> Result<Self, Self::Err> {
		match s.trim().to_ascii_lowercase().as_str() {
			"traefik" => Ok(Self::Traefik),
			"podgate" => Ok(Self::Podgate),
			other => Err(format!(
				"invalid ingress proxy {other:?}; use traefik or podgate"
			)),
		}
	}
}

/// Ingress settings: ports, ACME contact and which proxy serves them.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ingress {
	/// Host port for HTTP.
	pub http_port: u16,
	/// Host port for HTTPS.
	pub https_port: u16,
	/// ACME contact; `None` disables HTTPS.
	pub acme_email: Option<String>,
	/// Which proxy runs; absent in older payloads (Traefik).
	#[serde(default, skip_serializing_if = "Proxy::is_traefik")]
	pub proxy: Proxy,
	/// ACME directory URL the proxy orders from; `None` is Let's Encrypt production. For testing
	/// against a CA of your own such as pebble. Only read with `acme_email`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub acme_directory: Option<String>,
	/// Absolute path, on the server that runs the proxy, of the PEM file with the root it
	/// trusts for `acme_directory`. Only read with `acme_directory`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub acme_ca_file: Option<String>,
	/// The DNS providers ACME challenges can be answered with. Ids and versions only: the
	/// credentials travel once, as [`DnsCredentials`], and sit in files on the server.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub dns: Vec<DnsResolver>,
	/// A second HTTP entrypoint on the server's private address, for the proxies of other
	/// servers that route to it. Absent: none, and nothing listens there.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub private: Option<PrivateEntry>,
}

impl Default for Ingress {
	/// HTTP on port 80 and no HTTPS, which needs an ACME contact.
	fn default() -> Self {
		Self {
			http_port: 80,
			https_port: 443,
			acme_email: None,
			proxy: Proxy::default(),
			acme_directory: None,
			acme_ca_file: None,
			dns: Vec::new(),
			private: None,
		}
	}
}

/// The entrypoint a proxy offers to the proxies of other servers: HTTP, bound to one address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrivateEntry {
	/// The server's private address (a LAN or VPC IP). Nothing is bound to another address.
	pub host_ip: String,
	/// The port, on the host and in the proxy's container ([`PRIVATE_ENTRY_PORT`] by default).
	pub port: u16,
}

/// The port of [`PrivateEntry`] on every server.
pub const PRIVATE_ENTRY_PORT: u16 = 8480;

/// One routed service whose containers run on another server, as the proxy that is its edge
/// serves it (`PUT /v1/ingress/remote-routes`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemoteRoute {
	/// `app-{application_id}`: the name of the routers and the service.
	pub service: String,
	/// The routers: the custom domains, their certificates and the access rules. `http_hosts`
	/// and `edge_hosts` stay empty here: the first belongs to the server that runs the service.
	pub routing: Routing,
	/// `host:port` of the private entrypoint of the server that runs the service.
	pub backend: String,
	/// Path the proxy asks the backend, with the application's host; while it does not answer
	/// 2xx or 3xx the proxy answers 503 itself.
	pub health_path: String,
}

/// `PUT /v1/lease` body: the services that stop themselves when the control plane stops
/// renewing. Each call replaces the previous one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lease {
	/// Seconds from receipt, on the agent's clock, until the lease lapses.
	pub ttl_s: u32,
	/// Services (`app-<id>`) that may only run while the lease holds. Only these are ever
	/// stopped by a lapse; databases and anything not listed are left alone.
	pub services: Vec<String>,
	/// Every application service that lives on this server, fenced or not. A held service that
	/// is in neither list now lives elsewhere and stays stopped until it is deleted; one that is
	/// here but no longer fenced (failover was turned off during the outage) is started again.
	#[serde(default)]
	pub resident: Vec<String>,
}

/// The whole table of one edge server: what its proxy routes to other servers. A push replaces
/// the previous one; a route left out is removed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteRoutes {
	/// The proxy's settings, as a deploy sends them, so a server that only edges for others
	/// still has its certificate resolvers.
	pub ingress: Ingress,
	/// Every route this server is the edge of.
	pub routes: Vec<RemoteRoute>,
}

/// One DNS provider of an [`Ingress`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DnsResolver {
	/// The provider's id on the control plane; its files are `dns/<id>/` on the server.
	pub id: i64,
	/// How it answers a challenge.
	pub kind: DnsKind,
	/// The zones it may answer challenges in, lower case.
	pub zones: Vec<String>,
	/// Counts up on every change of its credentials or settings. The ingress configuration
	/// hashes it, so a rotated credential replaces the proxy, and the agent compares it with
	/// the version of the files it holds.
	pub version: i64,
}

impl DnsResolver {
	/// The certificate resolver this provider is a Traefik one under.
	#[must_use]
	pub fn name(&self) -> String {
		format!("le-dns-{}", self.id)
	}
}

/// How a DNS-01 challenge gets answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DnsKind {
	/// An RFC 2136 dynamic update signed with a TSIG key.
	Rfc2136,
	/// A webhook that publishes and removes the TXT record.
	Webhook,
}

impl DnsKind {
	/// The name stored and shown.
	#[must_use]
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Rfc2136 => "rfc2136",
			Self::Webhook => "webhook",
		}
	}
}

/// What a DNS provider needs to answer a challenge, minus its secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DnsConfig {
	/// An RFC 2136 update.
	Rfc2136 {
		/// `host` or `host:port` of the name server that takes the update.
		server: String,
		/// The TSIG key's name.
		key_name: String,
		/// `hmac-sha256`, `hmac-sha384` or `hmac-sha512`.
		algorithm: String,
	},
	/// A webhook.
	Webhook {
		/// The base URL; the solver appends the action.
		url: String,
	},
}

impl DnsConfig {
	/// Which kind of provider this configures.
	#[must_use]
	pub fn kind(&self) -> DnsKind {
		match self {
			Self::Rfc2136 { .. } => DnsKind::Rfc2136,
			Self::Webhook { .. } => DnsKind::Webhook,
		}
	}

	/// Whether a provider of this kind cannot work without its secret.
	#[must_use]
	pub fn needs_secret(&self) -> bool {
		matches!(self, Self::Rfc2136 { .. })
	}
}

/// The TSIG secret or webhook password of a DNS provider. `Debug` never shows it, so a log line or a
/// panic message that holds one stays clean.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DnsSecret(String);

impl DnsSecret {
	/// Wraps a secret as it was typed.
	#[must_use]
	pub fn new(secret: String) -> Self {
		Self(secret)
	}

	/// The secret itself. Only where it is written to its file.
	#[must_use]
	pub fn expose(&self) -> &str {
		&self.0
	}
}

impl std::fmt::Debug for DnsSecret {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str("DnsSecret(<redacted>)")
	}
}

/// The run token of a Cloudflare Tunnel. `Debug` never shows it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TunnelSecret(String);

impl TunnelSecret {
	/// Wraps a token as Cloudflare issued it.
	#[must_use]
	pub fn new(token: String) -> Self {
		Self(token)
	}

	/// The token itself. Only where it is written to its file.
	#[must_use]
	pub fn expose(&self) -> &str {
		&self.0
	}
}

impl std::fmt::Debug for TunnelSecret {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str("TunnelSecret(<redacted>)")
	}
}

/// `PUT /v1/tunnel`: the token `cloudflared` runs with. The agent keeps it in a file and runs
/// the `podkit-cloudflared` container; `DELETE /v1/tunnel` removes both.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TunnelCredentials {
	/// The tunnel's run token.
	pub token: TunnelSecret,
}

/// `GET /v1/tunnel`: whether the server holds a tunnel token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TunnelHeld {
	/// A token is in the data directory.
	pub held: bool,
}

/// `PUT /v1/dns-providers/{id}`: a provider's settings and secret, sent when they are saved and
/// when a server needs them again. Never part of an [`Ingress`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DnsCredentials {
	/// The provider's id.
	pub id: i64,
	/// Its version; the ingress names the one it wants.
	pub version: i64,
	/// The zones it answers challenges in.
	pub zones: Vec<String>,
	/// Its settings, minus the secret.
	pub config: DnsConfig,
	/// Required for [`DnsKind::Rfc2136`], optional for a webhook without authentication.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub secret: Option<DnsSecret>,
}

/// A DNS provider a server holds, as `GET /v1/dns-providers` lists it: what the control plane
/// compares with what the server should hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DnsHeld {
	/// The provider's id.
	pub id: i64,
	/// The version of the credentials the server holds.
	pub version: i64,
}

/// `POST /v1/dns-providers/{id}/test`: what to publish a test record in, and for which proxy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DnsTestRequest {
	/// One of the provider's zones: the record is `_acme-challenge-podkit-test.<zone>`.
	pub zone: String,
	/// The proxy the server runs, which decides how a webhook is called: Traefik sends basic
	/// authentication (user `podkit`), podgate a bearer token.
	pub proxy: Proxy,
}

/// The steps of a provider test, in the order they run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum DnsTestStepKind {
	/// The name server is not on this host (RFC 2136, rootless Podman only).
	Reachable,
	/// Ask the name server which zone the record belongs to (RFC 2136).
	Zone,
	/// Add the TXT record.
	Publish,
	/// See the record on the name server.
	Visible,
	/// Remove the record.
	Remove,
	/// See that the record is gone.
	Gone,
	/// A step a newer agent runs and this build does not know.
	#[serde(other)]
	Unknown,
}

/// How a step of a provider test went.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum DnsTestStatus {
	/// It worked.
	Ok,
	/// It worked, with a limit `detail` explains; the test is not failed by it.
	Warning,
	/// It did not; `detail` says why, in words.
	Failed,
	/// It could not be checked or an earlier step failed; `detail` says which.
	Skipped,
	/// A status a newer agent reports and this build does not know. Never counts as a success.
	#[serde(other)]
	Unknown,
}

/// One step of a provider test.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct DnsTestStep {
	/// Which step.
	pub step: DnsTestStepKind,
	/// How it went.
	pub status: DnsTestStatus,
	/// What happened, or why it failed.
	pub detail: String,
}

/// The answer of a provider test.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct DnsTestReport {
	/// The record's name.
	pub record: String,
	/// Its value, so that a record left behind can be found.
	pub value: String,
	/// What ran.
	pub steps: Vec<DnsTestStep>,
	/// The record was published and its removal failed or could not be confirmed.
	pub left_behind: bool,
}

impl DnsTestReport {
	/// Whether every step that ran worked, and the record is not left behind. A step whose
	/// status this build cannot read does not count as worked.
	#[must_use]
	pub fn ok(&self) -> bool {
		!self.left_behind
			&& self
				.steps
				.iter()
				.all(|s| !matches!(s.status, DnsTestStatus::Failed | DnsTestStatus::Unknown))
	}
}
