//! DNS provider credentials: what the control plane sends once per change (`PUT
//! /v1/dns-providers/{id}`), where they are kept, and the check an ingress setup makes against
//! them.
//!
//! Each provider is a directory `<data_dir>/dns/<id>/` (mode 0700) holding `secret` (mode
//! 0600, absent for a provider without one) and `meta.json`. `meta.json` is written last, so
//! a provider whose meta is there has a complete set of files. The secret never enters an
//! [`proto::Ingress`], a log line or a configuration hash: the proxy setups read the file.

use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use proto::{DnsConfig, DnsCredentials, DnsResolver};
use serde::{Deserialize, Serialize};

const SECRET_FILE: &str = "secret";
const META_FILE: &str = "meta.json";

/// What `meta.json` holds: everything but the secret.
#[derive(Serialize, Deserialize)]
struct Meta {
	version: i64,
	zones: Vec<String>,
	config: DnsConfig,
	has_secret: bool,
}

/// `<data_dir>/dns/<id>`.
#[must_use]
pub fn provider_dir(data_dir: &Path, id: i64) -> PathBuf {
	data_dir.join("dns").join(id.to_string())
}

/// The file the secret of provider `id` is in, when it has one.
#[must_use]
pub fn secret_path(data_dir: &Path, id: i64) -> PathBuf {
	provider_dir(data_dir, id).join(SECRET_FILE)
}

fn invalid(message: impl Into<String>) -> io::Error {
	io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn text_ok(s: &str) -> bool {
	!s.trim().is_empty() && !s.chars().any(char::is_control)
}

fn validate(creds: &DnsCredentials) -> io::Result<()> {
	if creds.id <= 0 || creds.version <= 0 {
		return Err(invalid("id and version are positive"));
	}
	if creds.zones.is_empty() || !creds.zones.iter().all(|z| text_ok(z) && !z.contains(' ')) {
		return Err(invalid("zones are not empty and have no spaces"));
	}
	let fields_ok = match &creds.config {
		DnsConfig::Rfc2136 {
			server,
			key_name,
			algorithm,
		} => text_ok(server) && text_ok(key_name) && text_ok(algorithm),
		DnsConfig::Webhook { url } => text_ok(url),
	};
	if !fields_ok {
		return Err(invalid("a setting is empty or has a control character"));
	}
	match &creds.secret {
		Some(secret) if !text_ok(secret.expose()) => {
			Err(invalid("the secret is empty or has a control character"))
		}
		None if creds.config.needs_secret() => Err(invalid("this kind of provider needs a secret")),
		_ => Ok(()),
	}
}

/// Writes `bytes` to `path` with mode 0600, atomically: a reader sees the old file or the new
/// one, never half of it.
fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
	let tmp = path.with_extension("tmp");
	let mut file = std::fs::OpenOptions::new()
		.write(true)
		.create(true)
		.truncate(true)
		.mode(0o600)
		.open(&tmp)?;
	file.write_all(bytes)?;
	file.sync_all()?;
	std::fs::rename(tmp, path)
}

/// Stores `creds`, replacing what the provider had.
///
/// # Errors
/// `InvalidInput` for credentials that cannot be used, otherwise the file system's error.
pub fn put(data_dir: &Path, creds: &DnsCredentials) -> io::Result<()> {
	validate(creds)?;
	let dir = provider_dir(data_dir, creds.id);
	std::fs::DirBuilder::new()
		.recursive(true)
		.mode(0o700)
		.create(&dir)?;
	match &creds.secret {
		Some(secret) => write_private(&dir.join(SECRET_FILE), secret.expose().as_bytes())?,
		None => match std::fs::remove_file(dir.join(SECRET_FILE)) {
			Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
			_ => {}
		},
	}
	let meta = Meta {
		version: creds.version,
		zones: creds.zones.clone(),
		config: creds.config.clone(),
		has_secret: creds.secret.is_some(),
	};
	let json = serde_json::to_vec(&meta).map_err(io::Error::other)?;
	write_private(&dir.join(META_FILE), &json)
}

/// Removes the provider's files. A provider the server never held is not an error.
///
/// # Errors
/// The file system's error.
pub fn remove(data_dir: &Path, id: i64) -> io::Result<()> {
	match std::fs::remove_dir_all(provider_dir(data_dir, id)) {
		Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
		_ => Ok(()),
	}
}

