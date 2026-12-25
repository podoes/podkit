//! Which host an image reference or a repository address points at, and whether a list allows
//! it. Everything here fails closed: what cannot be read is on no list.

use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr};

use crate::registries::service::{image_host, normalize_url};

/// A registry as one name: no default port, no trailing dot, Docker Hub's aliases as
/// `docker.io`.
fn canonical_registry(host: &str) -> String {
	let host = host.to_ascii_lowercase();
	let (name, port) = match host.rsplit_once(':') {
		Some((name, port)) if !port.contains(']') => (name, Some(port)),
		_ => (host.as_str(), None),
	};
	let name = name.strip_suffix('.').unwrap_or(name);
	let name = match name {
		"index.docker.io" | "registry-1.docker.io" | "registry.hub.docker.com" => "docker.io",
		other => other,
	};
	match port {
		Some(port) if port != "443" => format!("{name}:{port}"),
		_ => name.to_owned(),
	}
}

/// The registry an image is pulled from.
#[must_use]
pub fn registry_of(image: &str) -> String {
	// A first component with an upper case letter is a host, as Docker reads it.
	match image.split_once('/') {
		Some((first, _)) if first.bytes().any(|b| b.is_ascii_uppercase()) => {
			canonical_registry(first)
		}
		_ => canonical_registry(&image_host(image)),
	}
}

/// Whether `entries` (registry hosts) allow `image`. Hosts are compared whole.
pub(super) fn registry_allowed(entries: &[String], image: &str) -> bool {
	// A transport such as `docker://` or `oci-archive:` is not a registry reference.
	if image.contains("://") || image.chars().any(char::is_whitespace) {
		return false;
	}
	let host = registry_of(image);
	entries.iter().any(|e| canonical_registry(e) == host)
}

/// A registry entry as stored.
pub(super) fn registry_entry(raw: &str) -> Option<String> {
	Some(canonical_registry(&normalize_url(raw).ok()?))
}

/// Where a repository address points.
#[derive(Debug, PartialEq, Eq)]
pub struct GitHost {
	pub host: String,
	/// The port written in the address.
	pub port: Option<u16>,
	/// The port the address's scheme uses when none is written.
	default_port: u16,
}

impl fmt::Display for GitHost {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(&self.host)?;
		match self.port {
			Some(port) if port != self.default_port => write!(f, ":{port}"),
			_ => Ok(()),
		}
	}
}

fn canonical_host(host: &str) -> Option<String> {
	if let Some(inner) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
		return inner.parse::<Ipv6Addr>().ok().map(|ip| format!("[{ip}]"));
	}
	let host = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
	if let Ok(ip) = host.parse::<Ipv4Addr>() {
		return Some(ip.to_string());
	}
	(!host.is_empty()
		&& host
			.chars()
			.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')))
	.then_some(host)
}

/// `host`, `host:port` or `[v6]:port`.
fn split_port(authority: &str) -> Option<(String, Option<u16>)> {
	let (host, port) = match authority.rsplit_once(':') {
		Some((host, port)) if !port.contains(']') => (host, Some(port)),
		_ => (authority, None),
	};
	let port = match port {
		Some("") | None => None,
		Some(p) => Some(p.parse::<u16>().ok()?),
	};
	Some((canonical_host(host)?, port))
}

/// The host of a repository address: a URL, or git's `[user@]host:path`. `None` for anything
/// else.
#[must_use]
pub fn git_host(url: &str) -> Option<GitHost> {
	let url = url.trim();
	// git and browsers disagree on what a backslash, a space or `::` mean in an address.
	if url.contains(['\\', ' ', '\t', '\n', '\r']) || url.contains("::") && !url.contains('[') {
		return None;
	}
	let (authority, default_port) = if let Some((scheme, rest)) = url.split_once("://") {
		let default_port = match scheme.to_ascii_lowercase().as_str() {
			"https" => 443,
			"http" => 80,
			"ssh" | "git+ssh" | "ssh+git" => 22,
			"git" => 9418,
			_ => return None,
		};
		let authority = rest.split(['/', '?', '#']).next()?;
		(
			authority.rsplit_once('@').map_or(authority, |(_, h)| h),
			default_port,
		)
	} else {
		// scp-like: the colon comes before any slash.
		let start = url.find('@').map_or(0, |at| at + 1);
		if url[..start].contains([':', '/']) {
			return None;
		}
		let rest = &url[start..];
		let end = if rest.starts_with('[') {
			rest.find("]:")? + 1
		} else {
			rest.find(':')?
		};
		let host = &rest[..end];
		if host.contains(['/', '@']) {
			return None;
		}
		let host = canonical_host(host)?;
		return Some(GitHost {
			host,
			port: None,
			default_port: 22,
		});
	};
	let (host, port) = split_port(authority)?;
	Some(GitHost {
		host,
		port,
		default_port,
	})
}

/// Whether `entries` (`host` or `host:port`) allow the repository at `url`. An entry without a
/// port allows only the scheme's own port.
pub(super) fn git_allowed(entries: &[String], url: &str) -> bool {
	let Some(at) = git_host(url) else {
		return false;
	};
	entries.iter().any(|entry| {
		split_port(entry).is_some_and(|(host, port)| {
			host == at.host && port.unwrap_or(at.default_port) == at.port.unwrap_or(at.default_port)
		})
	})
}

/// A git host entry as stored.
pub(super) fn git_entry(raw: &str) -> Option<String> {
	let raw = raw.trim().trim_end_matches('/');
	if raw.contains("://") {
		let host = git_host(raw)?;
		return Some(host.to_string());
	}
	if raw.contains(['/', '@']) {
		return None;
	}
	let (host, port) = split_port(raw)?;
	Some(match port {
		Some(port) => format!("{host}:{port}"),
		None => host,
	})
}
