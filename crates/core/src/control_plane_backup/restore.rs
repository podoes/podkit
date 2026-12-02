//! `podkit restore-control-plane`: puts a control plane dump back into a Postgres container.
//! It runs without the server, which cannot start against an empty database, and reads the key
//! from `AGE_SECRET_KEY`. Download the object from the bucket first; the page lists its key.

use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Seek};
use std::path::Path;
use std::process::{Command, Stdio};

use crypto::age::SecretBox;
use flate2::read::GzDecoder;

use crate::secret_rotation::AGE_HEADER;

const USAGE: &str = "usage: podkit restore-control-plane --file <dump.sql.gz.age> --container <name> --user <role> --database <name> [--runtime podman]\n\
The key is read from AGE_SECRET_KEY. A dump that cannot be read to its end, or whose sealed secrets open under none of the key's identities, is refused before anything is changed.";

/// How a sealed value starts inside a `COPY` row: the age header in hex, after `\\x`, where
/// `pg_dump` writes a `bytea`. Any column is covered, as in `rotate-secrets`.
fn sealed_hex() -> String {
	AGE_HEADER.iter().fold(String::new(), |mut hex, byte| {
		let _ = write!(hex, "{byte:02x}");
		hex
	})
}

/// How many sealed values are tried: enough to tell a wrong key from one stray value, and a
/// bound on the work for a large dump.
const SAMPLE: usize = 32;

/// How many of the sealed values sampled from a dump open under the key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sealed {
	pub found: usize,
	pub opened: usize,
}

fn unhex(hex: &str) -> Option<Vec<u8>> {
	if !hex.len().is_multiple_of(2) {
		return None;
	}
	(0..hex.len())
		.step_by(2)
		.map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok())
		.collect()
}

/// Tries up to [`SAMPLE`] of the sealed values in `sql` with `secrets`.
fn sample_sealed(secrets: &SecretBox, mut sql: impl BufRead) -> io::Result<Sealed> {
	let mut sealed = Sealed {
		found: 0,
		opened: 0,
	};
	let needle = sealed_hex();
	let mut line = Vec::new();
	while sealed.found < SAMPLE {
		line.clear();
		if sql.read_until(b'\n', &mut line)? == 0 {
			break;
		}
		let text = String::from_utf8_lossy(&line);
		for (at, _) in text.match_indices(&needle) {
			if !text[..at].ends_with("\\\\x") {
				continue;
			}
			let hex: String = text[at..]
				.chars()
				.take_while(char::is_ascii_hexdigit)
				.collect();
			sealed.found += 1;
			// `reseal` is Ok whenever some identity opens the value, whatever its payload;
			// `decrypt` would fail on one that is not UTF-8.
			if unhex(&hex).is_some_and(|bytes| secrets.reseal(&bytes).is_ok()) {
				sealed.opened += 1;
			}
			if sealed.found == SAMPLE {
				break;
			}
		}
	}
	Ok(sealed)
}

