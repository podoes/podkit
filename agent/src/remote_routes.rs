//! The routes of applications whose containers run on another server, for the Traefik that is
//! their edge. The routers are the ones a deploy writes as container labels; here they become a
//! file Traefik's file provider watches, with one service per application: the private
//! entrypoint of the server that runs it, checked every few seconds.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use proto::{Proxy, RemoteRoute, RemoteRoutes, Routing};
use serde_json::{Map, Value};
use tokio::sync::Mutex;

use crate::deploy;
use crate::ingress;

/// Under the data dir; mounted into Traefik when [`FILE`] is in it.
const DIR: &str = "traefik-dynamic";
const FILE: &str = "routes.yml";
/// The health check of a backend: how often, and how long one request may take.
const HEALTH_INTERVAL: &str = "5s";
const HEALTH_TIMEOUT: &str = "3s";

/// Writers of the file take turns: they share one temporary name.
static WRITE: Mutex<()> = Mutex::const_new(());

/// The directory Traefik's file provider reads.
#[must_use]
pub fn dir(data_dir: &Path) -> PathBuf {
	data_dir.join(DIR)
}

/// Whether remote routes were ever pushed to this server: Traefik then runs the file provider.
///
/// # Errors
/// The data directory cannot be read.
pub async fn present(data_dir: &Path) -> std::io::Result<bool> {
	tokio::fs::try_exists(dir(data_dir).join(FILE)).await
}

/// What [`render`] made: the file's text, and the routes it left out.
#[derive(Debug)]
pub struct Rendered {
	/// The file's content.
	pub text: String,
	/// `(service, reason)` of each route that could not be served and was left out.
	pub dropped: Vec<(String, String)>,
}

/// The file's text for `routes`: the dynamic configuration of Traefik. Routes are in service
/// order, so the same table is the same bytes.
///
/// A route that cannot be served (an access rule the proxy would not read, a bad backend) is
/// left out and reported in [`Rendered::dropped`]: one application's stored settings must not
/// keep every other application on the edge from being served. Deploying that application on
/// its own server still fails on the same check.
///
/// # Errors
/// What is wrong with the table as a whole (not Traefik, a service listed twice, a bad private
/// entry, labels that do not make one configuration), in a message for whoever sent it.
pub fn render(routes: &RemoteRoutes) -> Result<Rendered, String> {
	validate(routes)?;
	let mut sorted: Vec<&RemoteRoute> = routes.routes.iter().collect();
	sorted.sort_by(|a, b| a.service.cmp(&b.service));
	let mut labels = Vec::new();
	let mut dropped = Vec::new();
	for route in sorted {
		match validate_route(route).and_then(|()| route_labels(route)) {
			Ok(route_labels) => labels.extend(route_labels),
			Err(reason) => {
				tracing::warn!(service = %route.service, %reason, "a remote route was left out");
				dropped.push((route.service.clone(), reason));
			}
		}
	}
	let text =
		serde_json::to_string_pretty(&labels_to_config(&labels)?).map_err(|e| e.to_string())?;
	Ok(Rendered {
		text: escape_templates(&text),
		dropped,
	})
}

/// Traefik's file provider runs the Go template engine over every file it reads, so a `{{` in a
/// header value or a redirect would be code (`{{ env "HOME" }}`) or break the whole file. Each
/// one becomes the template that prints it: <code>{{`{{`}}</code>.
fn escape_templates(text: &str) -> String {
	text.replace("{{", "{{`{{`}}")
}

/// Stores `text` as the routes file for Traefik to pick up. `Ok(true)` when it differs from
/// what was stored.
///
/// # Errors
/// The file cannot be written.
pub async fn write(data_dir: &Path, text: &str) -> std::io::Result<bool> {
	let _turn = WRITE.lock().await;
	let dir = dir(data_dir);
	let path = dir.join(FILE);
	if tokio::fs::read(&path)
		.await
		.is_ok_and(|old| old == text.as_bytes())
	{
		return Ok(false);
	}
	tokio::fs::create_dir_all(&dir).await?;
	// Outside the directory, which Traefik reads whole.
	let tmp = dir.with_extension("tmp");
	tokio::fs::write(&tmp, text).await?;
	tokio::fs::rename(&tmp, &path).await?;
	Ok(true)
}

fn validate(routes: &RemoteRoutes) -> Result<(), String> {
	if routes.ingress.proxy != Proxy::Traefik {
		return Err("remote routes need Traefik".to_string());
	}
	ingress::validate_private(&routes.ingress)?;
	let mut seen = Vec::new();
	for route in &routes.routes {
		if seen.contains(&route.service.as_str()) {
			return Err(format!("service {} is listed twice", route.service));
		}
		seen.push(&route.service);
	}
	Ok(())
}

