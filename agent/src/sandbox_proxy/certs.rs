//! The certificate authority of one sandbox and the certificates of the hosts its proxy ends TLS
//! for. The authority's key lives only as long as [`Authority`]: what is kept are the
//! certificates signed with it, so nothing on the server can sign for another host later.
//!
//! P-256 keys and the little of X.509 these need, in DER.

use ring::rand::{SecureRandom as _, SystemRandom};
use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair as _};
use sha2::{Digest as _, Sha256};
use time::OffsetDateTime;

const ECDSA_SHA256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02];
const EC_PUBLIC_KEY: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
const PRIME256V1: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
const COMMON_NAME: &[u8] = &[0x55, 0x04, 0x03];
const SUBJECT_KEY_ID: &[u8] = &[0x55, 0x1d, 0x0e];
const KEY_USAGE: &[u8] = &[0x55, 0x1d, 0x0f];
const SUBJECT_ALT_NAME: &[u8] = &[0x55, 0x1d, 0x11];
const BASIC_CONSTRAINTS: &[u8] = &[0x55, 0x1d, 0x13];
const AUTHORITY_KEY_ID: &[u8] = &[0x55, 0x1d, 0x23];
const EXT_KEY_USAGE: &[u8] = &[0x55, 0x1d, 0x25];
const SERVER_AUTH: &[u8] = &[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01];

const SEQUENCE: u8 = 0x30;
const SET: u8 = 0x31;
const OID: u8 = 0x06;
const INTEGER: u8 = 0x02;
const BIT_STRING: u8 = 0x03;
const OCTET_STRING: u8 = 0x04;

fn tlv(tag: u8, parts: &[&[u8]]) -> Vec<u8> {
	let len: usize = parts.iter().map(|p| p.len()).sum();
	let mut out = Vec::with_capacity(len + 4);
	out.push(tag);
	if let Ok(short @ ..=127) = u8::try_from(len) {
		out.push(short);
	} else {
		let bytes = len.to_be_bytes();
		let skip = bytes.iter().take_while(|b| **b == 0).count();
		out.push(0x80 | u8::try_from(bytes.len() - skip).unwrap_or(8));
		out.extend_from_slice(&bytes[skip..]);
	}
	for part in parts {
		out.extend_from_slice(part);
	}
	out
}

fn oid(id: &[u8]) -> Vec<u8> {
	tlv(OID, &[id])
}

fn name(common: &str) -> Vec<u8> {
	let attribute = tlv(
		SEQUENCE,
		&[&oid(COMMON_NAME), &tlv(0x0c, &[common.as_bytes()])],
	);
	tlv(SEQUENCE, &[&tlv(SET, &[&attribute])])
}

fn extension(id: &[u8], critical: bool, value: &[u8]) -> Vec<u8> {
	let flag: &[u8] = if critical { &[0x01, 0x01, 0xff] } else { &[] };
	tlv(SEQUENCE, &[&oid(id), flag, &tlv(OCTET_STRING, &[value])])
}

fn utc(at: OffsetDateTime) -> Vec<u8> {
	let text = format!(
		"{:02}{:02}{:02}{:02}{:02}{:02}Z",
		at.year() % 100,
		u8::from(at.month()),
		at.day(),
		at.hour(),
		at.minute(),
		at.second()
	);
	tlv(0x17, &[text.as_bytes()])
}

/// A new P-256 key as PKCS#8, and the key itself.
fn key(rng: &SystemRandom) -> Result<(Vec<u8>, EcdsaKeyPair), String> {
	let failed = |_| "making a key failed".to_owned();
	let pkcs8 =
		EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, rng).map_err(failed)?;
	let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), rng)
		.map_err(|_| "reading a new key failed".to_owned())?;
	Ok((pkcs8.as_ref().to_vec(), pair))
}

fn key_id(pair: &EcdsaKeyPair) -> Vec<u8> {
	Sha256::digest(pair.public_key().as_ref())[..20].to_vec()
}

/// One sandbox's certificate authority.
pub struct Authority {
	rng: SystemRandom,
	pair: EcdsaKeyPair,
	name: Vec<u8>,
	from: OffsetDateTime,
	until: OffsetDateTime,
	/// Its certificate, in PEM.
	pub pem: String,
}

impl std::fmt::Debug for Authority {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Authority").finish_non_exhaustive()
	}
}

/// What a certificate is for.
enum Use<'a> {
	Authority,
	Server(&'a str),
}

