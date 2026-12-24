//! The server name of a TLS `ClientHello`, read before a tunnel carries a byte.

/// A hello never needs more.
pub const MAX: usize = 32 << 10;
const HANDSHAKE_RECORD: u8 = 22;
const CLIENT_HELLO: u8 = 1;
const SERVER_NAME: u16 = 0;
/// With it the name a server acts on is encrypted and may differ from the one in the clear.
const ENCRYPTED_CLIENT_HELLO: u16 = 0xfe0d;

/// What the bytes read so far say.
#[derive(Debug, PartialEq, Eq)]
pub enum Hello {
	/// Read on.
	More,
	/// The name the client asks the server for.
	Name(String),
	/// Why the tunnel is refused.
	Refused(&'static str),
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
	fn take(&mut self, n: usize) -> Option<&'a [u8]> {
		let (head, rest) = self.0.split_at_checked(n)?;
		self.0 = rest;
		Some(head)
	}

	fn number(&mut self, width: usize) -> Option<usize> {
		Some(
			self.take(width)?
				.iter()
				.fold(0, |n, b| n << 8 | usize::from(*b)),
		)
	}

	/// A field preceded by its length in `width` bytes.
	fn field(&mut self, width: usize) -> Option<&'a [u8]> {
		let n = self.number(width)?;
		self.take(n)
	}
}

/// The extensions of a whole `ClientHello` message body.
fn name_of(body: &[u8]) -> Option<Hello> {
	let mut r = Reader(body);
	r.take(2 + 32)?;
	r.field(1)?;
	r.field(2)?;
	r.field(1)?;
	let mut extensions = Reader(r.field(2)?);
	if !r.0.is_empty() {
		return None;
	}
	let mut seen = Vec::new();
	let mut name = None;
	while !extensions.0.is_empty() {
		let kind = u16::try_from(extensions.number(2)?).ok()?;
		let content = extensions.field(2)?;
		// A server may act on either of two.
		if seen.contains(&kind) {
			return Some(Hello::Refused("the TLS hello repeats an extension"));
		}
		seen.push(kind);
		if kind == ENCRYPTED_CLIENT_HELLO {
			return Some(Hello::Refused(
				"encrypted client hello hides the server name",
			));
		}
		if kind == SERVER_NAME {
			let mut list = Reader(Reader(content).field(2)?);
			let host_name = list.number(1)? == 0;
			let bytes = list.field(2)?;
			if !host_name || !list.0.is_empty() {
				return Some(Hello::Refused("the TLS hello names no one host"));
			}
			name = Some(String::from_utf8(bytes.to_vec()).ok()?);
		}
	}
	Some(name.map_or(
		Hello::Refused("the TLS hello has no server name"),
		Hello::Name,
	))
}

/// Reads the server name out of the first bytes a client sent, which may be part of a hello or
/// more than one.
#[must_use]
pub fn server_name(bytes: &[u8]) -> Hello {
	let mut records = Reader(bytes);
	let mut message = Vec::new();
	loop {
		if let Some(first) = records.0.first()
			&& *first != HANDSHAKE_RECORD
		{
			return Hello::Refused("the tunnel does not start with a TLS hello");
		}
		let Some(payload) = records.take(1 + 2).and_then(|_| records.field(2)) else {
			return Hello::More;
		};
		message.extend_from_slice(payload);
		let mut handshake = Reader(&message);
		match handshake.take(1) {
			Some([CLIENT_HELLO]) => {}
			Some(_) => return Hello::Refused("the tunnel does not start with a TLS hello"),
			None => continue,
		}
		if let Some(body) = handshake.field(3) {
			return name_of(body).unwrap_or(Hello::Refused("the TLS hello is malformed"));
		}
		if message.len() > MAX {
			return Hello::Refused("the TLS hello is too large");
		}
	}
}

#[cfg(test)]
pub(super) mod tests {
	use super::*;

	/// A hello with the given extensions, in records of at most `record` bytes.
	pub(crate) fn hello(extensions: &[(u16, Vec<u8>)], record: usize) -> Vec<u8> {
		let mut ext = Vec::new();
		for (kind, content) in extensions {
			ext.extend(kind.to_be_bytes());
			ext.extend(u16::try_from(content.len()).unwrap().to_be_bytes());
			ext.extend(content);
		}
		let mut body = vec![3, 3];
		body.extend([0_u8; 32]);
		body.extend([0, 0, 2, 0x13, 0x01, 1, 0]);
		body.extend(u16::try_from(ext.len()).unwrap().to_be_bytes());
		body.extend(ext);
		let mut message = vec![CLIENT_HELLO];
		message.extend(&u32::try_from(body.len()).unwrap().to_be_bytes()[1..]);
		message.extend(body);
		message
			.chunks(record)
			.flat_map(|chunk| {
				let mut r = vec![HANDSHAKE_RECORD, 3, 1];
				r.extend(u16::try_from(chunk.len()).unwrap().to_be_bytes());
				r.extend(chunk);
				r
			})
			.collect()
	}

	pub(crate) fn sni(name: &str) -> (u16, Vec<u8>) {
		let mut list = vec![0];
		list.extend(u16::try_from(name.len()).unwrap().to_be_bytes());
		list.extend(name.as_bytes());
		let mut content = u16::try_from(list.len()).unwrap().to_be_bytes().to_vec();
		content.extend(list);
		(SERVER_NAME, content)
	}

	#[test]
	fn the_name_is_read_from_a_hello_however_it_is_cut() {
		for record in [16_384, 7, 1] {
			let bytes = hello(&[sni("api.example.com")], record);
			assert_eq!(server_name(&bytes), Hello::Name("api.example.com".into()));
			for at in 0..bytes.len() {
				assert_eq!(server_name(&bytes[..at]), Hello::More, "{record} {at}");
			}
		}
	}

	#[test]
	fn anything_that_could_name_another_host_is_refused() {
		let refused = |bytes: &[u8]| matches!(server_name(bytes), Hello::Refused(_));
		assert!(refused(b"SSH-2.0-OpenSSH\r\n"));
		assert!(refused(b"GET / HTTP/1.1\r\n\r\n"));
		assert!(refused(&hello(&[], 100)));
		assert!(refused(&hello(&[sni("a.example"), sni("b.example")], 100)));
		assert!(refused(&hello(
			&[sni("a.example"), (ENCRYPTED_CLIENT_HELLO, vec![0; 8])],
			100
		)));
		assert!(refused(
			&[22, 3, 1, 0, 4, 1, 0xff, 0xff, 0xff].repeat(10_000)
		));
	}
}