fn validate_route(route: &RemoteRoute) -> Result<(), String> {
	let service = &route.service;
	let id = service.strip_prefix("app-").unwrap_or_default();
	if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
		return Err(format!("invalid service name {service:?}"));
	}
	if route
		.backend
		.parse::<SocketAddr>()
		.ok()
		.is_none_or(|a| a.port() == 0)
	{
		return Err(format!(
			"invalid backend {:?}, expected address:port",
			route.backend
		));
	}
	if !route.health_path.starts_with('/')
		|| !route.health_path.bytes().all(|b| b.is_ascii_graphic())
	{
		return Err(format!("invalid health path {:?}", route.health_path));
	}
	let routing = &route.routing;
	if !routing.http_hosts.is_empty() || !routing.edge_hosts.is_empty() {
		return Err("http_hosts and edge_hosts belong to the server that runs the service".into());
	}
	validate_hosts(routing)?;
	health_host(routing).ok_or("the route has no custom domain")?;
	if let Some(access) = &routing.access {
		deploy::validate_access(service, access)?;
	}
	deploy::validate_www(routing)?;
	deploy::validate_raw_routers(service, routing)
}

fn validate_hosts(routing: &Routing) -> Result<(), String> {
	let bad = |host: &str| format!("invalid host {host:?}");
	for host in &routing.https_hosts {
		if !ingress::valid_host(host, false) {
			return Err(bad(host));
		}
	}
	for dns in &routing.dns_hosts {
		let cert_ok = dns
			.cert
			.as_deref()
			.is_none_or(|cert| ingress::valid_host(cert, true));
		if !ingress::valid_host(&dns.host, true) || !cert_ok {
			return Err(bad(&dns.host));
		}
	}
	for path in &routing.paths {
		if !ingress::valid_host(&path.host, false) {
			return Err(bad(&path.host));
		}
		let prefix = &path.prefix;
		if !prefix.starts_with('/')
			|| prefix.len() < 2
			|| prefix.ends_with('/')
			|| !prefix.bytes().all(|b| b.is_ascii_graphic() && b != b'`')
		{
			return Err(format!("invalid path prefix {prefix:?}"));
		}
	}
	for www in &routing.www {
		if !ingress::valid_host(&www.from, false) || !ingress::valid_host(&www.to, false) {
			return Err(bad(&www.from));
		}
	}
	Ok(())
}

/// The host the backend's health check asks for: an exact custom host, or `health.` under a
/// wildcard, which is as good as any name the wildcard covers.
fn health_host(routing: &Routing) -> Option<String> {
	let hosts: Vec<&str> = routing
		.https_hosts
		.iter()
		.map(String::as_str)
		.chain(routing.dns_hosts.iter().map(|d| d.host.as_str()))
		.chain(routing.paths.iter().map(|p| p.host.as_str()))
		.collect();
	hosts
		.iter()
		.find(|h| !h.starts_with("*."))
		.map(|h| (*h).to_string())
		.or_else(|| {
			hosts
				.first()
				.and_then(|h| h.strip_prefix("*."))
				.map(|base| format!("health.{base}"))
		})
}

/// The labels of one route: what a deploy gives the routers of its custom domains (no plain
/// HTTP router, retries or sticky cookie: those belong to the server the containers are on),
/// and its service.
fn route_labels(route: &RemoteRoute) -> Result<Vec<(String, String)>, String> {
	let service = &route.service;
	let host = health_host(&route.routing).ok_or("the route has no custom domain")?;
	let mut labels = deploy::domain_labels(service, &route.routing, false);
	let base = format!("traefik.http.services.{service}.loadbalancer");
	let own = [
		(
			format!("{base}.servers[0].url"),
			format!("http://{}", route.backend),
		),
		(
			format!("{base}.healthcheck.path"),
			route.health_path.clone(),
		),
		(format!("{base}.healthcheck.hostname"), host),
		(
			format!("{base}.healthcheck.interval"),
			HEALTH_INTERVAL.to_string(),
		),
		(
			format!("{base}.healthcheck.timeout"),
			HEALTH_TIMEOUT.to_string(),
		),
	];
	// A hand-written option of the same name loses: it must not point the service elsewhere.
	labels.retain(|(key, _)| own.iter().all(|(k, _)| k != key));
	labels.extend(own);
	Ok(labels)
}