/// Decrypts and gunzips `file`, then feeds the result to `psql` inside `container` as one
/// transaction.
///
/// The whole dump is read first, into an anonymous temp file, because only the end of it says
/// whether it is intact (age's last chunk, gzip's CRC). Feeding `psql` while reading would let a
/// truncated file commit: stopping the `podman exec` client closes `psql`'s input, and `psql`
/// then commits what it has, after `--clean` has already dropped tables.
///
/// The file opening is not the whole check. The secrets inside the dump were sealed with the
/// identities the instance had, which can be an older key than the one the file was encrypted
/// to (after a rotation): when a sample of them opens under none of the key's identities, the
/// restored instance could read none of its secrets, and nothing is restored. Some opening and
/// some not is reported, and restored: recovering what can be recovered beats refusing.
///
/// # Errors
/// A message the operator can act on.
pub fn restore(
	secrets: &SecretBox,
	file: &Path,
	runtime: &str,
	container: &str,
	user: &str,
	database: &str,
) -> Result<Sealed, String> {
	let input = File::open(file).map_err(|e| format!("cannot open {}: {e}", file.display()))?;
	let decrypted = secrets.decrypt_reader(input).map_err(|e| {
		format!("{e}: is AGE_SECRET_KEY the key this instance had when the backup was taken?")
	})?;
	let mut sql = tempfile::tempfile().map_err(|e| format!("cannot create a temp file: {e}"))?;
	io::copy(&mut GzDecoder::new(decrypted), &mut sql)
		.map_err(|e| format!("the dump could not be read to its end, nothing was restored: {e}"))?;
	sql.rewind().map_err(|e| format!("temp file: {e}"))?;
	let sealed = sample_sealed(secrets, BufReader::new(&sql))
		.map_err(|e| format!("the dump could not be read, nothing was restored: {e}"))?;
	if sealed.found > 0 && sealed.opened == 0 {
		let values = if sealed.found == 1 {
			"sealed value"
		} else {
			"sealed values"
		};
		return Err(format!(
			"none of the {} {values} sampled from the dump opens with AGE_SECRET_KEY, so the restored instance could read none of its secrets. Add the identity the instance had when the backup was taken (an older one, if the key was rotated since). Nothing was restored.",
			sealed.found
		));
	}
	sql.rewind().map_err(|e| format!("temp file: {e}"))?;

	let status = Command::new(runtime)
		.args([
			"exec",
			"-i",
			container,
			"psql",
			"-q",
			"-o",
			"/dev/null",
			"-v",
			"ON_ERROR_STOP=1",
			"--single-transaction",
			"-U",
			user,
			"-d",
			database,
		])
		.stdin(Stdio::from(sql))
		.status()
		.map_err(|e| format!("cannot start {runtime}: {e}"))?;
	if status.success() {
		Ok(sealed)
	} else {
		Err(format!(
			"psql failed ({status}); its transaction was rolled back"
		))
	}
}

fn flag(args: &[String], name: &str) -> Option<String> {
	args.iter()
		.position(|a| a == name)
		.and_then(|i| args.get(i + 1))
		.cloned()
}

/// Runs the subcommand when `argv` asks for it and returns its exit code; `None` otherwise.
#[must_use]
pub fn cli() -> Option<i32> {
	let args: Vec<String> = std::env::args().skip(1).collect();
	if args.first().map(String::as_str) != Some("restore-control-plane") {
		return None;
	}
	let args = &args[1..];
	let (Some(file), Some(container), Some(user), Some(database)) = (
		flag(args, "--file"),
		flag(args, "--container"),
		flag(args, "--user"),
		flag(args, "--database"),
	) else {
		eprintln!("{USAGE}");
		return Some(2);
	};
	let runtime = flag(args, "--runtime").unwrap_or_else(|| "podman".to_owned());
	let secrets = match std::env::var("AGE_SECRET_KEY")
		.map_err(|_| "AGE_SECRET_KEY is not set".to_owned())
		.and_then(|k| SecretBox::from_identity_str(&k).map_err(|e| e.to_string()))
	{
		Ok(secrets) => secrets,
		Err(e) => {
			eprintln!("{e}");
			return Some(2);
		}
	};
	match restore(
		&secrets,
		Path::new(&file),
		&runtime,
		&container,
		&user,
		&database,
	) {
		Ok(sealed) => {
			eprintln!("restored");
			if sealed.opened < sealed.found {
				eprintln!(
					"warning: {} of {} sealed values sampled from the dump do not open with AGE_SECRET_KEY; the instance cannot read those secrets until the identity that sealed them is added",
					sealed.found - sealed.opened,
					sealed.found
				);
			}
			Some(0)
		}
		Err(e) => {
			eprintln!("{e}");
			Some(1)
		}
	}
}

#[cfg(test)]
mod tests {
	use std::fmt::Write as _;
	use std::io::Write;
	use std::os::unix::fs::PermissionsExt;
	use std::path::{Path, PathBuf};

