//! Masks known values in a stream that arrives in pieces.

/// Replaces each needle wherever it is, also where it spans two pieces. It holds back only the
/// end of a piece that could be the start of a needle, so a stream that has nothing to hide is
/// not delayed.
#[derive(Default)]
pub struct Scrubber {
	needles: Vec<(Vec<u8>, Vec<u8>)>,
	held: Vec<u8>,
}

// The needles are secrets.
impl std::fmt::Debug for Scrubber {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Scrubber").finish_non_exhaustive()
	}
}

impl Scrubber {
	/// Each pair is a value and what takes its place; an empty value is ignored.
	#[must_use]
	pub fn new(pairs: impl IntoIterator<Item = (Vec<u8>, Vec<u8>)>) -> Self {
		let mut needles: Vec<_> = pairs.into_iter().filter(|(n, _)| !n.is_empty()).collect();
		// The longest first, so a value inside another does not leave the rest of it behind.
		needles.sort_by_key(|(n, _)| std::cmp::Reverse(n.len()));
		Self {
			needles,
			held: Vec::new(),
		}
	}

	/// Takes the next piece and returns what is safe to pass on.
	#[must_use]
	pub fn push(&mut self, piece: &[u8]) -> Vec<u8> {
		if self.needles.is_empty() {
			return piece.to_vec();
		}
		self.held.extend_from_slice(piece);
		self.mask(false)
	}

	/// What was held back, once the stream has ended.
	#[must_use]
	pub fn finish(&mut self) -> Vec<u8> {
		self.mask(true)
	}

	fn mask(&mut self, ended: bool) -> Vec<u8> {
		let mut out = Vec::with_capacity(self.held.len());
		let mut at = 0;
		while at < self.held.len() {
			let rest = &self.held[at..];
			if let Some((needle, with)) = self.needles.iter().find(|(n, _)| rest.starts_with(n)) {
				out.extend_from_slice(with);
				at += needle.len();
			} else if !ended && self.needles.iter().any(|(n, _)| n.starts_with(rest)) {
				break;
			} else {
				out.push(self.held[at]);
				at += 1;
			}
		}
		self.held.drain(..at);
		out
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn through(pieces: &[&str]) -> String {
		let mut s = Scrubber::new([(b"sk-secret".to_vec(), b"***".to_vec())]);
		let mut out: Vec<u8> = Vec::new();
		for piece in pieces {
			out.extend(s.push(piece.as_bytes()));
		}
		out.extend(s.finish());
		String::from_utf8(out).unwrap()
	}

	#[test]
	fn a_value_is_masked_however_it_is_split() {
		assert_eq!(through(&["a sk-secret b"]), "a *** b");
		assert_eq!(through(&["a sk-", "sec", "ret b"]), "a *** b");
		assert_eq!(through(&["sk-secretsk-secret"]), "******");
		assert_eq!(through(&["sk-sk-secret"]), "sk-***");
		assert_eq!(through(&["ends sk-sec"]), "ends sk-sec");
		let text = "x sk-secret y";
		for at in 0..text.len() {
			assert_eq!(through(&[&text[..at], &text[at..]]), "x *** y", "{at}");
		}
	}

	#[test]
	fn text_that_cannot_be_a_value_is_passed_on_at_once() {
		let mut s = Scrubber::new([(b"sk-secret".to_vec(), b"***".to_vec())]);
		assert_eq!(s.push(b"data: 1\n\n"), b"data: 1\n\n");
	}
}
