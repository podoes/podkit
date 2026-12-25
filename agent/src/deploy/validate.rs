use super::{Cdi, DeploySpec, GpuRequest, GpuVendor, ingress, podman, replicas};

fn valid_name(s: &str, extra: &[u8]) -> bool {
	!s.is_empty()
		&& s.bytes()
			.all(|b| b.is_ascii_alphanumeric() || extra.contains(&b))
}

/// Networks created for stacks; the agent refuses to join or remove any other.
pub const STACK_NETWORK_PREFIX: &str = "podkit-stack-";

/// Capabilities a container may never be given.
const DANGEROUS_CAPS: [&str; 5] = ["ALL", "SYS_ADMIN", "SYS_MODULE", "SYS_PTRACE", "SYS_RAWIO"];

const MAX_FILE_BYTES: usize = 1 << 20;

fn valid_abs_path(path: &str) -> bool {
	path.starts_with('/') && !path.contains(':') && !path.contains('\0')
}

pub(super) fn validate_options(spec: &DeploySpec) -> Result<(), String> {
	let o = &spec.options;
	for network in &spec.networks {
		if !network.starts_with(STACK_NETWORK_PREFIX) || !valid_name(network, b"_.-") {
			return Err(format!("invalid network name {network:?}"));
		}
	}
	if o.isolated && (spec.networks.is_empty() || spec.routing.is_some()) {
		return Err("an isolated container needs a stack network and no routing".to_string());
	}
	for attach in &spec.attach {
		if !crate::networks::valid_member_network(&attach.name) {
			return Err(format!("invalid network name {:?}", attach.name));
		}
		if let Some(alias) = attach.aliases.iter().find(|a| !valid_name(a, b"_.-")) {
			return Err(format!("invalid network alias {alias:?}"));
		}
	}
	for alias in spec.network_aliases.iter().chain(&o.net_aliases) {
		if !valid_name(alias, b"_.-") {
			return Err(format!("invalid network alias {alias:?}"));
		}
	}
	if let Some(cap) = o.cap_add.iter().find(|c| {
		let upper = c.to_ascii_uppercase();
		DANGEROUS_CAPS.contains(&upper.strip_prefix("CAP_").unwrap_or(&upper))
	}) {
		return Err(format!("capability {cap} is not allowed"));
	}
	if let Some(bad) = o.tmpfs.iter().find(|p| !valid_abs_path(p)) {
		return Err(format!("invalid tmpfs path {bad:?}"));
	}
	if let Some(label) = o.labels.iter().find(|(k, _)| crate::labels::is_reserved(k)) {
		return Err(format!("label {:?} is reserved", label.0));
	}
	for file in &o.files {
		if !valid_abs_path(&file.path) || file.path.ends_with('/') {
			return Err(format!("invalid file mount path {:?}", file.path));
		}
		if file.content.len() > MAX_FILE_BYTES {
			return Err(format!("file mount {:?} is too large", file.path));
		}
	}
	if let Some(bridge) = &o.mcp_bridge {
		if bridge.port == 0
			|| !bridge.path.starts_with('/')
			|| bridge.path.contains(char::is_whitespace)
		{
			return Err("invalid MCP bridge endpoint".to_string());
		}
		if bridge.command.iter().any(|a| a.contains('\0')) {
			return Err("invalid MCP bridge command".to_string());
		}
		if spec.entrypoint.is_some() || spec.command.is_some() {
			return Err("an MCP bridge replaces the entrypoint and the command".to_string());
		}
	}
	Ok(())
}