	use crypto::age::{SecretBox, generate_identity};
	use flate2::Compression;
	use flate2::write::GzEncoder;

	use super::{Sealed, restore};

	const SQL: &str = "DROP TABLE IF EXISTS users;\nCREATE TABLE users (id bigint);\n";

	fn gzip(sql: &str) -> Vec<u8> {
		let mut gz = GzEncoder::new(Vec::new(), Compression::default());
		gz.write_all(sql.as_bytes()).unwrap();
		gz.finish().unwrap()
	}

	#[allow(
		deprecated,
		reason = "the recipient string of a post-quantum key parses as this"
	)]
	fn seal(secrets: &SecretBox, bytes: &[u8]) -> Vec<u8> {
		let recipient: age::pq::Recipient = secrets.recipient().parse().unwrap();
		age::encrypt(&recipient, bytes).unwrap()
	}

	/// A directory with the dump file, and a stand-in for `podman` that records that it ran
	/// and what `psql` would have been given.
	struct Rig {
		dir: tempfile::TempDir,
		runtime: PathBuf,
	}

	impl Rig {
		fn new() -> Self {
			let dir = tempfile::tempdir().unwrap();
			let runtime = dir.path().join("fake-podman");
			let script = format!(
				"#!/bin/sh\ntouch '{0}/ran'\ncat > '{0}/stdin'\n",
				dir.path().display()
			);
			std::fs::write(&runtime, script).unwrap();
			std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o755)).unwrap();
			Self { dir, runtime }
		}

		fn dump(&self, bytes: &[u8]) -> PathBuf {
			let path = self.dir.path().join("dump.sql.gz.age");
			std::fs::write(&path, bytes).unwrap();
			path
		}

		fn run(&self, secrets: &SecretBox, file: &Path) -> Result<Sealed, String> {
			restore(
				secrets,
				file,
				self.runtime.to_str().unwrap(),
				"db",
				"postgres",
				"podkit",
			)
		}

		fn ran(&self) -> bool {
			self.dir.path().join("ran").exists()
		}
	}

	fn secrets() -> SecretBox {
		SecretBox::from_identity_str(&generate_identity()).unwrap()
	}

	#[test]
	fn an_intact_dump_reaches_psql_as_plain_sql() {
		let secrets = secrets();
		let rig = Rig::new();
		let file = rig.dump(&seal(&secrets, &gzip(SQL)));
		let report = rig.run(&secrets, &file).unwrap();
		assert_eq!(
			report,
			Sealed {
				found: 0,
				opened: 0
			}
		);
		assert_eq!(
			std::fs::read_to_string(rig.dir.path().join("stdin")).unwrap(),
			SQL
		);
	}

	#[test]
	fn a_dump_cut_short_is_refused_before_psql_starts() {
		let secrets = secrets();
		let rig = Rig::new();
		let sealed = seal(&secrets, &gzip(SQL));
		let file = rig.dump(&sealed[..sealed.len() - 10]);
		let err = rig.run(&secrets, &file).unwrap_err();
		assert!(err.contains("nothing was restored"), "{err}");
		assert!(!rig.ran(), "psql must not run on a truncated dump");
	}

	#[test]
	fn a_gzip_stream_cut_short_inside_a_valid_age_file_is_refused_before_psql_starts() {
		let secrets = secrets();
		let rig = Rig::new();
		let gz = gzip(SQL);
		let file = rig.dump(&seal(&secrets, &gz[..gz.len() - 8]));
		let err = rig.run(&secrets, &file).unwrap_err();
		assert!(err.contains("nothing was restored"), "{err}");
		assert!(!rig.ran(), "psql must not run on a cut gzip stream");
	}

	#[test]
	fn another_key_is_refused_before_psql_starts() {
		let rig = Rig::new();
		let file = rig.dump(&seal(&secrets(), &gzip(SQL)));
		let err = rig.run(&secrets(), &file).unwrap_err();
		assert!(err.contains("AGE_SECRET_KEY"), "{err}");
		assert!(!rig.ran(), "psql must not run with the wrong key");
	}

	fn hex(bytes: &[u8]) -> String {
		bytes.iter().fold(String::new(), |mut hex, byte| {
			let _ = write!(hex, "{byte:02x}");
			hex
		})
	}

	/// A `COPY` block like `pg_dump` writes it, `bytea` as `\\x<hex>`, with one value that is not
	/// an age file (a checksum).
	fn copy_with(values: &[Vec<u8>]) -> String {
		let mut sql =
			String::from("COPY public.backup_targets (id, secret_access_key) FROM stdin;\n");
		for (i, value) in values.iter().enumerate() {
			let _ = writeln!(sql, "{i}\t\\\\x{}", hex(value));
		}
		sql += "99\t\\\\xdeadbeefdeadbeef\n\\.\n";
		sql
	}

	#[test]
	fn sealed_values_that_open_are_counted_and_the_dump_restored() {
		let secrets = secrets();
		let rig = Rig::new();
		let sql = copy_with(&[
			secrets.encrypt("one").unwrap(),
			secrets.encrypt("two").unwrap(),
		]);
		let file = rig.dump(&seal(&secrets, &gzip(&sql)));
		let report = rig.run(&secrets, &file).unwrap();
		assert_eq!(
			report,
			Sealed {
				found: 2,
				opened: 2
			},
			"the checksum is not a sealed value"
		);
		assert_eq!(
			std::fs::read_to_string(rig.dir.path().join("stdin")).unwrap(),
			sql
		);
	}

	#[test]
	fn secrets_sealed_to_a_key_the_file_does_not_need_are_refused_before_psql_starts() {
		let old_id = generate_identity();
		let new_id = generate_identity();
		let old = SecretBox::from_identity_str(&old_id).unwrap();
		let new = SecretBox::from_identity_str(&new_id).unwrap();
		let rig = Rig::new();
		// After a rotation: the file is sealed to the new key, the secrets inside to the old one.
		let sql = copy_with(&[old.encrypt("one").unwrap(), old.encrypt("two").unwrap()]);
		let file = rig.dump(&seal(&new, &gzip(&sql)));

		let err = rig.run(&new, &file).unwrap_err();
		assert!(err.contains("none of the 2 sealed values"), "{err}");
		assert!(err.contains("Nothing was restored"), "{err}");
		assert!(!rig.ran(), "psql must not run when no secret would open");

		let both = SecretBox::from_identity_str(&format!("{new_id} {old_id}")).unwrap();
		let report = rig.run(&both, &file).unwrap();
		assert_eq!(
			report,
			Sealed {
				found: 2,
				opened: 2
			}
		);
		assert!(rig.ran());
	}

	#[test]
	fn a_sealed_value_that_is_not_text_still_counts_as_opened() {
		let secrets = secrets();
		let rig = Rig::new();
		// Not UTF-8, so `SecretBox::decrypt` would refuse it; the key does open it.
		let binary = seal(&secrets, &[0xff, 0xfe, 0x00, 0x80]);
		let sql = copy_with(&[binary, secrets.encrypt("text").unwrap()]);
		let file = rig.dump(&seal(&secrets, &gzip(&sql)));
		let report = rig.run(&secrets, &file).unwrap();
		assert_eq!(
			report,
			Sealed {
				found: 2,
				opened: 2
			}
		);
	}

	#[test]
	fn a_dump_with_some_secrets_that_open_is_restored_and_says_how_many() {
		let old = secrets();
		let new = secrets();
		let rig = Rig::new();
		let sql = copy_with(&[new.encrypt("one").unwrap(), old.encrypt("two").unwrap()]);
		let file = rig.dump(&seal(&new, &gzip(&sql)));
		let report = rig.run(&new, &file).unwrap();
		assert_eq!(
			report,
			Sealed {
				found: 2,
				opened: 1
			}
		);
		assert!(rig.ran(), "what can be recovered is restored");
	}
}