/// Checks that the server holds every provider `resolvers` names, at the version named, with its
/// secret. An ingress setup that did not would configure a certificate resolver that can never
/// answer a challenge, so it stops with a message that says what to do.
///
/// # Errors
/// The first provider that is missing, outdated or without its secret.
pub fn check(data_dir: &Path, resolvers: &[DnsResolver]) -> Result<(), String> {
	for resolver in resolvers {
		let id = resolver.id;
		let again =
			"press Send again on the DNS providers page to send its credentials to this server";
		let meta = std::fs::read(provider_dir(data_dir, id).join(META_FILE))
			.ok()
			.and_then(|bytes| serde_json::from_slice::<Meta>(&bytes).ok())
			.ok_or_else(|| {
				format!("DNS provider {id} has no credentials on this server: {again}")
			})?;
		if meta.version != resolver.version {
			return Err(format!(
				"this server holds version {} of DNS provider {id}, the ingress wants {}: {again}",
				meta.version, resolver.version
			));
		}
		if meta.config.needs_secret() && !(meta.has_secret && secret_path(data_dir, id).is_file()) {
			return Err(format!(
				"DNS provider {id} has no secret on this server: {again}"
			));
		}
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use std::os::unix::fs::PermissionsExt;

	use proto::{DnsKind, DnsSecret};

	use super::*;

	fn rfc2136(version: i64, secret: Option<&str>) -> DnsCredentials {
		DnsCredentials {
			id: 7,
			version,
			zones: vec!["example.com".to_owned()],
			config: DnsConfig::Rfc2136 {
				server: "ns.example.com:53".to_owned(),
				key_name: "acme.".to_owned(),
				algorithm: "hmac-sha256".to_owned(),
			},
			secret: secret.map(|s| DnsSecret::new(s.to_owned())),
		}
	}

	fn webhook(secret: Option<&str>) -> DnsCredentials {
		DnsCredentials {
			id: 8,
			version: 1,
			zones: vec!["example.org".to_owned()],
			config: DnsConfig::Webhook {
				url: "https://dns.example.org/hook".to_owned(),
			},
			secret: secret.map(|s| DnsSecret::new(s.to_owned())),
		}
	}

	fn resolver(id: i64, version: i64, kind: DnsKind) -> DnsResolver {
		DnsResolver {
			id,
			kind,
			zones: vec![],
			version,
		}
	}

	fn mode(path: &Path) -> u32 {
		std::fs::metadata(path).unwrap().permissions().mode() & 0o777
	}

	#[test]
	fn the_secret_is_written_for_its_owner_only() {
		let dir = tempfile::tempdir().unwrap();
		put(dir.path(), &rfc2136(1, Some("c2VjcmV0"))).unwrap();

		assert_eq!(mode(&provider_dir(dir.path(), 7)), 0o700);
		assert_eq!(mode(&secret_path(dir.path(), 7)), 0o600);
		assert_eq!(mode(&provider_dir(dir.path(), 7).join(META_FILE)), 0o600);
		assert_eq!(
			std::fs::read_to_string(secret_path(dir.path(), 7)).unwrap(),
			"c2VjcmV0"
		);
		let meta = std::fs::read_to_string(provider_dir(dir.path(), 7).join(META_FILE)).unwrap();
		assert!(
			!meta.contains("c2VjcmV0"),
			"meta.json holds no secret: {meta}"
		);
	}

	#[test]
	fn rotating_the_secret_rewrites_the_file_and_the_check_follows_the_version() {
		let dir = tempfile::tempdir().unwrap();
		let wanted = |version| [resolver(7, version, DnsKind::Rfc2136)];
		put(dir.path(), &rfc2136(1, Some("old"))).unwrap();
		check(dir.path(), &wanted(1)).unwrap();

		put(dir.path(), &rfc2136(2, Some("new"))).unwrap();
		assert_eq!(
			std::fs::read_to_string(secret_path(dir.path(), 7)).unwrap(),
			"new"
		);
		assert_eq!(mode(&secret_path(dir.path(), 7)), 0o600);
		check(dir.path(), &wanted(2)).unwrap();
		let err = check(dir.path(), &wanted(1)).unwrap_err();
		assert!(
			err.contains("holds version 2") && err.contains("wants 1"),
			"{err}"
		);
	}

	#[test]
	fn a_provider_the_server_does_not_hold_stops_the_check() {
		let dir = tempfile::tempdir().unwrap();
		let err = check(dir.path(), &[resolver(7, 1, DnsKind::Rfc2136)]).unwrap_err();
		assert!(err.contains("DNS provider 7 has no credentials"), "{err}");
		check(dir.path(), &[]).unwrap();

		put(dir.path(), &rfc2136(1, Some("s"))).unwrap();
		std::fs::remove_file(secret_path(dir.path(), 7)).unwrap();
		let err = check(dir.path(), &[resolver(7, 1, DnsKind::Rfc2136)]).unwrap_err();
		assert!(err.contains("has no secret"), "{err}");
	}

	#[test]
	fn a_webhook_may_have_no_secret_and_dropping_it_removes_the_file() {
		let dir = tempfile::tempdir().unwrap();
		put(dir.path(), &webhook(Some("token"))).unwrap();
		assert!(secret_path(dir.path(), 8).is_file());

		put(dir.path(), &webhook(None)).unwrap();
		assert!(!secret_path(dir.path(), 8).exists());
		check(dir.path(), &[resolver(8, 1, DnsKind::Webhook)]).unwrap();
	}

	#[test]
	fn credentials_that_cannot_work_are_refused_and_leave_nothing() {
		let dir = tempfile::tempdir().unwrap();
		for bad in [
			rfc2136(1, None),
			rfc2136(1, Some("two\nlines")),
			rfc2136(0, Some("s")),
			DnsCredentials {
				zones: vec![],
				..rfc2136(1, Some("s"))
			},
			DnsCredentials {
				config: DnsConfig::Webhook { url: String::new() },
				..webhook(None)
			},
		] {
			let err = put(dir.path(), &bad).unwrap_err();
			assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{bad:?}");
		}
		assert!(!dir.path().join("dns").exists());
	}

	#[test]
	fn removing_a_provider_twice_is_not_an_error() {
		let dir = tempfile::tempdir().unwrap();
		put(dir.path(), &webhook(None)).unwrap();
		remove(dir.path(), 8).unwrap();
		remove(dir.path(), 8).unwrap();
		assert!(!provider_dir(dir.path(), 8).exists());
	}
}