pub(super) fn validate(spec: &DeploySpec) -> Result<(), String> {
	if !valid_name(&spec.service, b"-") || spec.service.bytes().any(|b| b.is_ascii_uppercase()) {
		return Err(format!("invalid service name {:?}", spec.service));
	}
	if spec.routing.is_some() && spec.container_port.is_none() {
		return Err("routing requires container_port".to_string());
	}
	ingress::validate_private(&spec.ingress)?;
	if let Some(routing) = &spec.routing {
		if let Some(access) = &routing.access {
			validate_access(&spec.service, access)?;
		}
		validate_www(routing)?;
		if routing
			.paths
			.iter()
			.filter_map(|p| p.upstream_host.as_deref())
			.any(|h| !ingress::valid_host(h, false))
		{
			return Err("invalid upstream host".to_string());
		}
		validate_raw_routers(&spec.service, routing)?;
		validate_edge_hosts(&spec.ingress, routing)?;
		validate_tunnel_hosts(&spec.ingress, routing)?;
		ingress::validate_podgate_dns01(&spec.ingress, routing)?;
	}
	validate_options(spec)?;
	ingress::validate_sleep(spec)?;
	crate::canary::validate(spec)?;
	if let Some(predeploy) = &spec.predeploy {
		crate::predeploy::validate(predeploy)?;
	}
	if let Some(replicas) = &spec.replicas {
		replicas::validate(replicas)?;
		if replicas.sticky && spec.routing.is_none() {
			return Err("sticky sessions need a routed service".to_string());
		}
	}
	if let Some(gate) = &spec.health {
		crate::health::validate(gate)?;
	}
	for volume in &spec.volumes {
		crate::sources::validate(volume)?;
		if volume.source.is_named() && !valid_name(&volume.name, b"_.-") {
			return Err(format!("invalid volume name {:?}", volume.name));
		}
		if !volume.path.starts_with('/') || volume.path.contains(':') {
			return Err(format!("invalid volume path {:?}", volume.path));
		}
	}
	if let Some(gpus) = &spec.gpus {
		podman::gpu_devices(gpus)?;
	}
	Ok(())
}

/// Refuses access rules that would break Traefik's label syntax or fail open: ranges that do
/// not parse, a basic-auth entry that is not `user:hash`, a value with a comma or newline.
pub(crate) fn validate_access(service: &str, access: &proto::AccessRules) -> Result<(), String> {
	proto::cidr::effective_allow(&access.allow, &access.deny)?;
	if access.rate_average == Some(0) || access.max_body_bytes == Some(0) {
		return Err("rate limit and body size must be above 0".to_string());
	}
	validate_headers_and_redirects(service, access)?;
	for entry in &access.basic_auth {
		let ok = entry.split_once(':').is_some_and(|(user, hash)| {
			!user.is_empty()
				&& user
					.bytes()
					.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b'@'))
				&& hash.starts_with("$2")
				&& hash.bytes().all(|b| b.is_ascii_graphic() && b != b',')
		});
		if !ok {
			return Err("basic auth needs `user:bcrypt-hash` entries".to_string());
		}
	}
	Ok(())
}

/// A hand-written `middlewares` label may only be on a router this deploy writes for the
/// service (the plain one when it has hosts, the HTTPS ones and the path ones): one with any
/// other name would be a new router, with the proxy's default rule.
pub(crate) fn validate_raw_routers(service: &str, routing: &proto::Routing) -> Result<(), String> {
	let Some(access) = &routing.access else {
		return Ok(());
	};
	let mut routers = ingress::secure_routers(service, &routing.https_hosts, &routing.dns_hosts);
	routers.extend(ingress::path_routers(service, &routing.paths));
	routers.extend(ingress::tunnel_routers(service, &routing.tunnel_hosts));
	if !routing.http_hosts.is_empty() {
		routers.push(service.to_string());
	}
	for label in &access.raw_labels {
		let (key, _) = proto::access::check_raw_label(service, label)?;
		let router = key
			.strip_prefix("traefik.http.routers.")
			.and_then(|rest| rest.split_once('.'))
			.map(|(router, _)| router);
		if let Some(router) = router
			&& !routers.iter().any(|r| r == router)
		{
			return Err(format!(
				"{key}: the service has no router {router} (it has {})",
				routers.join(", ")
			));
		}
	}
	Ok(())
}

