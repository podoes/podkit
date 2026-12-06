use std::io::Read;

use zeroize::Zeroizing;

use age::secrecy::ExposeSecret;
use age::{pq, x25519};
use thiserror::Error as ThisError;

/// Everything that can go wrong loading an identity or encrypting/decrypting
/// with it.
#[derive(ThisError, Debug)]
pub enum AgeError {
	/// The given string isn't a parseable age identity.
	#[error("invalid age identity: {0}")]
	InvalidIdentity(&'static str),

	/// Bubbled up straight from the `age` crate's encryption path.
	#[error("encrypt failed: {0}")]
	Encrypt(#[from] age::EncryptError),

	/// Bubbled up straight from the `age` crate's decryption path.
	#[error("decrypt failed: {0}")]
	Decrypt(#[from] age::DecryptError),

	/// Decryption succeeded but the plaintext bytes aren't valid UTF-8.
	#[error("decrypted payload is not valid utf-8")]
	InvalidUtf8,
}

/// One age identity, of either kind `AGE_SECRET_KEY` may hold.
enum Key {
	/// Hybrid post-quantum (`AGE-SECRET-KEY-PQ-1...`), what new keys should be.
	Pq(pq::Identity),
	/// Classic X25519 (`AGE-SECRET-KEY-1...`), kept so data written under it stays readable.
	X25519(x25519::Identity),
}

impl Key {
	fn parse(token: &str) -> Result<Self, AgeError> {
		let post_quantum = token
			.get(.."AGE-SECRET-KEY-PQ-".len())
			.is_some_and(|prefix| prefix.eq_ignore_ascii_case("AGE-SECRET-KEY-PQ-"));
		if post_quantum {
			token
				.parse()
				.map(Self::Pq)
				.map_err(AgeError::InvalidIdentity)
		} else {
			token
				.parse()
				.map(Self::X25519)
				.map_err(AgeError::InvalidIdentity)
		}
	}

	fn as_identity(&self) -> &dyn age::Identity {
		match self {
			Self::Pq(key) => key,
			Self::X25519(key) => key,
		}
	}
}

/// Encrypts/decrypts secrets at rest (ssh keys, deploy keys, env var values)
/// with server-held age identities.
///
/// The first identity encrypts. Every identity decrypts, so a server can move from an
/// X25519 key to a post-quantum one by putting the new identity first and keeping the old
/// one after it: what was written under the old key stays readable, and what is written
/// from then on uses the new one.
///
/// Ciphertext is binary, so store it as `BYTEA` rather than `TEXT`.
pub struct SecretBox {
	keys: Vec<Key>,
}

impl SecretBox {
	/// Loads a `SecretBox` from one or more identity strings, separated by whitespace or
	/// commas, in the formats `age-keygen` and [`generate_identity`] produce. Lines that start
	/// with `#` are skipped, so the output of `age-keygen` can be pasted whole.
	///
	/// # Errors
	/// Returns an error if none is given or one is not a valid age identity.
	pub fn from_identity_str(identities: &str) -> Result<Self, AgeError> {
		let keys = identities
			.lines()
			.filter(|line| !line.trim_start().starts_with('#'))
			.flat_map(|line| line.split(|c: char| c.is_whitespace() || c == ','))
			.filter(|token| !token.is_empty())
			.map(Key::parse)
			.collect::<Result<Vec<_>, _>>()?;
		if keys.is_empty() {
			return Err(AgeError::InvalidIdentity("no identity given"));
		}
		Ok(Self { keys })
	}

	/// Encrypts `plaintext` to the first identity's own recipient key.
	///
	/// # Errors
	/// Returns an error if encryption fails.
	pub fn encrypt(&self, plaintext: &str) -> Result<Vec<u8>, AgeError> {
		self.encrypt_bytes(plaintext.as_bytes())
	}

	/// The public recipient of the first identity, the key [`Self::encrypt`] writes to. It opens
	/// nothing, so it can go to an agent that must encrypt a dump without holding a key.
	#[must_use]
	#[allow(
		deprecated,
		reason = "an X25519 identity listed first keeps writing X25519 until the operator puts a post-quantum one first"
	)]
	pub fn recipient(&self) -> String {
		match &self.keys[0] {
			Key::Pq(key) => key.to_public().to_string(),
			Key::X25519(key) => key.to_public().to_string(),
		}
	}

	/// A stable tag of `value` that only this instance can compute: HMAC-SHA256 under the first
	/// identity, scoped to `purpose`, cut to 128 bits, in hex. Equal values give equal tags, so a
	/// changed value can be told from an unchanged one without keeping it. A new first identity
	/// (a key rotation) changes every tag.
	///
	/// # Panics
	/// Never: HMAC takes a key of any length.
	#[must_use]
	#[allow(
		deprecated,
		reason = "an X25519 identity listed first keeps working until the operator puts a post-quantum one first"
	)]
	pub fn tag(&self, purpose: &str, value: &str) -> String {
		use hmac::{Hmac, KeyInit, Mac};
		use std::fmt::Write as _;
		let secret = match &self.keys[0] {
			Key::Pq(key) => key.to_string(),
			Key::X25519(key) => key.to_string(),
		};
		let mut mac = Hmac::<sha2::Sha256>::new_from_slice(secret.expose_secret().as_bytes())
			.expect("HMAC takes a key of any length");
		mac.update(purpose.as_bytes());
		mac.update(&[0]);
		mac.update(value.as_bytes());
		mac.finalize()
			.into_bytes()
			.iter()
			.take(16)
			.fold(String::new(), |mut out, byte| {
				let _ = write!(out, "{byte:02x}");
				out
			})
	}

	/// Opens an age file under any of the identities as a stream, so a dump larger than memory
	/// is read chunk by chunk. Whether the payload is intact is only known once the reader has
	/// been read to its end: a truncated file fails there.
	///
	/// # Errors
	/// Returns an error if the header is not an age file or no identity opens it.
	pub fn decrypt_reader<R: Read>(&self, input: R) -> Result<impl Read, AgeError> {
		Ok(age::Decryptor::new(input)?.decrypt(self.keys.iter().map(Key::as_identity))?)
	}

	#[allow(
		deprecated,
		reason = "an X25519 identity listed first keeps writing X25519 until the operator puts a post-quantum one first"
	)]
	fn encrypt_bytes(&self, plaintext: &[u8]) -> Result<Vec<u8>, AgeError> {
		Ok(match &self.keys[0] {
			Key::Pq(key) => age::encrypt(&key.to_public(), plaintext)?,
			Key::X25519(key) => age::encrypt(&key.to_public(), plaintext)?,
		})
	}

	/// Decrypts `ciphertext` produced by [`Self::encrypt`], under any of the identities.
	///
	/// # Errors
	/// Returns an error if decryption fails or the payload isn't valid UTF-8.
	pub fn decrypt(&self, ciphertext: &[u8]) -> Result<String, AgeError> {
		let bytes = Self::open(ciphertext, self.keys.iter().map(Key::as_identity))?;
		String::from_utf8(bytes.to_vec()).map_err(|_| AgeError::InvalidUtf8)
	}

	fn open<'a>(
		ciphertext: &[u8],
		identities: impl Iterator<Item = &'a dyn age::Identity>,
	) -> Result<Zeroizing<Vec<u8>>, AgeError> {
		let decryptor = age::Decryptor::new_buffered(ciphertext)?;
		let mut reader = decryptor.decrypt(identities)?;
		let mut bytes = Zeroizing::new(Vec::new());
		reader
			.read_to_end(&mut bytes)
			.map_err(age::DecryptError::Io)?;
		Ok(bytes)
	}

	/// Moves `ciphertext` to the first identity: `None` when that identity already opens it
	/// on its own, otherwise the same payload sealed again to it.
	///
	/// The header of an age file does not say which key it was sealed to, so the only way
	/// to know is to try. That also covers a move between two keys of the same kind.
	///
	/// # Errors
	/// Returns an error if no identity opens `ciphertext`.
	pub fn reseal(&self, ciphertext: &[u8]) -> Result<Option<Vec<u8>>, AgeError> {
		if Self::open(ciphertext, std::iter::once(self.keys[0].as_identity())).is_ok() {
			return Ok(None);
		}
		let plain = Self::open(ciphertext, self.keys.iter().map(Key::as_identity))?;
		self.encrypt_bytes(&plain).map(Some)
	}
}

