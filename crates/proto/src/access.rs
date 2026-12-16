//! Checks on the parts of an application's access rules that end up in Traefik labels: custom
//! headers, redirects and the hand-written labels of an administrator. The control plane runs
//! them when the rules are saved, the agent again before it writes the labels, so what the
//! agent refuses is what a deploy would have failed on.

use crate::RegexRedirect;

/// Most custom headers per direction.
pub const MAX_HEADERS: usize = 20;
/// Most regular-expression redirects.
pub const MAX_REDIRECTS: usize = 10;
/// Most hand-written labels.
pub const MAX_RAW_LABELS: usize = 50;
/// Longest header value, regular expression, replacement or label value.
pub const MAX_TEXT: usize = 1024;

/// Headers the proxy or the HTTP stack owns: setting one would break the connection or the
/// framing of the request.
/// The middleware types a hand-written label may define. None of them names another middleware,
/// a service or an address.
pub const RAW_MIDDLEWARES: &[&str] = &[
	"addprefix",
	"basicauth",
	"buffering",
	"circuitbreaker",
	"compress",
	"contenttype",
	"digestauth",
	"grpcweb",
	"headers",
	"inflightreq",
	"ipallowlist",
	"passtlsclientcert",
	"ratelimit",
	"redirectregex",
	"redirectscheme",
	"replacepath",
	"replacepathregex",
	"retry",
	"stripprefix",
	"stripprefixregex",
];

/// Option names, at any depth, that point outside the middleware: a file or an address inside
/// the proxy, or another object.
const POINTING_OPTIONS: &[&str] = &[
	"usersfile",
	"redis",
	"service",
	"address",
	"tls",
	"ca",
	"cert",
	"key",
	"middlewares",
	"serverstransport",
];

const OWNED_HEADERS: &[&str] = &[
	"host",
	"content-length",
	"transfer-encoding",
	"connection",
	"keep-alive",
	"te",
	"trailer",
	"upgrade",
	"proxy-authorization",
	"proxy-authenticate",
];

/// Text that fits in one label value: printable ASCII or a space, nothing longer than
/// [`MAX_TEXT`]. No control characters, so a value can never end the label it is in.
fn plain(text: &str) -> bool {
	text.len() <= MAX_TEXT && text.bytes().all(|b| b == b' ' || b.is_ascii_graphic())
}

/// The other spelling of `host`: `www.` removed, or added. It is its own inverse.
#[must_use]
pub fn counterpart(host: &str) -> String {
	host.strip_prefix("www.")
		.map_or_else(|| format!("www.{host}"), str::to_owned)
}

/// A custom header: a name of letters, digits and `-` (the name is part of a label key, where
/// a `.` would start a new level) that the proxy does not own, and a plain value. An empty
/// value removes the header.
///
/// # Errors
/// A message for the form.
pub fn check_header(name: &str, value: &str) -> Result<(), String> {
	if name.is_empty()
		|| name.len() > 64
		|| !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
	{
		return Err(format!(
			"header name {name:?}: use letters, digits and -, up to 64 characters"
		));
	}
	if OWNED_HEADERS.contains(&name.to_ascii_lowercase().as_str()) {
		return Err(format!("the {name} header is set by the proxy itself"));
	}
	if !plain(value) {
		return Err(format!(
			"the value of {name}: printable characters only, up to {MAX_TEXT}"
		));
	}
	Ok(())
}

/// Largest repeat count Go's regexp accepts, alone or as the product of nested repeats.
const RE2_MAX_REPEAT: u32 = 1000;

/// The part of Rust `regex` syntax that Traefik (Go, RE2) reads the same way: Rust accepts
/// look-around-free expressions with repeat counts of any size, Go refuses a count above 1000
/// (nested counts multiply), and Traefik then drops the whole middleware and with it the
/// router. Look-around (`(?=`, `(?!`, `(?<=`, `(?<!`) is refused here for the same reason in the
/// other direction: no engine of ours reads it either.
///
/// # Errors
/// A message for the form.
pub fn re2_subset(expr: &str) -> Result<(), String> {
	let b = expr.as_bytes();
	// The largest repeat product inside each open group; the last element is the open group.
	let mut groups: Vec<u32> = vec![1];
	let mut last_atom: u32 = 1;
	let mut i = 0;
	let too_big = || {
		format!(
			"the expression {expr:?} repeats more than {RE2_MAX_REPEAT} times; the proxy's regular expressions (RE2) allow at most {RE2_MAX_REPEAT}, counting nested repeats together"
		)
	};
	while i < b.len() {
		match b[i] {
			b'\\' => {
				i += 2;
				last_atom = 1;
				continue;
			}
			b'[' => {
				i = skip_class(b, i);
				last_atom = 1;
				continue;
			}
			b'(' => {
				if b[i + 1..].starts_with(b"?") {
					let rest = &b[i + 2..];
					if [&b"="[..], b"!", b"<=", b"<!"]
						.iter()
						.any(|p| rest.starts_with(p))
					{
						return Err(format!(
							"the expression {expr:?} uses look-around, which the proxy's regular expressions (RE2) do not have"
						));
					}
				}
				groups.push(1);
				last_atom = 1;
			}
			b')' if groups.len() > 1 => {
				last_atom = groups.pop().unwrap_or(1);
				if let Some(parent) = groups.last_mut() {
					*parent = (*parent).max(last_atom);
				}
			}
			b'{' => {
				if let Some((count, end)) = repeat_count(b, i) {
					if count > RE2_MAX_REPEAT {
						return Err(too_big());
					}
					if count > 0 {
						last_atom = last_atom.saturating_mul(count);
						if last_atom > RE2_MAX_REPEAT {
							return Err(too_big());
						}
						if let Some(group) = groups.last_mut() {
							*group = (*group).max(last_atom);
						}
					}
					i = end;
					continue;
				}
				last_atom = 1;
			}
			_ => last_atom = 1,
		}
		i += 1;
	}
	Ok(())
}