/// The names the `www` redirect takes over must be the other spelling of a custom domain of the
/// service that it is not serving itself, so no router is made for a name that is someone's else.
pub(crate) fn validate_www(routing: &proto::Routing) -> Result<(), String> {
	for w in &routing.www {
		let serves = |host: &String| {
			routing.http_hosts.contains(host)
				|| routing.https_hosts.contains(host)
				|| routing.dns_hosts.iter().any(|d| d.host == *host)
				|| routing.paths.iter().any(|p| p.host == *host)
		};
		if !routing.https_hosts.contains(&w.to)
			|| w.from != proto::access::counterpart(&w.to)
			|| serves(&w.from)
			|| w.from.starts_with("*.")
		{
			return Err(format!(
				"{} is not the other spelling of a custom domain of the service",
				w.from
			));
		}
	}
	Ok(())
}

/// The private routers need the private entrypoint, which only Traefik has, and names a rule
/// can hold.
fn validate_edge_hosts(ingress: &proto::Ingress, routing: &proto::Routing) -> Result<(), String> {
	if routing.edge_hosts.is_empty() {
		return Ok(());
	}
	if ingress.private.is_none() || ingress.proxy != proto::Proxy::Traefik {
		return Err("edge hosts need Traefik with a private entrypoint".to_string());
	}
	for host in &routing.edge_hosts {
		if !ingress::valid_host(host, true) {
			return Err(format!("invalid edge host {host:?}"));
		}
	}
	Ok(())
}

/// The tunnel router needs the tunnel entrypoint, which only Traefik has, and exact names a
/// rule can hold.
fn validate_tunnel_hosts(ingress: &proto::Ingress, routing: &proto::Routing) -> Result<(), String> {
	if routing.tunnel_hosts.is_empty() {
		return Ok(());
	}
	if ingress.proxy != proto::Proxy::Traefik {
		return Err("tunnel hosts need Traefik".to_string());
	}
	for host in &routing.tunnel_hosts {
		if !ingress::valid_host(host, false) {
			return Err(format!("invalid tunnel host {host:?}"));
		}
	}
	Ok(())
}

/// Custom headers, redirects and raw labels: bounded in number, each checked by
/// [`proto::access`], and a redirect expression has to compile.
fn validate_headers_and_redirects(
	service: &str,
	access: &proto::AccessRules,
) -> Result<(), String> {
	use proto::access::{
		MAX_HEADERS, MAX_RAW_LABELS, MAX_REDIRECTS, check_header, check_raw_label, check_redirect,
	};
	for (headers, what) in [
		(&access.request_headers, "request"),
		(&access.response_headers, "response"),
	] {
		if headers.len() > MAX_HEADERS {
			return Err(format!("at most {MAX_HEADERS} {what} headers"));
		}
		for (name, value) in headers {
			check_header(name, value)?;
		}
	}
	if access.redirect_rules.len() > MAX_REDIRECTS {
		return Err(format!("at most {MAX_REDIRECTS} redirects"));
	}
	for redirect in &access.redirect_rules {
		check_redirect(redirect)?;
		regex::Regex::new(&redirect.regex)
			.map_err(|e| format!("redirect expression {:?}: {e}", redirect.regex))?;
	}
	if access.raw_labels.len() > MAX_RAW_LABELS {
		return Err(format!("at most {MAX_RAW_LABELS} raw labels"));
	}
	for label in &access.raw_labels {
		check_raw_label(service, label)?;
	}
	Ok(())
}

const NO_GPU_SUPPORT: &str = "see docs/spikes/gpu-cdi.md";

/// Whether this server can hand `request` to a container: NVIDIA needs a CDI
/// spec of kind `nvidia.com/gpu`, AMD needs `/dev/kfd`.
pub(super) fn check_gpu_support(
	request: &GpuRequest,
	cdi: &Cdi,
	kfd_present: bool,
) -> Result<(), String> {
	match request.vendor {
		GpuVendor::Nvidia if !cdi.devices.iter().any(|k| k == "nvidia.com/gpu") => {
			Err(format!("no CDI GPU spec on this server, {NO_GPU_SUPPORT}"))
		}
		GpuVendor::Amd if !kfd_present => Err(format!(
			"no /dev/kfd on this server, cannot pass AMD GPUs through, {NO_GPU_SUPPORT}"
		)),
		_ => Ok(()),
	}
}