/// Generates a new hybrid post-quantum age identity string, the value for `AGE_SECRET_KEY`
/// in a fresh deployment. `podkit generate-key` prints one.
#[must_use]
pub fn generate_identity() -> String {
	pq::Identity::generate()
		.to_string()
		.expose_secret()
		.to_string()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[allow(
		deprecated,
		reason = "the tests need a classic key to stand for existing data"
	)]
	fn x25519_identity() -> String {
		x25519::Identity::generate()
			.to_string()
			.expose_secret()
			.to_string()
	}

	#[test]
	fn a_tag_is_stable_per_key_purpose_and_value() {
		let secrets = SecretBox::from_identity_str(&generate_identity()).unwrap();
		let tag = secrets.tag("env", "hunter2");
		assert_eq!(tag.len(), 32);
		assert_eq!(tag, secrets.tag("env", "hunter2"));
		assert_ne!(tag, secrets.tag("env", "hunter3"));
		assert_ne!(tag, secrets.tag("other", "hunter2"));
		let other = SecretBox::from_identity_str(&generate_identity()).unwrap();
		assert_ne!(tag, other.tag("env", "hunter2"));
		assert!(!tag.contains("hunter2"));
	}

	#[test]
	fn round_trip() {
		let identity = generate_identity();
		let secrets = SecretBox::from_identity_str(&identity).unwrap();

		let ciphertext = secrets.encrypt("super-secret-ssh-key").unwrap();
		assert_ne!(ciphertext, b"super-secret-ssh-key");

		let plaintext = secrets.decrypt(&ciphertext).unwrap();
		assert_eq!(plaintext, "super-secret-ssh-key");
	}

	#[test]
	fn generated_identities_are_post_quantum() {
		assert!(generate_identity().starts_with("AGE-SECRET-KEY-PQ-1"));
	}

	#[test]
	fn a_classic_key_alone_still_works() {
		let secrets = SecretBox::from_identity_str(&x25519_identity()).unwrap();
		let ciphertext = secrets.encrypt("payload").unwrap();
		assert_eq!(secrets.decrypt(&ciphertext).unwrap(), "payload");
	}

	#[test]
	fn the_recipient_seals_a_file_that_only_its_identity_opens() {
		let secrets = SecretBox::from_identity_str(&generate_identity()).unwrap();
		let recipient: pq::Recipient = secrets.recipient().parse().unwrap();
		let sealed = age::encrypt(&recipient, b"dump").unwrap();

		let mut opened = Vec::new();
		secrets
			.decrypt_reader(&sealed[..])
			.unwrap()
			.read_to_end(&mut opened)
			.unwrap();
		assert_eq!(opened, b"dump");

		let other = SecretBox::from_identity_str(&generate_identity()).unwrap();
		assert!(other.decrypt_reader(&sealed[..]).is_err());
	}

	#[test]
	fn a_truncated_age_file_fails_while_reading() {
		let secrets = SecretBox::from_identity_str(&generate_identity()).unwrap();
		let recipient: pq::Recipient = secrets.recipient().parse().unwrap();
		let sealed = age::encrypt(&recipient, &vec![7u8; 200_000]).unwrap();
		let mut reader = secrets.decrypt_reader(&sealed[..sealed.len() - 5]).unwrap();
		assert!(reader.read_to_end(&mut Vec::new()).is_err());
	}

	#[test]
	fn wrong_identity_fails_to_decrypt() {
		let a = SecretBox::from_identity_str(&generate_identity()).unwrap();
		let b = SecretBox::from_identity_str(&generate_identity()).unwrap();

		let ciphertext = a.encrypt("payload").unwrap();
		assert!(b.decrypt(&ciphertext).is_err());
	}

	#[test]
	fn moving_to_a_post_quantum_key_keeps_old_data_readable() {
		let old = x25519_identity();
		let new = generate_identity();
		let before = SecretBox::from_identity_str(&old)
			.unwrap()
			.encrypt("written under the old key")
			.unwrap();

		let moved = SecretBox::from_identity_str(&format!("{new}\n{old}")).unwrap();
		assert_eq!(moved.decrypt(&before).unwrap(), "written under the old key");

		let after = moved.encrypt("written under the new key").unwrap();
		assert_eq!(moved.decrypt(&after).unwrap(), "written under the new key");
		let only_old = SecretBox::from_identity_str(&old).unwrap();
		assert!(
			only_old.decrypt(&after).is_err(),
			"new data is encrypted to the first, post-quantum, identity"
		);
		let only_new = SecretBox::from_identity_str(&new).unwrap();
		assert!(
			only_new.decrypt(&before).is_err(),
			"without the old identity the old data is gone"
		);
	}

	#[test]
	fn reseal_moves_old_data_to_the_first_identity_and_leaves_current_data() {
		let old = x25519_identity();
		let new = generate_identity();
		let classic = SecretBox::from_identity_str(&old).unwrap();
		let moved = SecretBox::from_identity_str(&format!("{new} {old}")).unwrap();

		let sealed_old = classic.encrypt("payload").unwrap();
		let resealed = moved
			.reseal(&sealed_old)
			.unwrap()
			.expect("old data is moved");
		assert!(
			classic.decrypt(&resealed).is_err(),
			"no longer sealed to the old key"
		);
		assert_eq!(
			SecretBox::from_identity_str(&new)
				.unwrap()
				.decrypt(&resealed)
				.unwrap(),
			"payload"
		);
		assert!(
			moved.reseal(&resealed).unwrap().is_none(),
			"already current"
		);
	}

	#[test]
	fn reseal_notices_a_move_between_keys_of_the_same_kind() {
		let (a, b) = (generate_identity(), generate_identity());
		let sealed_a = SecretBox::from_identity_str(&a)
			.unwrap()
			.encrypt("payload")
			.unwrap();
		let moved = SecretBox::from_identity_str(&format!("{b} {a}")).unwrap();
		let resealed = moved
			.reseal(&sealed_a)
			.unwrap()
			.expect("sealed to the old key");
		assert_eq!(
			SecretBox::from_identity_str(&b)
				.unwrap()
				.decrypt(&resealed)
				.unwrap(),
			"payload"
		);
	}

	#[test]
	fn reseal_keeps_a_payload_that_is_not_utf8() {
		let (old, new) = (generate_identity(), generate_identity());
		let before = SecretBox::from_identity_str(&old).unwrap();
		let sealed = before.encrypt_bytes(&[0xff, 0xfe, 0x00, 0x41]).unwrap();
		let moved = SecretBox::from_identity_str(&format!("{new} {old}")).unwrap();
		let resealed = moved.reseal(&sealed).unwrap().expect("moved");
		let opened =
			SecretBox::open(&resealed, std::iter::once(moved.keys[0].as_identity())).unwrap();
		assert_eq!(opened.as_slice(), &[0xff, 0xfe, 0x00, 0x41]);
	}

	#[test]
	fn reseal_refuses_what_no_identity_opens() {
		let stranger = SecretBox::from_identity_str(&generate_identity()).unwrap();
		let sealed = stranger.encrypt("payload").unwrap();
		let ours = SecretBox::from_identity_str(&generate_identity()).unwrap();
		assert!(ours.reseal(&sealed).is_err());
		assert!(ours.reseal(b"not an age file").is_err());
	}

	#[test]
	fn identities_may_be_separated_by_commas_or_whitespace() {
		let (a, b) = (generate_identity(), generate_identity());
		let secrets = SecretBox::from_identity_str(&format!(" {a} ,\n{b}\n")).unwrap();
		let from_b = SecretBox::from_identity_str(&b)
			.unwrap()
			.encrypt("payload")
			.unwrap();
		assert_eq!(secrets.decrypt(&from_b).unwrap(), "payload");
	}

	#[test]
	fn a_pasted_age_keygen_file_loads() {
		let key = generate_identity();
		let file = format!("# created: 2026-12-02T00:00:00Z\n# public key: age1x\n{key}\n");
		let from_file = SecretBox::from_identity_str(&file).unwrap();
		let plain = SecretBox::from_identity_str(&key).unwrap();
		let ciphertext = from_file.encrypt("payload").unwrap();
		assert_eq!(plain.decrypt(&ciphertext).unwrap(), "payload");
	}

	#[test]
	fn rejects_malformed_or_missing_identity() {
		assert!(SecretBox::from_identity_str("not-an-age-key").is_err());
		assert!(SecretBox::from_identity_str("   ").is_err());
		let good = generate_identity();
		assert!(SecretBox::from_identity_str(&format!("{good} not-an-age-key")).is_err());
	}
}