/// The options of Traefik's dynamic configuration that hold a list. Labels write one as a
/// comma-separated value; the file wants an array. Paths are relative to the router,
/// middleware or service, in lower case and without indexes.
const LISTS: &[(&str, &[&str])] = &[
	("routers", &["entrypoints"]),
	("routers", &["middlewares"]),
	("routers", &["tls", "domains", "sans"]),
	("middlewares", &["stripprefix", "prefixes"]),
	("middlewares", &["stripprefixregex", "regex"]),
	("middlewares", &["ipallowlist", "sourcerange"]),
	("middlewares", &["ipallowlist", "ipstrategy", "excludedips"]),
	("middlewares", &["basicauth", "users"]),
	("middlewares", &["digestauth", "users"]),
	("middlewares", &["compress", "encodings"]),
	("middlewares", &["compress", "excludedcontenttypes"]),
	("middlewares", &["compress", "includedcontenttypes"]),
	("middlewares", &["grpcweb", "alloworiginlist"]),
	(
		"middlewares",
		&["ratelimit", "sourcecriterion", "ipstrategy", "excludedips"],
	),
	(
		"middlewares",
		&[
			"inflightreq",
			"sourcecriterion",
			"ipstrategy",
			"excludedips",
		],
	),
	("middlewares", &["headers", "accesscontrolallowheaders"]),
	("middlewares", &["headers", "accesscontrolallowmethods"]),
	("middlewares", &["headers", "accesscontrolalloworiginlist"]),
	(
		"middlewares",
		&["headers", "accesscontrolalloworiginlistregex"],
	),
	("middlewares", &["headers", "accesscontrolexposeheaders"]),
	("middlewares", &["headers", "allowedhosts"]),
	("middlewares", &["headers", "hostsproxyheaders"]),
];

/// Names whose children are header names: their values are text whatever they look like.
const HEADER_MAPS: &[&str] = &[
	"customrequestheaders",
	"customresponseheaders",
	"sslproxyheaders",
];

/// One step of a label key: a name, and the index when it is `name[index]`.
struct Step {
	name: String,
	index: Option<usize>,
}

fn steps(path: &str) -> Result<Vec<Step>, String> {
	path.split('.')
		.map(|part| {
			let (name, index) = match part.split_once('[') {
				Some((name, rest)) => {
					let index = rest
						.strip_suffix(']')
						.and_then(|i| i.parse::<usize>().ok())
						.ok_or_else(|| format!("{path}: bad index in {part:?}"))?;
					(name, Some(index))
				}
				None => (part, None),
			};
			if name.is_empty() {
				return Err(format!("{path}: empty name"));
			}
			Ok(Step {
				name: name.to_string(),
				index,
			})
		})
		.collect()
}

/// A label value as the file would hold it: `true`, `false` and canonical integers as such,
/// anything else (`007`, `1.5`, a header value) as text.
fn scalar(value: &str) -> Value {
	match value {
		"true" => Value::Bool(true),
		"false" => Value::Bool(false),
		_ => value
			.parse::<i64>()
			.ok()
			.filter(|n| n.to_string() == value)
			.map_or_else(|| Value::String(value.to_string()), Value::from),
	}
}

/// The dynamic configuration (`http` only) the `traefik.http.<section>.<name>.<option>…` labels
/// of Traefik's docker provider stand for, which the file provider reads from a file instead.
///
/// - Names nest: `routers.web.tls.certresolver=le` is `http.routers.web.tls.certresolver`.
///   Keys keep their spelling; Traefik reads them without regard to case, in a file as in labels.
/// - `domains[0].main` is the first element of an array.
/// - The options of [`LISTS`] are arrays of their comma-separated values.
/// - `tls=true` next to `tls.certresolver=le` is the object `tls` holding the certresolver: a
///   `true` leaf that has children, or a middleware named only by `=true`, is an empty object.
/// - `true`, `false` and integers are booleans and numbers.
///
/// # Errors
/// A key that is not a `traefik.http` one, a bad index, two values for one option, or an
/// option that is both a value and a parent but for the `true` above.
pub(crate) fn labels_to_config(labels: &[(String, String)]) -> Result<Value, String> {
	let mut http = Map::new();
	for (key, value) in labels {
		let path = key
			.strip_prefix("traefik.http.")
			.ok_or_else(|| format!("{key}: not a traefik.http label"))?;
		let steps = steps(path)?;
		let [section, _name, rest @ ..] = steps.as_slice() else {
			return Err(format!("{key}: a section, a name and an option are needed"));
		};
		if rest.is_empty()
			|| !matches!(
				section.name.as_str(),
				"routers" | "middlewares" | "services"
			) {
			return Err(format!("{key}: not a router, middleware or service option"));
		}
		let relative: Vec<String> = rest.iter().map(|s| s.name.to_ascii_lowercase()).collect();
		let leaf = leaf_value(&section.name, &relative, value);
		if matches!(leaf, Leaf::Skip) {
			continue;
		}
		let mut node = &mut http;
		for step in &steps[..steps.len() - 1] {
			node = descend(node, step, key)?;
		}
		let last = &steps[steps.len() - 1];
		set(node, last, leaf, key)?;
	}
	check_arrays(&Value::Object(http.clone()))?;
	Ok(if http.is_empty() {
		Value::Object(Map::new())
	} else {
		serde_json::json!({ "http": http })
	})
}

