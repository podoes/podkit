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

#[cfg(test)]
mod tests {
	use super::moved;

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
