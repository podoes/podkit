//! Takes the values a job read out of what it logs. Exact matches only: a value that a
//! program prints encoded, cut or reformatted is not recognised.

use std::borrow::Cow;
use std::sync::{Arc, PoisonError, RwLock};

const MASK: &str = "[redacted]";
/// A shorter value (`1`, `yes`) would mask half the log and hide nothing.
const MIN_VALUE: usize = 4;
/// The same for one line of a value of several lines, where short lines (`}`, `---`) are
/// ordinary text.
const MIN_LINE: usize = 8;

/// The values to mask; clones share them.
#[derive(Clone, Default)]
pub struct Redactor(Arc<RwLock<Vec<String>>>);

impl Redactor {
	/// Masks `value` from now on. Logs arrive a line at a time, so a value of several lines
	/// is masked line by line.
	pub fn add(&self, value: &str) {
		let lines: Vec<&str> = value.lines().collect();
		let min = if lines.len() > 1 { MIN_LINE } else { MIN_VALUE };
		let mut needles = self.0.write().unwrap_or_else(PoisonError::into_inner);
		for line in lines {
			let line = line.trim();
			if line.len() >= min && !needles.iter().any(|n| n == line) {
				needles.push(line.to_owned());
			}
		}
		// Longest first: a value that holds another is masked whole.
		needles.sort_by_key(|n| std::cmp::Reverse(n.len()));
	}

	/// The same masking for output that arrives in pieces.
	#[must_use]
	pub fn scrubber(&self) -> outbound::scrub::Scrubber {
		let needles = self.0.read().unwrap_or_else(PoisonError::into_inner);
		outbound::scrub::Scrubber::new(
			needles
				.iter()
				.map(|n| (n.clone().into_bytes(), MASK.as_bytes().to_vec())),
		)
	}

	#[must_use]
	pub fn apply<'a>(&self, text: &'a str) -> Cow<'a, str> {
		let mut out = Cow::Borrowed(text);
		for needle in self.0.read().unwrap_or_else(PoisonError::into_inner).iter() {
			if out.contains(needle.as_str()) {
				out = Cow::Owned(out.replace(needle.as_str(), MASK));
			}
		}
		out
	}
}

#[cfg(test)]
mod tests {
	use super::Redactor;

	#[test]
	fn secret_providers_redact_every_line_of_a_value_and_leave_short_ones() {
		let r = Redactor::default();
		r.add("-----BEGIN KEY-----\n  MIIBVwIBADANBg\n}\n");
		r.add("yes");
		r.add("hunter22");
		assert_eq!(r.apply("key is MIIBVwIBADANBg }"), "key is [redacted] }");
		assert_eq!(r.apply("yes: p=hunter22@db"), "yes: p=[redacted]@db");
	}
}