enum Leaf {
	Skip,
	Value(Value),
}

fn leaf_value(section: &str, relative: &[String], value: &str) -> Leaf {
	let names: Vec<&str> = relative.iter().map(String::as_str).collect();
	let toggle = (section == "middlewares" && names.len() == 1)
		|| (section == "routers" && names == ["tls"]);
	if toggle {
		return match value {
			"false" => Leaf::Skip,
			"true" => Leaf::Value(Value::Object(Map::new())),
			_ => Leaf::Value(scalar(value)),
		};
	}
	if LISTS
		.iter()
		.any(|(s, path)| *s == section && *path == names)
	{
		return Leaf::Value(Value::Array(
			value
				.split(',')
				.filter(|v| !v.is_empty())
				.map(|v| Value::String(v.to_string()))
				.collect(),
		));
	}
	let text = names
		.iter()
		.take(names.len() - 1)
		.any(|n| HEADER_MAPS.contains(n))
		|| names.windows(2).any(|w| w == ["healthcheck", "headers"]);
	Leaf::Value(if text {
		Value::String(value.to_string())
	} else {
		scalar(value)
	})
}

/// The child of `node` a step names: an object, or the element of an array when it has an index.
fn descend<'a>(
	node: &'a mut Map<String, Value>,
	step: &Step,
	key: &str,
) -> Result<&'a mut Map<String, Value>, String> {
	let slot = node
		.entry(step.name.clone())
		.or_insert_with(|| match step.index {
			Some(_) => Value::Array(Vec::new()),
			None => Value::Object(Map::new()),
		});
	// A `true` with children is the object that holds them.
	if *slot == Value::Bool(true) {
		*slot = Value::Object(Map::new());
	}
	let child = match (slot, step.index) {
		(Value::Object(map), None) => return Ok(map),
		(Value::Array(items), Some(i)) => {
			if items.len() <= i {
				items.resize(i + 1, Value::Null);
			}
			&mut items[i]
		}
		_ => {
			return Err(format!(
				"{key}: {} is used as value and as parent",
				step.name
			));
		}
	};
	if child.is_null() {
		*child = Value::Object(Map::new());
	}
	child
		.as_object_mut()
		.ok_or_else(|| format!("{key}: {} is used as value and as parent", step.name))
}

fn set(node: &mut Map<String, Value>, step: &Step, leaf: Leaf, key: &str) -> Result<(), String> {
	let Leaf::Value(value) = leaf else {
		return Ok(());
	};
	if step.index.is_some() {
		return Err(format!("{key}: an index needs an option after it"));
	}
	match node.get(&step.name) {
		None => {}
		// Children came first and the leaf only switches the option on.
		Some(Value::Object(_)) if value == Value::Object(Map::new()) => return Ok(()),
		Some(Value::Object(_)) if value == Value::Bool(true) => return Ok(()),
		Some(old) if *old == value => return Ok(()),
		Some(_) => return Err(format!("{key}: set twice, or both value and parent")),
	}
	node.insert(step.name.clone(), value);
	Ok(())
}

/// An index that skipped a number leaves a hole, which Traefik would read as an empty element.
fn check_arrays(value: &Value) -> Result<(), String> {
	match value {
		Value::Array(items) => {
			if items.iter().any(Value::is_null) {
				return Err("a label indexes past the elements before it".to_string());
			}
			items.iter().try_for_each(check_arrays)
		}
		Value::Object(map) => map.values().try_for_each(check_arrays),
		_ => Ok(()),
	}
}

#[cfg(test)]
mod tests {
	use proto::{AccessRules, DnsHost, Ingress, PathRoute, RegexRedirect};
	use serde_json::json;

	use super::*;

	fn ingress() -> Ingress {
		Ingress {
			http_port: 80,
			https_port: 443,
			acme_email: Some("ops@example.com".to_string()),
			proxy: Proxy::Traefik,
			acme_directory: None,
			acme_ca_file: None,
			dns: Vec::new(),
			private: None,
		}
	}

