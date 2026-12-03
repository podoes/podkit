//! The little of DNS a provider test needs: a TSIG-signed UPDATE (RFC 2136, RFC 8945), a plain
//! query, and a reader for the answers, over TCP. Written here because a DNS client crate
//! costs more of the agent's binary than these few hundred lines.
//!
//! Every length and offset read from the wire is checked; an answer that does not parse is an
//! error, never a panic.

use hmac::{Hmac, KeyInit, Mac};
use sha2::{Sha256, Sha384, Sha512};

pub const TYPE_A: u16 = 1;
pub const TYPE_NS: u16 = 2;
pub const TYPE_SOA: u16 = 6;
pub const TYPE_TXT: u16 = 16;
pub const TYPE_AAAA: u16 = 28;
const TYPE_TSIG: u16 = 250;
const CLASS_IN: u16 = 1;
const CLASS_NONE: u16 = 254;
const CLASS_ANY: u16 = 255;
const OPCODE_UPDATE: u16 = 5 << 11;
/// Seconds the server may be off by when it checks the signature time.
const FUDGE: u16 = 300;
/// The TTL of the test record.
const TTL: u32 = 60;

pub const RCODE_NOERROR: u8 = 0;
pub const RCODE_FORMERR: u8 = 1;
pub const RCODE_SERVFAIL: u8 = 2;
pub const RCODE_NXDOMAIN: u8 = 3;
pub const RCODE_NOTIMP: u8 = 4;
pub const RCODE_REFUSED: u8 = 5;
pub const RCODE_NOTAUTH: u8 = 9;
pub const RCODE_NOTZONE: u8 = 10;
/// TSIG errors (RFC 8945 §5.3), carried in the TSIG record.
pub const TSIG_BADSIG: u16 = 16;
pub const TSIG_BADKEY: u16 = 17;
pub const TSIG_BADTIME: u16 = 18;

/// The HMAC of a TSIG key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Algorithm {
	Sha256,
	Sha384,
	Sha512,
}

impl Algorithm {
	/// # Errors
	/// An algorithm podkit does not offer.
	pub fn parse(name: &str) -> Result<Self, String> {
		match name.trim_end_matches('.').to_ascii_lowercase().as_str() {
			"hmac-sha256" => Ok(Self::Sha256),
			"hmac-sha384" => Ok(Self::Sha384),
			"hmac-sha512" => Ok(Self::Sha512),
			other => Err(format!("the algorithm {other} is not supported")),
		}
	}

	fn wire_name(self) -> &'static str {
		match self {
			Self::Sha256 => "hmac-sha256",
			Self::Sha384 => "hmac-sha384",
			Self::Sha512 => "hmac-sha512",
		}
	}

	fn mac(self, key: &[u8], data: &[u8]) -> Result<Vec<u8>, String> {
		fn run<M: Mac + KeyInit>(key: &[u8], data: &[u8]) -> Result<Vec<u8>, String> {
			let mut mac = <M as KeyInit>::new_from_slice(key)
				.map_err(|_| "the TSIG key cannot be used".to_owned())?;
			mac.update(data);
			Ok(mac.finalize().into_bytes().to_vec())
		}
		match self {
			Self::Sha256 => run::<Hmac<Sha256>>(key, data),
			Self::Sha384 => run::<Hmac<Sha384>>(key, data),
			Self::Sha512 => run::<Hmac<Sha512>>(key, data),
		}
	}

	fn verify(self, key: &[u8], data: &[u8], tag: &[u8]) -> bool {
		fn run<M: Mac + KeyInit>(key: &[u8], data: &[u8], tag: &[u8]) -> bool {
			<M as KeyInit>::new_from_slice(key).is_ok_and(|mut mac| {
				mac.update(data);
				mac.verify_slice(tag).is_ok()
			})
		}
		match self {
			Self::Sha256 => run::<Hmac<Sha256>>(key, data, tag),
			Self::Sha384 => run::<Hmac<Sha384>>(key, data, tag),
			Self::Sha512 => run::<Hmac<Sha512>>(key, data, tag),
		}
	}
}

