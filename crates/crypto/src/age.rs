use std::io::Read;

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
	#[allow(
		deprecated,
		reason = "an X25519 identity listed first keeps writing X25519 until the operator puts a post-quantum one first"
	)]
	pub fn encrypt(&self, plaintext: &str) -> Result<Vec<u8>, AgeError> {
		Ok(match &self.keys[0] {
			Key::Pq(key) => age::encrypt(&key.to_public(), plaintext.as_bytes())?,
			Key::X25519(key) => age::encrypt(&key.to_public(), plaintext.as_bytes())?,
		})
	}

	/// Decrypts `ciphertext` produced by [`Self::encrypt`], under any of the identities.
	///
	/// # Errors
	/// Returns an error if decryption fails or the payload isn't valid UTF-8.
	pub fn decrypt(&self, ciphertext: &[u8]) -> Result<String, AgeError> {
		let decryptor = age::Decryptor::new_buffered(ciphertext)?;
		let mut reader = decryptor.decrypt(self.keys.iter().map(Key::as_identity))?;
		let mut bytes = Vec::new();
		reader
			.read_to_end(&mut bytes)
			.map_err(age::DecryptError::Io)?;
		String::from_utf8(bytes).map_err(|_| AgeError::InvalidUtf8)
	}
}

/// Generates a new hybrid post-quantum age identity string, e.g. for provisioning
/// `AGE_SECRET_KEY` in a fresh deployment. Not wired to any CLI yet, so call
/// it manually (this exists so no external binary is required).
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
