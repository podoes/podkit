/// Percent-encodes a query value or a path segment: everything but unreserved characters.
pub(crate) fn urlencode(value: &str) -> String {
	use std::fmt::Write;
	value.bytes().fold(String::new(), |mut out, b| {
		if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
			out.push(char::from(b));
		} else {
			let _ = write!(out, "%{b:02X}");
		}
		out
	})
}