/// A TSIG key: its name, algorithm and secret.
pub struct Key {
	pub name: String,
	pub algorithm: Algorithm,
	pub secret: Vec<u8>,
}

/// `name` as wire labels, lower-cased (the canonical form TSIG signs).
///
/// # Errors
/// An empty label, a label over 63 bytes or a name over 255.
pub fn encode_name(name: &str) -> Result<Vec<u8>, String> {
	let mut out = Vec::new();
	let trimmed = name.trim_end_matches('.');
	if !trimmed.is_empty() {
		for label in trimmed.split('.') {
			let bytes = label.to_ascii_lowercase().into_bytes();
			if bytes.is_empty() || bytes.len() > 63 {
				return Err(format!("{name} is not a DNS name"));
			}
			out.push(u8::try_from(bytes.len()).map_err(|_| "label too long".to_owned())?);
			out.extend(bytes);
		}
	}
	out.push(0);
	if out.len() > 255 {
		return Err(format!("{name} is too long for a DNS name"));
	}
	Ok(out)
}

fn put_u16(out: &mut Vec<u8>, v: u16) {
	out.extend_from_slice(&v.to_be_bytes());
}

fn put_u48(out: &mut Vec<u8>, v: u64) {
	out.extend_from_slice(&v.to_be_bytes()[2..]);
}

fn header(id: u16, flags: u16, counts: [u16; 4]) -> Vec<u8> {
	let mut out = Vec::with_capacity(64);
	put_u16(&mut out, id);
	put_u16(&mut out, flags);
	for count in counts {
		put_u16(&mut out, count);
	}
	out
}

/// A query for `name`. Recursion off asks an authoritative server what it holds; on, a resolver.
///
/// # Errors
/// `name` is not a DNS name.
pub fn query(id: u16, name: &str, qtype: u16, recursion: bool) -> Result<Vec<u8>, String> {
	let mut out = header(id, if recursion { 0x0100 } else { 0 }, [1, 0, 0, 0]);
	out.extend(encode_name(name)?);
	put_u16(&mut out, qtype);
	put_u16(&mut out, CLASS_IN);
	Ok(out)
}

/// The variables that follow the message in a TSIG digest (RFC 8945 §4.3.3).
fn variables(
	key_name: &[u8],
	algorithm: &[u8],
	time: u64,
	fudge: u16,
	error: u16,
	other: &[u8],
) -> Vec<u8> {
	let mut out = key_name.to_vec();
	put_u16(&mut out, CLASS_ANY);
	out.extend_from_slice(&0u32.to_be_bytes());
	out.extend_from_slice(algorithm);
	put_u48(&mut out, time);
	put_u16(&mut out, fudge);
	put_u16(&mut out, error);
	put_u16(&mut out, u16::try_from(other.len()).unwrap_or(0));
	out.extend_from_slice(other);
	out
}

/// A signed update that adds (`add`) or removes exactly the TXT `value` at `name` in `zone`.
/// Returns the message and its MAC, which the answer's signature covers.
///
/// # Errors
/// A name that is not a DNS name, a value over 255 bytes.
pub fn update(
	id: u16,
	zone: &str,
	name: &str,
	value: &str,
	add: bool,
	key: &Key,
	now: u64,
) -> Result<(Vec<u8>, Vec<u8>), String> {
	if value.len() > 255 {
		return Err("the value is longer than a TXT string".to_owned());
	}
	let mut out = header(id, OPCODE_UPDATE, [1, 0, 1, 0]);
	out.extend(encode_name(zone)?);
	put_u16(&mut out, TYPE_SOA);
	put_u16(&mut out, CLASS_IN);
	out.extend(encode_name(name)?);
	put_u16(&mut out, TYPE_TXT);
	let (class, ttl) = if add {
		(CLASS_IN, TTL)
	} else {
		(CLASS_NONE, 0)
	};
	put_u16(&mut out, class);
	out.extend_from_slice(&ttl.to_be_bytes());
	put_u16(
		&mut out,
		u16::try_from(value.len() + 1).map_err(|_| "value too long".to_owned())?,
	);
	out.push(u8::try_from(value.len()).map_err(|_| "value too long".to_owned())?);
	out.extend_from_slice(value.as_bytes());

	let key_name = encode_name(&key.name)?;
	let algorithm = encode_name(key.algorithm.wire_name())?;
	let mut signed = out.clone();
	signed.extend(variables(&key_name, &algorithm, now, FUDGE, 0, &[]));
	let mac = key.algorithm.mac(&key.secret, &signed)?;

	out.extend_from_slice(&key_name);
	put_u16(&mut out, TYPE_TSIG);
	put_u16(&mut out, CLASS_ANY);
	out.extend_from_slice(&0u32.to_be_bytes());
	let mut rdata = algorithm;
	put_u48(&mut rdata, now);
	put_u16(&mut rdata, FUDGE);
	put_u16(
		&mut rdata,
		u16::try_from(mac.len()).map_err(|_| "mac too long".to_owned())?,
	);
	rdata.extend_from_slice(&mac);
	put_u16(&mut rdata, id);
	put_u16(&mut rdata, 0);
	put_u16(&mut rdata, 0);
	put_u16(
		&mut out,
		u16::try_from(rdata.len()).map_err(|_| "tsig too long".to_owned())?,
	);
	out.extend(rdata);
	// ARCOUNT counts the TSIG record.
	out[10..12].copy_from_slice(&1u16.to_be_bytes());
	Ok((out, mac))
}

