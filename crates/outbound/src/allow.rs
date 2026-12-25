//! A sandbox's allow list: which host names, and on which ports.
//!
//! An entry is `host` or `*.host`, each with an optional `:port`. A plain entry matches that name
//! only. `*.example.com` matches every name below `example.com` at any depth and not
//! `example.com` itself. Without a port an entry means 443 and 80. Names are compared as ASCII
//! (IDNA), lower case, without a trailing dot. IP addresses, in any notation, are never names.

use url::Host;

/// The ports an entry without one stands for.
pub const DEFAULT_PORTS: [u16; 2] = [443, 80];
/// Most entries a list holds.
pub const MAX_RULES: usize = 100;

/// `raw` as the name it means, or `None` when it is not a plain host name.
#[must_use]
pub fn host(raw: &str) -> Option<String> {
	// `url` percent-decodes, and reads `user@host` and `host/path` as a URL would.
	if raw.is_empty()
		|| raw.len() > 1024
		|| raw.contains(['@', '%', '/', '\\', '?', '#', ':', '[', ']', '*'])
		|| raw.chars().any(|c| c.is_whitespace() || c.is_control())
	{
		return None;
	}
	let Ok(Host::Domain(name)) = Host::parse(raw) else {
		return None;
	};
	let name = name.strip_suffix('.').unwrap_or(&name);
	let label = |l: &str| {
		!l.is_empty()
			&& l.len() <= 63
			&& l.bytes()
				.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
	};
	(name.len() <= 253 && name.split('.').all(label)).then(|| name.to_owned())
}

/// Digits only, 1 to 65535: `u16::from_str` alone would take `+443`.
fn port(raw: &str) -> Option<u16> {
	raw.bytes()
		.all(|b| b.is_ascii_digit())
		.then(|| raw.parse().ok())
		.flatten()
		.filter(|p| *p > 0)
}

/// The host and port of a `host:port` authority, as a `CONNECT` names them.
#[must_use]
pub fn authority(raw: &str) -> Option<(String, u16)> {
	let (name, number) = raw.rsplit_once(':')?;
	Some((host(name)?, port(number)?))
}

/// One entry of an allow list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
	/// The name, or the name everything must be below.
	pub host: String,
	/// Whether it was written `*.host`.
	pub below: bool,
	/// The one port it allows; [`DEFAULT_PORTS`] when `None`.
	pub port: Option<u16>,
}

impl Rule {
	/// Reads an entry.
	///
	/// # Errors
	/// A sentence saying what an entry looks like.
	pub fn parse(raw: &str) -> Result<Self, String> {
		let wrong = || {
			format!(
				"{:?} is not an allowed host: write a name such as api.example.com or *.example.com, optionally with :port",
				raw.chars().take(100).collect::<String>()
			)
		};
		let text = raw.trim();
		let (name, number) = match text.rsplit_once(':') {
			Some((name, number)) => (name, Some(port(number).ok_or_else(wrong)?)),
			None => (text, None),
		};
		let (name, below) = match name.strip_prefix("*.") {
			Some(rest) => (rest, true),
			None => (name, false),
		};
		let name = host(name).ok_or_else(wrong)?;
		// `*.com` would be most of the internet.
		if below && !name.contains('.') {
			return Err(wrong());
		}
		Ok(Self {
			host: name,
			below,
			port: number,
		})
	}

	/// Whether the entry allows `name` (as [`host`] returns it) on `port`.
	#[must_use]
	pub fn allows(&self, name: &str, port: u16) -> bool {
		let port_fits = self
			.port
			.map_or_else(|| DEFAULT_PORTS.contains(&port), |p| p == port);
		let name_fits = if self.below {
			name.strip_suffix(self.host.as_str())
				.is_some_and(|head| head.ends_with('.'))
		} else {
			name == self.host
		};
		port_fits && name_fits
	}
}

impl std::fmt::Display for Rule {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		if self.below {
			f.write_str("*.")?;
		}
		f.write_str(&self.host)?;
		match self.port {
			Some(port) => write!(f, ":{port}"),
			None => Ok(()),
		}
	}
}

/// Reads a whole list, without repeats, in the written form of [`Rule`].
///
/// # Errors
/// An entry is wrong, or there are more than [`MAX_RULES`].
pub fn normalize(entries: &[String]) -> Result<Vec<String>, String> {
	if entries.len() > MAX_RULES {
		return Err(format!("an allow list has at most {MAX_RULES} entries"));
	}
	let mut out: Vec<String> = Vec::with_capacity(entries.len());
	for entry in entries {
		let rule = Rule::parse(entry)?.to_string();
		if !out.contains(&rule) {
			out.push(rule);
		}
	}
	Ok(out)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_name_is_read_one_way_whatever_the_spelling() {
		assert_eq!(host("API.Example.COM."), Some("api.example.com".to_owned()));
		assert_eq!(
			host("bücher.example"),
			Some("xn--bcher-kva.example".to_owned())
		);
		// Full-width letters are the same name after IDNA mapping.
		assert_eq!(host("ｅxample.com"), Some("example.com".to_owned()));
		for refused in [
			"127.0.0.1",
			"2130706433",
			"0x7f.0.0.1",
			"0177.0.0.1",
			"127.1",
			"1.2.3.4.",
			"[::1]",
			"::1",
			"user@example.com",
			"exa%6dple.com",
			"example.com/x",
			"example..com",
			"example.com..",
			" example.com",
			"ex ample.com",
			"",
		] {
			assert_eq!(host(refused), None, "{refused:?}");
		}
		assert_eq!(
			authority("Example.com:443"),
			Some(("example.com".to_owned(), 443))
		);
		for refused in [
			"example.com",
			"example.com:0",
			"example.com:+443",
			"a@example.com:443",
			"[::1]:443",
			"1.1.1.1:443",
			"example.com:65536",
		] {
			assert_eq!(authority(refused), None, "{refused:?}");
		}
	}

	#[test]
	fn entries_match_exactly_or_below() {
		let exact = Rule::parse("example.com").unwrap();
		assert!(exact.allows("example.com", 443) && exact.allows("example.com", 80));
		assert!(!exact.allows("example.com", 22));
		assert!(!exact.allows("api.example.com", 443));
		assert!(!exact.allows("notexample.com", 443));

		let below = Rule::parse("*.Example.com").unwrap();
		assert!(below.allows("api.example.com", 443));
		assert!(below.allows("a.b.example.com", 80));
		assert!(!below.allows("example.com", 443));
		assert!(!below.allows("badexample.com", 443));
		assert!(!below.allows("example.com.evil.net", 443));

		let port = Rule::parse("db.example.com:5432").unwrap();
		assert!(port.allows("db.example.com", 5432));
		assert!(!port.allows("db.example.com", 443));
		assert_eq!(port.to_string(), "db.example.com:5432");

		for refused in [
			"*",
			"*.com",
			"a.*.com",
			"*example.com",
			"10.0.0.1",
			"example.com:x",
		] {
			assert!(Rule::parse(refused).is_err(), "{refused}");
		}
		assert_eq!(
			normalize(&["A.example.com.".to_owned(), "a.example.com".to_owned()]),
			Ok(vec!["a.example.com".to_owned()])
		);
	}
}