impl Authority {
	/// A new authority whose certificates hold from `from` to `until`.
	///
	/// # Errors
	/// No randomness.
	pub fn new(label: &str, from: OffsetDateTime, until: OffsetDateTime) -> Result<Self, String> {
		let rng = SystemRandom::new();
		let (_, pair) = key(&rng)?;
		let mut authority = Self {
			rng,
			name: name(&format!("podkit sandbox CA {label}")),
			pair,
			from,
			until,
			pem: String::new(),
		};
		let der = authority.certificate(&authority.pair, &authority.name, &Use::Authority)?;
		authority.pem = pem(&der);
		Ok(authority)
	}

	fn certificate(
		&self,
		subject_key: &EcdsaKeyPair,
		subject: &[u8],
		what: &Use<'_>,
	) -> Result<Vec<u8>, String> {
		let mut serial = [0_u8; 16];
		self.rng
			.fill(&mut serial)
			.map_err(|_| "no randomness".to_owned())?;
		serial[0] = serial[0] & 0x7f | 0x40;
		let algorithm = tlv(SEQUENCE, &[&oid(ECDSA_SHA256)]);
		let spki = tlv(
			SEQUENCE,
			&[
				&tlv(SEQUENCE, &[&oid(EC_PUBLIC_KEY), &oid(PRIME256V1)]),
				&tlv(BIT_STRING, &[&[0], subject_key.public_key().as_ref()]),
			],
		);
		let subject_id = tlv(OCTET_STRING, &[&key_id(subject_key)]);
		let mut extensions = extension(SUBJECT_KEY_ID, false, &subject_id);
		match what {
			Use::Authority => {
				let ca = tlv(SEQUENCE, &[&[0x01, 0x01, 0xff]]);
				extensions.extend(extension(BASIC_CONSTRAINTS, true, &ca));
				// keyCertSign and cRLSign.
				extensions.extend(extension(KEY_USAGE, true, &[BIT_STRING, 2, 1, 0x06]));
			}
			Use::Server(host) => {
				extensions.extend(extension(BASIC_CONSTRAINTS, true, &tlv(SEQUENCE, &[])));
				// digitalSignature.
				extensions.extend(extension(KEY_USAGE, true, &[BIT_STRING, 2, 7, 0x80]));
				let usage = tlv(SEQUENCE, &[&oid(SERVER_AUTH)]);
				extensions.extend(extension(EXT_KEY_USAGE, false, &usage));
				let dns = tlv(SEQUENCE, &[&tlv(0x82, &[host.as_bytes()])]);
				extensions.extend(extension(SUBJECT_ALT_NAME, false, &dns));
				let issuer = tlv(SEQUENCE, &[&tlv(0x80, &[&key_id(&self.pair)])]);
				extensions.extend(extension(AUTHORITY_KEY_ID, false, &issuer));
			}
		}
		let body = tlv(
			SEQUENCE,
			&[
				&tlv(0xa0, &[&tlv(INTEGER, &[&[2]])]),
				&tlv(INTEGER, &[&serial]),
				&algorithm,
				&self.name,
				&tlv(SEQUENCE, &[&utc(self.from), &utc(self.until)]),
				subject,
				&spki,
				&tlv(0xa3, &[&tlv(SEQUENCE, &[&extensions])]),
			],
		);
		let signature = self
			.pair
			.sign(&self.rng, &body)
			.map_err(|_| "signing failed".to_owned())?;
		Ok(tlv(
			SEQUENCE,
			&[
				&body,
				&algorithm,
				&tlv(BIT_STRING, &[&[0], signature.as_ref()]),
			],
		))
	}

	/// A server certificate for `host` and its PKCS#8 key, both DER.
	///
	/// # Errors
	/// No randomness.
	pub fn server(&self, host: &str) -> Result<(Vec<u8>, Vec<u8>), String> {
		let (pkcs8, pair) = key(&self.rng)?;
		let der = self.certificate(&pair, &name("podkit sandbox proxy"), &Use::Server(host))?;
		Ok((der, pkcs8))
	}
}

fn pem(der: &[u8]) -> String {
	use base64::Engine as _;
	let text = base64::engine::general_purpose::STANDARD.encode(der);
	let mut out = String::from("-----BEGIN CERTIFICATE-----\n");
	for line in text.as_bytes().chunks(64) {
		out.push_str(&String::from_utf8_lossy(line));
		out.push('\n');
	}
	out.push_str("-----END CERTIFICATE-----\n");
	out
}