/// A resource record of an answer. `rdata` is the raw bytes, except that a name inside it is not
/// resolved: only the owner and the TXT strings are read.
#[derive(Debug, Clone)]
pub struct Record {
	pub owner: String,
	pub rtype: u16,
	pub rdata: Vec<u8>,
	/// The name an NS record points to, or an SOA's primary server, resolved.
	pub target: Option<String>,
}

impl Record {
	/// The address of an A or AAAA record.
	#[must_use]
	pub fn address(&self) -> Option<std::net::IpAddr> {
		match (self.rtype, self.rdata.len()) {
			(TYPE_A, 4) => <[u8; 4]>::try_from(self.rdata.as_slice())
				.ok()
				.map(Into::into),
			(TYPE_AAAA, 16) => <[u8; 16]>::try_from(self.rdata.as_slice())
				.ok()
				.map(Into::into),
			_ => None,
		}
	}

	/// The strings of a TXT record, joined.
	#[must_use]
	pub fn txt(&self) -> Option<String> {
		if self.rtype != TYPE_TXT {
			return None;
		}
		let mut out = Vec::new();
		let mut rest = self.rdata.as_slice();
		while let Some((&len, tail)) = rest.split_first() {
			let (text, tail) = tail.split_at_checked(usize::from(len))?;
			out.extend_from_slice(text);
			rest = tail;
		}
		Some(String::from_utf8_lossy(&out).into_owned())
	}
}

/// The TSIG record of an answer.
#[derive(Debug, Clone)]
pub struct TsigRecord {
	/// Where the record starts in the message: the signed part ends there.
	start: usize,
	owner: Vec<u8>,
	algorithm: Vec<u8>,
	time: u64,
	fudge: u16,
	mac: Vec<u8>,
	original_id: u16,
	pub error: u16,
	other: Vec<u8>,
}

/// An answer, read.
#[derive(Debug, Clone)]
pub struct Answer {
	pub id: u16,
	pub rcode: u8,
	pub answers: Vec<Record>,
	pub authority: Vec<Record>,
	pub additional: Vec<Record>,
	pub tsig: Option<TsigRecord>,
}

struct Reader<'a> {
	msg: &'a [u8],
	at: usize,
}

impl Reader<'_> {
	fn take(&mut self, n: usize) -> Result<&[u8], String> {
		let end = self.at.checked_add(n).filter(|&e| e <= self.msg.len());
		let end = end.ok_or_else(|| "the answer is cut short".to_owned())?;
		let out = &self.msg[self.at..end];
		self.at = end;
		Ok(out)
	}

	fn u16(&mut self) -> Result<u16, String> {
		let b = self.take(2)?;
		Ok(u16::from_be_bytes([b[0], b[1]]))
	}

	fn u32(&mut self) -> Result<u32, String> {
		let b = self.take(4)?;
		Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
	}

	/// A name, following compression pointers; as text, and as the lower-cased wire form.
	fn name(&mut self) -> Result<(String, Vec<u8>), String> {
		let (text, wire, next) = name_at(self.msg, self.at)?;
		self.at = next;
		Ok((text, wire))
	}
}

