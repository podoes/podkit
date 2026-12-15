//! The rule for write-only secrets: a secret that is stored and never shown again (a token, a
//! password, an authorization header) is only ever sent to the destination it was saved with.
//!
//! Changing that destination (a URL, a server, an API base, a host) must not carry the stored
//! secret to the new one, or whoever may edit the destination but not read the secret could
//! read it by pointing it at their own server. So a save that moves the destination keeps the
//! stored secret only when the same request gives the secret again; otherwise the stored one is
//! dropped. Every place that keeps "blank means keep" asks [`moved`] first.

/// Whether `after` is not the destination `before` was. Compared as text, ignoring spaces
/// around it and a trailing `/`: any other difference counts, so a rewritten address cannot
/// slip through as "the same". Nothing and an empty text are the same destination.
#[must_use]
pub fn moved(before: Option<&str>, after: Option<&str>) -> bool {
	fn norm(destination: Option<&str>) -> &str {
		destination.unwrap_or_default().trim().trim_end_matches('/')
	}
	norm(before) != norm(after)
}

/// The part of a URL a request goes to: scheme, host and port, no path. The destination of a
/// repository's token is the server, not the repository. Text that is not a URL is its own
/// destination, so it is compared as written.
#[must_use]
pub fn origin(url: &str) -> String {
	url::Url::parse(url.trim()).map_or_else(
		|_| url.trim().to_owned(),
		|u| {
			format!(
				"{}://{}:{}",
				u.scheme(),
				u.host_str().unwrap_or_default(),
				u.port_or_known_default().unwrap_or_default()
			)
		},
	)
}

#[cfg(test)]
mod tests {
	use super::{moved, origin};

	#[test]
	fn a_repository_is_its_server() {
		assert_eq!(
			origin("https://git.example.com/team/app.git"),
			"https://git.example.com:443"
		);
		assert_eq!(
			origin("https://git.example.com/other.git"),
			origin("https://git.example.com/team/app.git")
		);
		assert_ne!(
			origin("https://git.example.com:8443/a.git"),
			origin("https://git.example.com/a.git")
		);
	}

	#[test]
	fn only_a_different_address_is_a_move() {
		assert!(!moved(
			Some("https://loki.example/"),
			Some(" https://loki.example ")
		));
		assert!(!moved(None, Some("")));
		assert!(moved(
			Some("https://loki.example"),
			Some("https://attacker.example")
		));
		assert!(moved(
			Some("https://loki.example"),
			Some("https://loki.example/x")
		));
		assert!(moved(None, Some("https://loki.example")));
		assert!(moved(Some("https://loki.example"), None));
	}
}