	fn routing() -> Routing {
		Routing {
			http_hosts: Vec::new(),
			https_hosts: vec!["shop.example.com".to_string()],
			dns_hosts: Vec::new(),
			paths: Vec::new(),
			www: Vec::new(),
			https_port: None,
			access: None,
			edge_hosts: Vec::new(),
			tunnel_hosts: Vec::new(),
			request_log: false,
		}
	}

	fn route(service: &str, routing: Routing) -> RemoteRoute {
		RemoteRoute {
			service: service.to_string(),
			routing,
			backend: "10.0.0.7:8480".to_string(),
			health_path: "/".to_string(),
		}
	}

	fn table(routes: Vec<RemoteRoute>) -> RemoteRoutes {
		RemoteRoutes {
			ingress: ingress(),
			routes,
		}
	}

	fn config(routing: Routing) -> Value {
		let text = render(&table(vec![route("app-1", routing)])).unwrap();
		serde_json::from_str::<Value>(&text).unwrap()["http"].clone()
	}

	fn label(key: &str, value: &str) -> (String, String) {
		(format!("traefik.http.{key}"), value.to_string())
	}

	#[test]
	fn a_host_with_tls_is_a_router_with_a_resolver_and_a_service_with_a_health_check() {
		let http = config(routing());
		assert_eq!(
			http["routers"]["app-1-secure"],
			json!({
				"rule": "Host(`shop.example.com`)",
				"entrypoints": ["websecure"],
				"tls": { "certresolver": "le" },
				"service": "app-1",
			})
		);
		assert_eq!(
			http["services"]["app-1"],
			json!({ "loadbalancer": {
				"servers": [{ "url": "http://10.0.0.7:8480" }],
				"healthcheck": {
					"path": "/",
					"hostname": "shop.example.com",
					"interval": "5s",
					"timeout": "3s",
				},
			}})
		);
		assert!(
			http["routers"].get("app-1").is_none(),
			"the edge has no plain HTTP router"
		);
	}

	#[test]
	fn a_dns_host_lists_its_certificate_domains_and_a_wildcard_checks_health_under_it() {
		let mut r = routing();
		r.https_hosts.clear();
		r.dns_hosts = vec![DnsHost {
			host: "*.example.com".to_string(),
			provider: 5,
			cert: None,
		}];
		let http = config(r);
		assert_eq!(
			http["routers"]["app-1-secure-dns5-wild"],
			json!({
				"rule": "HostRegexp(`^[^.]+\\.example\\.com$`)",
				"entrypoints": ["websecure"],
				"tls": {
					"certresolver": "le-dns-5",
					"domains": [{ "main": "*.example.com" }],
				},
				"service": "app-1",
				"priority": 1,
			})
		);
		assert_eq!(
			http["services"]["app-1"]["loadbalancer"]["healthcheck"]["hostname"],
			"health.example.com"
		);
	}

	#[test]
	fn an_exact_host_is_the_health_host_even_after_a_wildcard() {
		let mut r = routing();
		r.https_hosts.clear();
		r.dns_hosts = vec![
			DnsHost {
				host: "*.example.com".to_string(),
				provider: 5,
				cert: None,
			},
			DnsHost {
				host: "app.example.org".to_string(),
				provider: 6,
				cert: None,
			},
		];
		assert_eq!(health_host(&r).as_deref(), Some("app.example.org"));
	}

	#[test]
	fn a_path_router_strips_its_prefix_through_a_middleware_list() {
		let mut r = routing();
		r.paths = vec![PathRoute {
			host: "shop.example.com".to_string(),
			prefix: "/api".to_string(),
			strip: true,
			provider: None,
			upstream_host: None,
		}];
		let http = config(r);
		let router = &http["routers"]["app-1-secure-path0"];
		assert_eq!(
			router["rule"],
			"Host(`shop.example.com`) && (Path(`/api`) || PathPrefix(`/api/`))"
		);
		assert_eq!(router["middlewares"], json!(["app-1-secure-path0-strip"]));
		assert_eq!(router["tls"], json!({ "certresolver": "le" }));
		assert!(router["priority"].is_u64(), "{router}");
		assert_eq!(
			http["middlewares"]["app-1-secure-path0-strip"],
			json!({ "stripprefix": { "prefixes": ["/api"] } })
		);
	}

