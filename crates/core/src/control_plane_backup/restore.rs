//! `podkit restore-control-plane`: puts a control plane dump back into a Postgres container.
//! It runs without the server, which cannot start against an empty database, and reads the key
//! from `AGE_SECRET_KEY`. Download the object from the bucket first; the page lists its key.

use std::fs::File;
use std::io::{self, Seek};
use std::path::Path;
use std::process::{Command, Stdio};

use crypto::age::SecretBox;
use flate2::read::GzDecoder;

const USAGE: &str = "usage: podkit restore-control-plane --file <dump.sql.gz.age> --container <name> --user <role> --database <name> [--runtime podman]\n\
The key is read from AGE_SECRET_KEY. A dump that cannot be read to its end is refused before anything is changed.";

/// Decrypts and gunzips `file`, then feeds the result to `psql` inside `container` as one
/// transaction.
///
/// The whole dump is read first, into an anonymous temp file, because only the end of it says
/// whether it is intact (age's last chunk, gzip's CRC). Feeding `psql` while reading would let a
/// truncated file commit: stopping the `podman exec` client closes `psql`'s input, and `psql`
/// then commits what it has, after `--clean` has already dropped tables.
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
) -> Result<(), String> {
	let input = File::open(file).map_err(|e| format!("cannot open {}: {e}", file.display()))?;
	let decrypted = secrets.decrypt_reader(input).map_err(|e| {
		format!("{e}: is AGE_SECRET_KEY the key this instance had when the backup was taken?")
	})?;
	let mut sql = tempfile::tempfile().map_err(|e| format!("cannot create a temp file: {e}"))?;
	io::copy(&mut GzDecoder::new(decrypted), &mut sql)
		.map_err(|e| format!("the dump could not be read to its end, nothing was restored: {e}"))?;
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
		Ok(())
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
		Ok(()) => {
			eprintln!("restored");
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
	use std::io::Write;
	use std::os::unix::fs::PermissionsExt;
	use std::path::{Path, PathBuf};

	use crypto::age::{SecretBox, generate_identity};
	use flate2::Compression;
	use flate2::write::GzEncoder;

	use super::restore;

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

		fn run(&self, secrets: &SecretBox, file: &Path) -> Result<(), String> {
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
		rig.run(&secrets, &file).unwrap();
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
}