/// The name at `at`, and where the bytes after it start.
fn name_at(msg: &[u8], at: usize) -> Result<(String, Vec<u8>, usize), String> {
	let (mut pos, mut next, mut jumps) = (at, None, 0);
	let (mut text, mut wire) = (String::new(), Vec::new());
	loop {
		let len = *msg.get(pos).ok_or("the answer is cut short")?;
		match len {
			0 => {
				wire.push(0);
				next.get_or_insert(pos + 1);
				break;
			}
			l if l & 0xC0 == 0xC0 => {
				let low = *msg.get(pos + 1).ok_or("the answer is cut short")?;
				next.get_or_insert(pos + 2);
				jumps += 1;
				if jumps > 16 {
					return Err("the answer has a name that loops".to_owned());
				}
				pos = usize::from(l & 0x3F) << 8 | usize::from(low);
			}
			l if l & 0xC0 != 0 => {
				return Err("the answer has a name of a kind not supported".to_owned());
			}
			l => {
				let l = usize::from(l);
				let label = msg
					.get(pos + 1..pos + 1 + l)
					.ok_or("the answer is cut short")?;
				text.push_str(&String::from_utf8_lossy(label).to_ascii_lowercase());
				text.push('.');
				wire.push(u8::try_from(l).unwrap_or(0));
				wire.extend(label.to_ascii_lowercase());
				pos += 1 + l;
			}
		}
	}
	if text.is_empty() {
		text.push('.');
	}
	Ok((text, wire, next.unwrap_or(pos)))
}

/// Reads an answer.
///
/// # Errors
/// A message that is cut short or malformed.
pub fn parse(msg: &[u8]) -> Result<Answer, String> {
	let mut r = Reader { msg, at: 0 };
	let id = r.u16()?;
	let flags = r.u16()?;
	let (qd, an, ns, ar) = (r.u16()?, r.u16()?, r.u16()?, r.u16()?);
	for _ in 0..qd {
		r.name()?;
		r.take(4)?;
	}
	let mut answers = Vec::new();
	let mut authority = Vec::new();
	let mut additional = Vec::new();
	let mut tsig = None;
	for index in 0..u32::from(an) + u32::from(ns) + u32::from(ar) {
		let start = r.at;
		let (owner, owner_wire) = r.name()?;
		let rtype = r.u16()?;
		let _class = r.u16()?;
		let _ttl = r.u32()?;
		let len = usize::from(r.u16()?);
		let rdata_at = r.at;
		let rdata = r.take(len)?.to_vec();
		if rtype == TYPE_TSIG {
			if tsig.is_some() || index + 1 != u32::from(an) + u32::from(ns) + u32::from(ar) {
				return Err("the answer has a signature that is not the last record".to_owned());
			}
			tsig = Some(read_tsig(msg, start, owner_wire, rdata_at, len)?);
		} else {
			let target = (rtype == TYPE_NS || rtype == TYPE_SOA)
				.then(|| name_at(msg, rdata_at).ok().map(|(text, _, _)| text))
				.flatten();
			let record = Record {
				owner,
				rtype,
				rdata,
				target,
			};
			if index < u32::from(an) {
				answers.push(record);
			} else if index < u32::from(an) + u32::from(ns) {
				authority.push(record);
			} else {
				additional.push(record);
			}
		}
	}
	Ok(Answer {
		id,
		rcode: u8::try_from(flags & 0xF).unwrap_or(0),
		answers,
		authority,
		additional,
		tsig,
	})
}