	#[test]
	fn redirects_become_a_router_on_web_and_typed_middlewares() {
		let mut r = routing();
		r.https_port = Some(8443);
		r.access = Some(AccessRules {
			redirect_https: true,
			redirect_permanent: true,
			redirect_rules: vec![RegexRedirect {
				regex: "^https://shop.example.com/old/(.*)".to_string(),
				replacement: "https://shop.example.com/new/${1}".to_string(),
			}],
			..AccessRules::default()
		});
		let http = config(r);
		assert_eq!(
			http["routers"]["app-1-redirect-https"],
			json!({
				"rule": "Host(`shop.example.com`)",
				"entrypoints": ["web"],
				"service": "app-1",
				"middlewares": ["app-1-https"],
			})
		);
		assert_eq!(
			http["middlewares"]["app-1-https"],
			json!({ "redirectscheme": { "scheme": "https", "permanent": true, "port": 8443 } })
		);
		assert_eq!(
			http["middlewares"]["app-1-redir0"],
			json!({ "redirectregex": {
				"regex": "^https://shop.example.com/old/(.*)",
				"replacement": "https://shop.example.com/new/${1}",
				"permanent": true,
			}})
		);
		assert_eq!(
			http["routers"]["app-1-secure"]["middlewares"],
			json!(["app-1-redir0"]),
			"the redirect rule runs on the HTTPS router"
		);
	}

	#[test]
	fn access_rules_become_lists_numbers_booleans_and_text() {
		let mut r = routing();
		r.access = Some(AccessRules {
			allow: vec!["10.0.0.0/8".to_string(), "192.168.0.0/16".to_string()],
			rate_average: Some(5),
			rate_burst: Some(10),
			basic_auth: vec!["ann:$2y$05$abc".to_string(), "bob:$2y$05$def".to_string()],
			security_headers: true,
			max_body_bytes: Some(1_048_576),
			request_headers: [("X-Build".to_string(), "007".to_string())].into(),
			response_headers: [("X-Flag".to_string(), "true".to_string())].into(),
			..AccessRules::default()
		});
		let http = config(r);
		let m = &http["middlewares"];
		assert_eq!(
			m["app-1-allow"],
			json!({ "ipallowlist": { "sourcerange": ["10.0.0.0/8", "192.168.0.0/16"] } })
		);
		assert_eq!(
			m["app-1-rate"],
			json!({ "ratelimit": { "average": 5, "burst": 10 } })
		);
		assert_eq!(
			m["app-1-auth"],
			json!({ "basicauth": { "users": ["ann:$2y$05$abc", "bob:$2y$05$def"] } })
		);
		assert_eq!(
			m["app-1-body"],
			json!({ "buffering": { "maxrequestbodybytes": 1_048_576 } })
		);
		assert_eq!(m["app-1-headers"]["headers"]["stsseconds"], 31_536_000);
		assert_eq!(m["app-1-headers"]["headers"]["framedeny"], true);
		assert_eq!(
			m["app-1-custom"],
			json!({ "headers": {
				"customrequestheaders": { "X-Build": "007" },
				"customresponseheaders": { "X-Flag": "true" },
			}}),
			"header values stay text"
		);
		assert_eq!(
			http["routers"]["app-1-secure"]["middlewares"],
			json!([
				"app-1-allow",
				"app-1-rate",
				"app-1-auth",
				"app-1-body",
				"app-1-headers",
				"app-1-custom"
			])
		);
	}

	#[test]
	fn raw_labels_join_the_routers_and_cannot_move_the_backend() {
		let mut r = routing();
		r.access = Some(AccessRules {
			raw_labels: vec![
				"traefik.http.middlewares.app-1-raw-x.headers.customresponseheaders.X-Raw=yes"
					.to_string(),
				"traefik.http.routers.app-1-secure.middlewares=app-1-raw-x".to_string(),
				"traefik.http.services.app-1.loadbalancer.healthcheck.interval=1h".to_string(),
			],
			..AccessRules::default()
		});
		let http = config(r);
		assert_eq!(
			http["routers"]["app-1-secure"]["middlewares"],
			json!(["app-1-raw-x"])
		);
		assert_eq!(
			http["services"]["app-1"]["loadbalancer"]["healthcheck"]["interval"],
			"5s"
		);
	}

	#[test]
	fn a_raw_label_for_the_plain_router_is_refused_because_the_edge_has_none() {
		let mut r = routing();
		r.access = Some(AccessRules {
			raw_labels: vec!["traefik.http.routers.app-1.middlewares=app-1-raw-x".to_string()],
			..AccessRules::default()
		});
		let err = render(&table(vec![route("app-1", r)])).unwrap_err();
		assert!(err.contains("has no router app-1"), "{err}");
	}