/// Index after the character class that opens at `start` (`[`).
fn skip_class(b: &[u8], start: usize) -> usize {
	let mut i = start + 1;
	if b.get(i) == Some(&b'^') {
		i += 1;
	}
	// A `]` first in the class is a member.
	if b.get(i) == Some(&b']') {
		i += 1;
	}
	while i < b.len() {
		match b[i] {
			b'\\' => i += 2,
			b'[' if b.get(i + 1) == Some(&b':') => {
				i = b[i..]
					.windows(2)
					.position(|w| w == b":]")
					.map_or(b.len(), |at| i + at + 2);
			}
			b']' => return i + 1,
			_ => i += 1,
		}
	}
	b.len()
}

/// A repeat `{n}`, `{n,}` or `{n,m}` at `start` (`{`): the count Go compares with its limit (the
/// maximum, or the minimum when there is none) and the index after the `}`. Anything else
/// after a `{` is a literal brace in both engines.
fn repeat_count(b: &[u8], start: usize) -> Option<(u32, usize)> {
	let close = start + b[start..].iter().position(|&c| c == b'}')?;
	let body = std::str::from_utf8(&b[start + 1..close]).ok()?;
	let number = |s: &str| {
		(!s.is_empty() && s.bytes().all(|c| c.is_ascii_digit()))
			.then(|| s.parse::<u32>().unwrap_or(u32::MAX))
	};
	let count = match body.split_once(',') {
		None => number(body)?,
		Some((min, "")) => number(min)?,
		Some((min, max)) => {
			let min = number(min)?;
			number(max)?.max(min)
		}
	};
	Some((count, close + 1))
}

/// The shape of a regex redirect: both parts plain text, and an expression within the syntax
/// the proxy reads ([`re2_subset`]). Whether the expression compiles is for whoever has a regex
/// engine.
///
/// # Errors
/// A message for the form.
pub fn check_redirect(redirect: &RegexRedirect) -> Result<(), String> {
	if redirect.regex.is_empty() || !plain(&redirect.regex) {
		return Err(format!(
			"redirect expression {:?}: printable characters only, up to {MAX_TEXT}",
			redirect.regex
		));
	}
	re2_subset(&redirect.regex)?;
	if redirect.replacement.is_empty() || !plain(&redirect.replacement) {
		return Err(format!(
			"redirect target {:?}: printable characters only, up to {MAX_TEXT}",
			redirect.replacement
		));
	}
	Ok(())
}