fn read_tsig(
	msg: &[u8],
	start: usize,
	owner: Vec<u8>,
	rdata_at: usize,
	len: usize,
) -> Result<TsigRecord, String> {
	let mut r = Reader {
		msg: &msg[..rdata_at + len],
		at: rdata_at,
	};
	let (_, algorithm) = r.name()?;
	let time = {
		let b = r.take(6)?;
		b.iter().fold(0u64, |acc, &x| acc << 8 | u64::from(x))
	};
	let fudge = r.u16()?;
	let mac_len = usize::from(r.u16()?);
	let mac = r.take(mac_len)?.to_vec();
	let original_id = r.u16()?;
	let error = r.u16()?;
	let other_len = usize::from(r.u16()?);
	let other = r.take(other_len)?.to_vec();
	Ok(TsigRecord {
		start,
		owner,
		algorithm,
		time,
		fudge,
		mac,
		original_id,
		error,
		other,
	})
}

/// Whether `msg` (already parsed as `answer`) is signed with `key` as the answer to the request
/// whose MAC is `request_mac`, at `now`.
///
/// # Errors
/// The reason it is not, in words.
pub fn verify(
	msg: &[u8],
	answer: &Answer,
	request_mac: &[u8],
	key: &Key,
	now: u64,
) -> Result<(), String> {
	let tsig = answer
		.tsig
		.as_ref()
		.ok_or("the answer is not signed, so it cannot be trusted")?;
	if tsig.owner != encode_name(&key.name)? {
		return Err("the answer is signed with another key".to_owned());
	}
	if tsig.algorithm != encode_name(key.algorithm.wire_name())? {
		return Err("the answer is signed with another algorithm".to_owned());
	}
	if now.abs_diff(tsig.time) > u64::from(tsig.fudge) {
		return Err(
			"the answer's signature time is more than 5 minutes off this server's clock".to_owned(),
		);
	}
	let mut signed = Vec::new();
	put_u16(
		&mut signed,
		u16::try_from(request_mac.len()).map_err(|_| "mac too long".to_owned())?,
	);
	signed.extend_from_slice(request_mac);
	let mut body = msg[..tsig.start].to_vec();
	body[0..2].copy_from_slice(&tsig.original_id.to_be_bytes());
	let ar = u16::from_be_bytes([body[10], body[11]]).saturating_sub(1);
	body[10..12].copy_from_slice(&ar.to_be_bytes());
	signed.extend(body);
	signed.extend(variables(
		&tsig.owner,
		&tsig.algorithm,
		tsig.time,
		tsig.fudge,
		tsig.error,
		&tsig.other,
	));
	if key.algorithm.verify(&key.secret, &signed, &tsig.mac) {
		Ok(())
	} else {
		Err("the answer's signature does not match the key".to_owned())
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn key() -> Key {
		Key {
			name: "acme.".to_owned(),
			algorithm: Algorithm::Sha256,
			secret: b"podkit-tsig-secret-for-the-test".to_vec(),
		}
	}

	#[test]
	fn a_name_is_lower_cased_labels_and_a_root_byte() {
		assert_eq!(
			encode_name("_Acme.Example.COM.").unwrap(),
			b"\x05_acme\x07example\x03com\x00"
		);
		assert_eq!(encode_name(".").unwrap(), b"\x00");
		assert!(encode_name("a..b").is_err());
		assert!(encode_name(&format!("{}.com", "a".repeat(64))).is_err());
		assert!(encode_name(&["abcdefgh"; 40].join(".")).is_err());
	}

	/// A server's answer to `request`, signed with `key`: header, the zone section echoed, then a
	/// TSIG over the request MAC and the answer, as RFC 8945 says.
	fn answer_to(request: &[u8], request_mac: &[u8], key: &Key, rcode: u8, now: u64) -> Vec<u8> {
		let mut out = request[..12].to_vec();
		out[2] = 0x80 | 0x28;
		out[3] = rcode;
		out[4..12].copy_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0]);
		let zone_end = 12 + request[12..].iter().position(|&b| b == 0).unwrap() + 1 + 4;
		out.extend_from_slice(&request[12..zone_end]);
		let key_name = encode_name(&key.name).unwrap();
		let algorithm = encode_name(key.algorithm.wire_name()).unwrap();
		let mut signed = Vec::new();
		put_u16(&mut signed, u16::try_from(request_mac.len()).unwrap());
		signed.extend_from_slice(request_mac);
		signed.extend_from_slice(&out);
		signed.extend(variables(&key_name, &algorithm, now, FUDGE, 0, &[]));
		let mac = key.algorithm.mac(&key.secret, &signed).unwrap();
		out.extend_from_slice(&key_name);
		put_u16(&mut out, TYPE_TSIG);
		put_u16(&mut out, CLASS_ANY);
		out.extend_from_slice(&0u32.to_be_bytes());
		let mut rdata = algorithm;
		put_u48(&mut rdata, now);
		put_u16(&mut rdata, FUDGE);
		put_u16(&mut rdata, u16::try_from(mac.len()).unwrap());
		rdata.extend_from_slice(&mac);
		put_u16(&mut rdata, u16::from_be_bytes([request[0], request[1]]));
		put_u16(&mut rdata, 0);
		put_u16(&mut rdata, 0);
		put_u16(&mut out, u16::try_from(rdata.len()).unwrap());
		out.extend(rdata);
		out[10..12].copy_from_slice(&1u16.to_be_bytes());
		out
	}

	#[test]
	fn an_update_is_one_zone_one_record_and_a_signature_the_answer_must_match() {
		let (request, mac) = update(
			7,
			"example.com",
			"_t.example.com",
			"value",
			true,
			&key(),
			1_000,
		)
		.unwrap();
		let parsed = parse(&request).unwrap();
		assert_eq!(
			parsed.tsig.as_ref().unwrap().owner,
			encode_name("acme.").unwrap()
		);
		assert_eq!(request[2] >> 3, 5, "opcode UPDATE");
		assert!(request.windows(5).any(|w| w == b"value"));

		let reply = answer_to(&request, &mac, &key(), 0, 1_010);
		let parsed = parse(&reply).unwrap();
		assert_eq!(parsed.id, 7);
		assert_eq!(parsed.rcode, RCODE_NOERROR);
		verify(&reply, &parsed, &mac, &key(), 1_010).unwrap();
	}

	#[test]
	fn an_answer_signed_with_another_secret_or_for_another_request_or_changed_is_refused() {
		let (request, mac) = update(
			7,
			"example.com",
			"_t.example.com",
			"value",
			true,
			&key(),
			1_000,
		)
		.unwrap();
		let other = Key {
			secret: b"another-secret".to_vec(),
			..key()
		};
		let forged = answer_to(&request, &mac, &other, 0, 1_000);
		let parsed = parse(&forged).unwrap();
		assert_eq!(
			verify(&forged, &parsed, &mac, &key(), 1_000).unwrap_err(),
			"the answer's signature does not match the key"
		);

		let reply = answer_to(&request, &mac, &key(), 0, 1_000);
		let parsed = parse(&reply).unwrap();
		assert!(verify(&reply, &parsed, b"not the request's mac", &key(), 1_000).is_err());

		let mut changed = reply.clone();
		changed[3] = RCODE_NOERROR | 1;
		let parsed = parse(&changed).unwrap();
		assert!(verify(&changed, &parsed, &mac, &key(), 1_000).is_err());

		let parsed = parse(&reply).unwrap();
		assert_eq!(
			verify(&reply, &parsed, &mac, &key(), 1_000 + 301).unwrap_err(),
			"the answer's signature time is more than 5 minutes off this server's clock"
		);
	}

	#[test]
	fn an_unsigned_answer_is_not_trusted() {
		let reply = {
			let mut m = header(7, 0x8000, [0; 4]);
			m[3] = 0;
			m
		};
		let parsed = parse(&reply).unwrap();
		assert!(
			verify(&reply, &parsed, b"mac", &key(), 0)
				.unwrap_err()
				.contains("not signed")
		);
	}

	#[test]
	fn a_delete_names_the_value_with_class_none() {
		let (request, _) = update(1, "z.test", "_t.z.test", "v", false, &key(), 5).unwrap();
		let zone_len = encode_name("z.test").unwrap().len();
		let name_len = encode_name("_t.z.test").unwrap().len();
		let rr = 12 + zone_len + 4 + name_len;
		assert_eq!(&request[rr..rr + 4], [0, 16, 0, 254]);
		assert_eq!(&request[rr + 4..rr + 8], [0, 0, 0, 0]);
	}

	#[test]
	fn answers_are_read_with_compressed_names_and_txt_strings() {
		let mut m = header(9, 0x8400, [1, 1, 1, 0]);
		m.extend(encode_name("_t.z.test").unwrap());
		put_u16(&mut m, TYPE_TXT);
		put_u16(&mut m, CLASS_IN);
		// An answer whose owner is a pointer to the question's name (offset 12).
		m.extend_from_slice(&[0xC0, 12]);
		put_u16(&mut m, TYPE_TXT);
		put_u16(&mut m, CLASS_IN);
		m.extend_from_slice(&60u32.to_be_bytes());
		put_u16(&mut m, 7);
		m.extend_from_slice(b"\x03abc\x02de");
		// The authority: the zone's SOA, owner `z.test` by a pointer into the question's name.
		m.extend_from_slice(&[0xC0, 12 + 3]);
		put_u16(&mut m, TYPE_SOA);
		put_u16(&mut m, CLASS_IN);
		m.extend_from_slice(&60u32.to_be_bytes());
		put_u16(&mut m, 0);
		let parsed = parse(&m).unwrap();
		assert_eq!(parsed.answers[0].owner, "_t.z.test.");
		assert_eq!(parsed.answers[0].txt().as_deref(), Some("abcde"));
		assert_eq!(parsed.authority[0].owner, "z.test.");
		assert_eq!(parsed.authority[0].rtype, TYPE_SOA);
	}

	#[test]
	fn an_ns_answer_gives_the_server_names_and_the_glue_addresses() {
		let mut m = header(9, 0x8100, [1, 1, 0, 1]);
		m.extend(encode_name("z.test").unwrap());
		put_u16(&mut m, TYPE_NS);
		put_u16(&mut m, CLASS_IN);
		m.extend_from_slice(&[0xC0, 12]);
		put_u16(&mut m, TYPE_NS);
		put_u16(&mut m, CLASS_IN);
		m.extend_from_slice(&60u32.to_be_bytes());
		let target = [3, b'n', b's', b'1', 0xC0, 12];
		put_u16(&mut m, u16::try_from(target.len()).unwrap());
		let target_at = m.len();
		m.extend_from_slice(&target);
		// Glue for ns1.z.test: the owner points at the NS record's target.
		let glue_owner = u16::try_from(target_at).unwrap() | 0xC000;
		m.extend_from_slice(&glue_owner.to_be_bytes());
		put_u16(&mut m, TYPE_A);
		put_u16(&mut m, CLASS_IN);
		m.extend_from_slice(&60u32.to_be_bytes());
		put_u16(&mut m, 4);
		m.extend_from_slice(&[192, 0, 2, 7]);
		let parsed = parse(&m).unwrap();
		assert_eq!(parsed.answers[0].target.as_deref(), Some("ns1.z.test."));
		assert_eq!(parsed.additional[0].owner, "ns1.z.test.");
		assert_eq!(
			parsed.additional[0].address(),
			Some("192.0.2.7".parse().unwrap())
		);
		let q = query(1, "z.test", TYPE_NS, true).unwrap();
		assert_eq!(q[2] & 1, 1, "recursion desired");
		assert_eq!(query(1, "z.test", TYPE_NS, false).unwrap()[2] & 1, 0);
	}

	#[test]
	fn a_malformed_answer_is_an_error_not_a_panic() {
		assert!(parse(&[]).is_err());
		assert!(parse(&[0; 11]).is_err());
		let mut loops = header(1, 0x8000, [1, 0, 0, 0]);
		loops.extend_from_slice(&[0xC0, 12, 0, 16, 0, 1]);
		assert!(parse(&loops).unwrap_err().contains("loops"));
		let mut short = header(1, 0x8000, [0, 1, 0, 0]);
		short.extend_from_slice(&[1, b'a', 0, 0, 16, 0, 1, 0, 0, 0, 60, 0, 99, 1]);
		assert!(parse(&short).unwrap_err().contains("cut short"));
		let mut bad_label = header(1, 0x8000, [1, 0, 0, 0]);
		bad_label.extend_from_slice(&[0x80, 0]);
		assert!(parse(&bad_label).is_err());
	}
}