	#[test]
	fn tls_true_next_to_its_options_is_one_object_whatever_the_order() {
		let both = [
			label("routers.r.tls", "true"),
			label("routers.r.tls.certresolver", "le"),
		];
		let reversed = [both[1].clone(), both[0].clone()];
		for labels in [&both[..], &reversed[..]] {
			assert_eq!(
				labels_to_config(labels).unwrap(),
				json!({ "http": { "routers": { "r": { "tls": { "certresolver": "le" } } } } })
			);
		}
		assert_eq!(
			labels_to_config(&[label("routers.r.tls", "true")]).unwrap(),
			json!({ "http": { "routers": { "r": { "tls": {} } } } })
		);
		assert_eq!(
			labels_to_config(&[label("routers.r.tls", "false")]).unwrap(),
			json!({})
		);
		assert_eq!(
			labels_to_config(&[label("middlewares.c.compress", "true")]).unwrap(),
			json!({ "http": { "middlewares": { "c": { "compress": {} } } } })
		);
	}

	#[test]
	fn indexes_make_arrays_in_order_and_a_hole_is_refused() {
		let ok = labels_to_config(&[
			label("routers.r.tls.domains[1].main", "b.example.com"),
			label("routers.r.tls.domains[0].main", "a.example.com"),
			label(
				"routers.r.tls.domains[0].sans",
				"x.a.example.com,y.a.example.com",
			),
		])
		.unwrap();
		assert_eq!(
			ok["http"]["routers"]["r"]["tls"]["domains"],
			json!([
				{ "main": "a.example.com", "sans": ["x.a.example.com", "y.a.example.com"] },
				{ "main": "b.example.com" },
			])
		);
		let hole = labels_to_config(&[label("routers.r.tls.domains[1].main", "b.example.com")]);
		assert!(hole.is_err());
	}

	#[test]
	fn labels_that_do_not_make_one_configuration_are_refused() {
		for labels in [
			vec![("traefik.enable".to_string(), "true".to_string())],
			vec![label("routers.r", "x")],
			vec![label("tcp.routers.r.rule", "x")],
			vec![label("widgets.w.size", "3")],
			vec![
				label("routers.r.priority", "1"),
				label("routers.r.priority", "2"),
			],
			vec![
				label("routers.r.rule", "x"),
				label("routers.r.rule.more", "y"),
			],
			vec![label("routers.r.tls.domains[x].main", "a")],
		] {
			assert!(labels_to_config(&labels).is_err(), "{labels:?}");
		}
	}

	#[test]
	fn a_list_option_is_an_array_even_with_one_element_and_text_keeps_its_commas() {
		let c = labels_to_config(&[
			label("routers.r.entrypoints", "web"),
			label("middlewares.h.headers.customresponseheaders.X-List", "a,b"),
		])
		.unwrap();
		assert_eq!(c["http"]["routers"]["r"]["entrypoints"], json!(["web"]));
		assert_eq!(
			c["http"]["middlewares"]["h"]["headers"]["customresponseheaders"]["X-List"],
			"a,b"
		);
	}

	#[test]
	fn template_delimiters_in_a_value_are_escaped_for_the_file_provider() {
		let mut r = routing();
		r.access = Some(AccessRules {
			response_headers: [("X-A".to_string(), "{{ env \"HOME\" }} {{{".to_string())].into(),
			..AccessRules::default()
		});
		let text = render(&table(vec![route("app-1", r)])).unwrap();
		assert!(!text.replace("{{`{{`}}", "").contains("{{"), "{text}");
		assert!(
			text.contains("{{`{{`}} env \\\"HOME\\\" }} {{`{{`}}{"),
			"{text}"
		);
	}

	#[test]
	fn the_table_is_the_same_bytes_in_any_order_and_empty_is_an_empty_object() {
		let one = route("app-1", routing());
		let two = route("app-2", routing());
		assert_eq!(
			render(&table(vec![one.clone(), two.clone()])).unwrap(),
			render(&table(vec![two, one])).unwrap()
		);
		assert_eq!(render(&table(Vec::new())).unwrap(), "{}");
	}

	/// The strict reading the older tests make: any route left out is an error.
	fn render(table: &RemoteRoutes) -> Result<String, String> {
		let made = super::render(table)?;
		match made.dropped.first() {
			Some((service, reason)) => Err(format!("{service}: {reason}")),
			None => Ok(made.text),
		}
	}