/// Splits and checks a hand-written `key=value` label of `service`, returning the key in
/// lower case (Traefik reads keys without regard to case) and the value.
///
/// An administrator may add what only touches the service's own objects:
/// - a middleware named `<service>-raw-<name>` of one of [`RAW_MIDDLEWARES`], which only act
///   on the request or response (`traefik.http.middlewares.<service>-raw-x.headers.…`),
/// - the `middlewares` of a router of the service (`<service>` or `<service>-…`), naming
///   middlewares of the service only,
/// - an option of the service's load balancer, except its servers.
///
/// Everything else is refused: other applications' routers, services and middlewares, and the
/// service's own rule, entrypoints, TLS and servers, which are what decides whose traffic it
/// receives. So are the middleware types that name another object or an address (`chain`,
/// `errors`, `forwardauth`, `mirroring`, plugins) and the options that do (`usersfile`, a Redis
/// address, TLS files): they would reach another application's service or middleware, or make
/// the proxy call an address of its own network.
///
/// # Errors
/// A message for the form.
pub fn check_raw_label(service: &str, label: &str) -> Result<(String, String), String> {
	let (key, value) = label
		.split_once('=')
		.ok_or_else(|| format!("{label:?} is not key=value"))?;
	let key = key.trim().to_ascii_lowercase();
	if key.is_empty()
		|| key.len() > 256
		|| !key.bytes().all(|b| {
			b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-' | b'_')
		}) {
		return Err(format!("label key {key:?}: letters, digits and . - _"));
	}
	if !plain(value) {
		return Err(format!(
			"the value of {key}: printable characters only, up to {MAX_TEXT}"
		));
	}
	let refuse = || {
		Err(format!(
			"{key} is not allowed: only middlewares named {service}-raw-…, the middlewares of the \
			routers of {service}, and load balancer options of {service} (not its servers)"
		))
	};
	let pointing = |option: &str| {
		option
			.split('.')
			.find(|p| POINTING_OPTIONS.contains(p))
			.map(|part| {
				format!("{key}: {part} points at a file, an address or another object of the proxy")
			})
	};
	if let Some(rest) = key.strip_prefix("traefik.http.middlewares.") {
		let Some((name, option)) = rest.split_once('.') else {
			return refuse();
		};
		let tail = name.strip_prefix(&format!("{service}-raw-"));
		if tail.is_none_or(str::is_empty) || option.is_empty() {
			return refuse();
		}
		let kind = option.split('.').next().unwrap_or_default();
		if !RAW_MIDDLEWARES.contains(&kind) {
			return Err(format!(
				"{key}: {kind:?} is not an allowed middleware type ({})",
				RAW_MIDDLEWARES.join(", ")
			));
		}
		if let Some(why) = pointing(option) {
			return Err(why);
		}
	} else if let Some(rest) = key.strip_prefix("traefik.http.routers.") {
		let Some((router, option)) = rest.split_once('.') else {
			return refuse();
		};
		// Only the routers the deploy writes for the service: a router named anything else
		// would be a new one, with the proxy's default rule.
		let writes = router == service || router.starts_with(&format!("{service}-secure"));
		if !writes || option != "middlewares" {
			return refuse();
		}
		for name in value.split(',') {
			let base = name.strip_suffix("@docker").unwrap_or(name);
			let ok = base.starts_with(&format!("{service}-"))
				&& base
					.bytes()
					.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
			if !ok {
				return Err(format!(
					"{key}: {name:?} is not a middleware of {service} ({service}-…)"
				));
			}
		}
	} else if let Some(rest) = key.strip_prefix("traefik.http.services.") {
		let Some((name, option)) = rest.split_once('.') else {
			return refuse();
		};
		let Some(option) = option.strip_prefix("loadbalancer.") else {
			return refuse();
		};
		if name != service || option.is_empty() || option.starts_with("server") {
			return refuse();
		}
		if let Some(why) = pointing(option) {
			return Err(why);
		}
	} else {
		return refuse();
	}
	Ok((key, value.to_owned()))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn headers_keep_to_names_a_label_key_can_hold_and_values_that_cannot_end_a_label() {
		assert!(check_header("X-Frame-Options", "SAMEORIGIN").is_ok());
		assert!(check_header("X-Remove-Me", "").is_ok());
		for (name, value) in [
			("", "v"),
			("a.b", "v"),
			("a b", "v"),
			("Host", "evil.example.com"),
			("content-LENGTH", "0"),
			("X-A", "line\nbreak"),
			("X-A", "caf\u{e9}"),
		] {
			assert!(check_header(name, value).is_err(), "{name:?} {value:?}");
		}
		assert!(check_header("X-A", &"v".repeat(MAX_TEXT + 1)).is_err());
	}

	#[test]
	fn raw_labels_reach_only_what_belongs_to_the_service() {
		let ok = |l: &str| check_raw_label("app-1", l).map(|(k, _)| k);
		assert_eq!(
			ok(
				"traefik.http.middlewares.app-1-raw-cors.headers.accesscontrolalloworiginlist=https://a.example.com"
			),
			Ok(
				"traefik.http.middlewares.app-1-raw-cors.headers.accesscontrolalloworiginlist"
					.to_owned()
			)
		);
		assert!(ok("Traefik.HTTP.Routers.app-1-secure.middlewares=app-1-raw-cors").is_ok());
		assert!(
			ok("traefik.http.routers.app-1.middlewares=app-1-raw-a,app-1-allow@docker").is_ok()
		);
		assert!(ok("traefik.http.services.app-1.loadbalancer.passhostheader=false").is_ok());
		assert!(ok("traefik.http.services.app-1.loadbalancer.healthcheck.path=/up").is_ok());
		for bad in [
			"nonsense",
			"traefik.enable=false",
			// Other applications, and the names that merely start like ours.
			"traefik.http.routers.app-2.middlewares=app-1-raw-a",
			"traefik.http.routers.app-10.middlewares=app-1-raw-a",
			"traefik.http.middlewares.app-2-raw-a.headers.x=y",
			"traefik.http.middlewares.app-1-allow.ipallowlist.sourcerange=0.0.0.0/0",
			"traefik.http.middlewares.app-1-raw-.headers.x=y",
			"traefik.http.services.app-2.loadbalancer.passhostheader=false",
			// What decides whose traffic the service gets.
			"traefik.http.routers.app-1.rule=Host(`other.example.com`)",
			"traefik.http.routers.app-1-x.priority=99999",
			"traefik.http.routers.app-1.entrypoints=web",
			"traefik.http.routers.app-1.tls.certresolver=le",
			"traefik.http.routers.app-1.service=app-2",
			"traefik.http.services.app-1.loadbalancer.server.port=80",
			"traefik.http.services.app-1.loadbalancer.server.url=http://169.254.169.254",
			"traefik.http.services.app-1.loadbalancer.servers=x",
			// Middlewares of someone else, or of another provider.
			"traefik.http.routers.app-1.middlewares=app-2-raw-a",
			"traefik.http.routers.app-1.middlewares=app-1-raw-a@file",
			"traefik.http.routers.app-1.middlewares=app-1-raw-a,api@internal",
			"traefik.http.routers.app-1-foo.middlewares=app-1-raw-a",
			"traefik.http.routers.app-1-redirect-https.middlewares=app-1-raw-a",
			"traefik.http.middlewares.app-1-raw-a.basicauth.usersfile=/letsencrypt/acme.json",
			// Middleware types that name another object or an address.
			"traefik.http.middlewares.app-1-raw-x.chain.middlewares=app-2-auth@docker",
			"traefik.http.middlewares.app-1-raw-x.errors.service=app-2@docker",
			"traefik.http.middlewares.app-1-raw-x.errors.status=500-599",
			"traefik.http.middlewares.app-1-raw-x.forwardauth.address=http://podkit-app-2-1:8080",
			"traefik.http.middlewares.app-1-raw-x.forwardauth.tls.ca=/x",
			"traefik.http.middlewares.app-1-raw-x.mirroring.service=app-2",
			"traefik.http.middlewares.app-1-raw-x.plugin.evil.k=v",
			"traefik.http.middlewares.app-1-raw-x.ratelimit.redis.endpoints=redis:6379",
			"traefik.http.middlewares.app-1-raw-x.ipwhitelist.sourcerange=0.0.0.0/0",
			"traefik.http.middlewares.app-1-raw-x=headers",
			"traefik.http.services.app-1.loadbalancer.serverstransport=insecure@file",
			"traefik.tcp.routers.app-1.rule=HostSNI(`*`)",
			"traefik.http.routers.app-1.middlewares=app-1-raw-a\\nx",
		] {
			assert!(ok(bad).is_err(), "{bad}");
		}
	}

	#[test]
	fn a_redirect_needs_both_parts_as_plain_text() {
		let r = |regex: &str, replacement: &str| RegexRedirect {
			regex: regex.into(),
			replacement: replacement.into(),
		};
		assert!(
			check_redirect(&r(
				"^https?://old.example.com/(.*)",
				"https://new.example.com/${1}"
			))
			.is_ok()
		);
		assert!(check_redirect(&r("", "x")).is_err());
		assert!(check_redirect(&r("x", "")).is_err());
		assert!(check_redirect(&r("x", "a\nb")).is_err());
	}

	#[test]
	fn an_expression_outside_what_the_proxy_reads_is_refused() {
		for (expr, ok) in [
			("a{1000}", true),
			("a{1001}", false),
			("a{0,1001}", false),
			("a{1001,}", false),
			("a{1000,}", true),
			("^https?://(www\\.)?old\\.example/(.*)$", true),
			// nested repeats multiply
			("(a{40}){40}", false),
			("(a{31}){31}", true),
			("(a{500}|b{500})", true),
			("a{500}b{500}", true),
			// a brace that is not a repeat, or is escaped or inside a class
			("x{1001", true),
			("x{,5}", true),
			("a\\{1001\\}", true),
			("[{1001}]", true),
			("[]{1001}]", true),
			("[[:alpha:]{1001}]", true),
			// look-around
			("a(?=b)", false),
			("a(?!b)", false),
			("(?<=a)b", false),
			("(?<!a)b", false),
			// groups both engines have
			("(?:a)", true),
			("(?i)a", true),
			("(?P<name>a)", true),
			("a\\(?=b", true),
		] {
			let r = RegexRedirect {
				regex: expr.into(),
				replacement: "https://x.example/".into(),
			};
			assert_eq!(check_redirect(&r).is_ok(), ok, "{expr}");
		}
		let err = re2_subset("a{1001}").unwrap_err();
		assert!(err.contains("at most 1000"), "{err}");
	}
}
