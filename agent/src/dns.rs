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
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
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

/// The providers this server holds, by id, with the version of each. A directory without a
/// readable `meta.json` (half written, or not a provider) is not held.
#[must_use]
pub fn held(data_dir: &Path) -> Vec<proto::DnsHeld> {
	let Ok(entries) = std::fs::read_dir(data_dir.join("dns")) else {
		return Vec::new();
	};
	let mut held: Vec<_> = entries
		.filter_map(Result::ok)
		.filter_map(|entry| {
			let id = entry.file_name().to_str()?.parse::<i64>().ok()?;
			Some(proto::DnsHeld {
				id,
				version: read_meta(data_dir, id)?.version,
			})
		})
		.collect();
	held.sort_by_key(|h| h.id);
	held
}

fn read_meta(data_dir: &Path, id: i64) -> Option<Meta> {
	let bytes = std::fs::read(provider_dir(data_dir, id).join(META_FILE)).ok()?;
	serde_json::from_slice(&bytes).ok()
}

/// Where the proxy container sees the secret of provider `id`.
#[must_use]
pub fn secret_mount(id: i64) -> String {
	format!("/run/podkit/dns/{id}/secret")
}

/// The read-only bind that puts the secret of provider `id` where [`secret_mount`] says.
#[must_use]
pub fn secret_bind(data_dir: &Path, id: i64) -> String {
	format!(
		"{}:{}:ro",
		secret_path(data_dir, id).display(),
		secret_mount(id)
	)
}

/// A provider as its files describe it, for a proxy that renders the settings itself.
pub struct Loaded {
	/// Its settings.
	pub config: DnsConfig,
	/// Whether the secret file is there, at [`secret_mount`] once bound.
	pub has_secret: bool,
}

/// The settings of provider `id`, from the files this server holds.
///
/// # Errors
/// The provider has no readable `meta.json`.
pub fn load(data_dir: &Path, id: i64) -> Result<Loaded, String> {
	let meta = read_meta(data_dir, id)
		.ok_or_else(|| format!("DNS provider {id} has no credentials on this server"))?;
	Ok(Loaded {
		config: meta.config,
		has_secret: meta.has_secret,
	})
}

/// What Traefik needs to answer challenges with one provider: lego's name for the solver, its
/// environment, and the bind that puts the secret file in the container. Secrets reach lego as
/// `*_FILE` variables, so they never show in `podman inspect`. Lego reads these from the
/// process environment, one set per solver: two providers of one kind would overwrite each
/// other, which [`one_per_kind`] refuses.
pub struct Solver {
	/// Lego's name for the solver.
	pub provider: &'static str,
	/// Its settings, as environment variables of the proxy container.
	pub env: Vec<(String, String)>,
	/// The bind mount of the secret file, for a provider with a secret.
	pub bind: Option<String>,
}

/// The solver of provider `id`, from the files this server holds.
///
/// # Errors
/// The provider has no readable `meta.json`.
pub fn solver(data_dir: &Path, id: i64) -> Result<Solver, String> {
	let meta = read_meta(data_dir, id)
		.ok_or_else(|| format!("DNS provider {id} has no credentials on this server"))?;
	let file = |name: &str| (format!("{name}_FILE"), secret_mount(id));
	let (provider, mut env) = match &meta.config {
		DnsConfig::Rfc2136 {
			server,
			key_name,
			algorithm,
		} => (
			"rfc2136",
			vec![
				("RFC2136_NAMESERVER".to_owned(), server.clone()),
				("RFC2136_TSIG_KEY".to_owned(), key_name.clone()),
				// miekg/dns names algorithms as FQDNs: `hmac-sha256.`.
				(
					"RFC2136_TSIG_ALGORITHM".to_owned(),
					format!("{}.", algorithm.trim_end_matches('.')),
				),
			],
		),
		DnsConfig::Webhook { url } => (
			"httpreq",
			vec![
				("HTTPREQ_ENDPOINT".to_owned(), url.clone()),
				("HTTPREQ_USERNAME".to_owned(), "podkit".to_owned()),
			],
		),
	};
	let secret_name = match meta.config {
		DnsConfig::Rfc2136 { .. } => "RFC2136_TSIG_SECRET",
		DnsConfig::Webhook { .. } => "HTTPREQ_PASSWORD",
	};
	let bind = meta.has_secret.then(|| {
		env.push(file(secret_name));
		secret_bind(data_dir, id)
	});
	if provider == "httpreq" && !meta.has_secret {
		env.retain(|(k, _)| k != "HTTPREQ_USERNAME");
	}
	Ok(Solver {
		provider,
		env,
		bind,
	})
}