	#[test]
	fn one_route_with_a_stored_redirect_the_proxy_cannot_read_does_not_take_the_others_down() {
		let with_redirect = |regex: &str| {
			let mut r = routing();
			r.access = Some(AccessRules {
				redirect_rules: vec![proto::RegexRedirect {
					regex: regex.to_owned(),
					replacement: "https://x.example/".to_owned(),
				}],
				..AccessRules::default()
			});
			r
		};
		let mut ok = routing();
		ok.https_hosts = vec!["one.example.com".into()];
		let mut bad = with_redirect("^/a{1001}");
		bad.https_hosts = vec!["two.example.com".into()];
		let made = super::render(&table(vec![route("app-1", ok), route("app-2", bad)])).unwrap();
		assert_eq!(made.dropped.len(), 1);
		assert_eq!(made.dropped[0].0, "app-2");
		assert!(
			made.dropped[0].1.contains("at most 1000"),
			"{:?}",
			made.dropped
		);
		assert!(made.text.contains("one.example.com"));
		assert!(!made.text.contains("two.example.com"));
		assert!(!made.text.contains("app-2"));
	}

	#[test]
	fn routes_that_cannot_be_served_are_refused_with_the_reason() {
		let refused = |mutate: &dyn Fn(&mut RemoteRoute)| {
			let mut r = route("app-1", routing());
			mutate(&mut r);
			render(&table(vec![r])).unwrap_err()
		};
		assert!(refused(&|r| r.service = "db-1".into()).contains("invalid service"));
		assert!(refused(&|r| r.service = "app-".into()).contains("invalid service"));
		assert!(refused(&|r| r.service = "app-1x".into()).contains("invalid service"));
		for backend in ["10.0.0.7", "host:8480", "10.0.0.7:0", "10.0.0.7:99999", ""] {
			assert!(
				refused(&|r| r.backend = backend.into()).contains("invalid backend"),
				"{backend}"
			);
		}
		for path in ["health", "/a b", "/a\nb", ""] {
			assert!(
				refused(&|r| r.health_path = path.into()).contains("invalid health path"),
				"{path:?}"
			);
		}
		assert!(
			refused(&|r| r.routing.http_hosts = vec!["a.example.com".into()])
				.contains("http_hosts")
		);
		assert!(
			refused(&|r| r.routing.edge_hosts = vec!["a.example.com".into()])
				.contains("edge_hosts")
		);
		for host in [
			"a`b.example.com",
			"a b",
			"-a.example.com",
			"a..com",
			"*.example.com",
			"",
		] {
			assert!(
				refused(&|r| r.routing.https_hosts = vec![host.into()]).contains("invalid host"),
				"{host:?}"
			);
		}
		assert!(
			refused(&|r| {
				r.routing.https_hosts.clear();
				r.routing.paths = vec![PathRoute {
					host: "a.example.com".into(),
					prefix: "/api/".into(),
					strip: false,
					provider: None,
					upstream_host: None,
				}];
			})
			.contains("invalid path prefix")
		);
		assert!(refused(&|r| r.routing.https_hosts.clear()).contains("no custom domain"));
		assert!(
			refused(&|r| {
				r.routing.access = Some(AccessRules {
					basic_auth: vec!["ann:plain".into()],
					..AccessRules::default()
				});
			})
			.contains("basic auth")
		);
	}

	#[test]
	fn the_table_is_refused_for_podgate_a_listed_twice_service_and_a_bad_private_entry() {
		let mut t = table(vec![route("app-1", routing())]);
		t.ingress.proxy = Proxy::Podgate;
		assert_eq!(render(&t).unwrap_err(), "remote routes need Traefik");
		let t = table(vec![route("app-1", routing()), route("app-1", routing())]);
		assert!(render(&t).unwrap_err().contains("listed twice"));
		let mut t = table(vec![route("app-1", routing())]);
		t.ingress.private = Some(proto::PrivateEntry {
			host_ip: "not-an-ip".into(),
			port: 8480,
		});
		assert!(render(&t).unwrap_err().contains("private address"));
	}

	#[tokio::test]
	async fn writing_the_same_text_again_leaves_the_file_alone() {
		let data = tempfile::tempdir().unwrap();
		assert!(!present(data.path()).await.unwrap());
		assert!(write(data.path(), "{}").await.unwrap());
		assert!(present(data.path()).await.unwrap());
		let path = dir(data.path()).join(FILE);
		let first = std::fs::metadata(&path).unwrap().modified().unwrap();
		tokio::time::sleep(std::time::Duration::from_millis(20)).await;
		assert!(!write(data.path(), "{}").await.unwrap());
		assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), first);
		assert!(write(data.path(), "{\"http\":{}}").await.unwrap());
		assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"http\":{}}");
		let entries: Vec<_> = std::fs::read_dir(dir(data.path()))
			.unwrap()
			.map(|e| e.unwrap().file_name())
			.collect();
		assert_eq!(
			entries,
			[FILE],
			"no temporary file left in what Traefik reads"
		);
		assert!(!data.path().join("traefik-dynamic.tmp").exists());
	}
}