/// Refuses an ingress that names two providers of one kind: the solvers read their credentials
/// from the proxy's environment, and a second set would replace the first.
///
/// # Errors
/// The first pair of one kind.
pub fn one_per_kind(resolvers: &[DnsResolver]) -> Result<(), String> {
	for (i, a) in resolvers.iter().enumerate() {
		if let Some(b) = resolvers[..i].iter().find(|b| b.kind == a.kind) {
			return Err(format!(
				"DNS providers {} and {} are both {}: one provider per kind can serve a proxy",
				b.id,
				a.id,
				a.kind.as_str()
			));
		}
	}
	Ok(())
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
		let again = "it is sent again at the next status check, or press Send again on the DNS \
			providers page";
		let meta = read_meta(data_dir, id).ok_or_else(|| {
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

	#[test]
	fn held_lists_complete_providers_by_id() {
		let dir = tempfile::tempdir().unwrap();
		assert!(held(dir.path()).is_empty());
		put(dir.path(), &webhook(None)).unwrap();
		put(dir.path(), &rfc2136(3, Some("c2VjcmV0"))).unwrap();
		// Half written: no meta.json.
		std::fs::create_dir_all(provider_dir(dir.path(), 4)).unwrap();
		assert_eq!(
			held(dir.path()),
			[
				proto::DnsHeld { id: 7, version: 3 },
				proto::DnsHeld { id: 8, version: 1 }
			]
		);
	}

	#[test]
	fn a_solver_reads_the_secret_from_a_file_never_from_the_environment() {
		let dir = tempfile::tempdir().unwrap();
		put(dir.path(), &rfc2136(1, Some("c2VjcmV0"))).unwrap();
		let solver = solver(dir.path(), 7).unwrap();
		assert_eq!(solver.provider, "rfc2136");
		let get = |k: &str| {
			solver
				.env
				.iter()
				.find(|(n, _)| n == k)
				.map(|(_, v)| v.as_str())
		};
		assert_eq!(get("RFC2136_NAMESERVER"), Some("ns.example.com:53"));
		assert_eq!(get("RFC2136_TSIG_KEY"), Some("acme."));
		assert_eq!(get("RFC2136_TSIG_ALGORITHM"), Some("hmac-sha256."));
		assert_eq!(
			get("RFC2136_TSIG_SECRET_FILE"),
			Some("/run/podkit/dns/7/secret")
		);
		assert!(solver.env.iter().all(|(_, v)| v != "c2VjcmV0"));
		assert!(
			solver
				.bind
				.unwrap()
				.ends_with("/dns/7/secret:/run/podkit/dns/7/secret:ro")
		);
	}

	#[test]
	fn a_webhook_without_a_password_sends_no_credentials() {
		let dir = tempfile::tempdir().unwrap();
		put(dir.path(), &webhook(None)).unwrap();
		let open = solver(dir.path(), 8).unwrap();
		assert_eq!(open.provider, "httpreq");
		assert!(open.bind.is_none());
		assert!(
			open.env
				.iter()
				.all(|(k, _)| !k.contains("USERNAME") && !k.contains("PASSWORD"))
		);
		put(dir.path(), &webhook(Some("hunter2"))).unwrap();
		let closed = solver(dir.path(), 8).unwrap();
		assert!(
			closed
				.env
				.contains(&("HTTPREQ_USERNAME".to_owned(), "podkit".to_owned()))
		);
		assert!(closed.env.contains(&(
			"HTTPREQ_PASSWORD_FILE".to_owned(),
			"/run/podkit/dns/8/secret".to_owned()
		)));
	}

	#[test]
	fn two_providers_of_one_kind_are_refused() {
		assert!(
			one_per_kind(&[
				resolver(1, 1, DnsKind::Rfc2136),
				resolver(2, 1, DnsKind::Webhook)
			])
			.is_ok()
		);
		let err = one_per_kind(&[
			resolver(1, 1, DnsKind::Webhook),
			resolver(2, 1, DnsKind::Webhook),
		])
		.unwrap_err();
		assert!(err.contains("1 and 2") && err.contains("webhook"), "{err}");
	}
}
