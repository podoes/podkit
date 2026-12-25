//! The bundle on the wire: an age-encrypted tar, written and read as a stream.
//!
//! In order: `bundle.json` (the [`Manifest`]), `podkit.toml`, `secrets.toml`, then
//! `data/0`, `data/1`, … as the manifest lists them. The manifest declares the size and
//! SHA-256 of everything after it.
//!
//! Reading one is reading hostile input. Nothing in it names a file: the reader expects
//! exactly the next entry, a regular file of exactly the declared size, and refuses
//! anything else (another name, a link, a directory, an extension header, a missing or a
//! trailing entry).

use std::io::{self, Read, Write};

use age::secrecy::SecretString;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const FORMAT: &str = "podkit-bundle";
pub const VERSION: u32 = 1;

/// The manifest and each text file.
const MAX_TEXT: u64 = 8 << 20;
const MAX_DATA: usize = 512;
/// What the agent refuses to archive past: a volume (compressed), and a dump.
const MAX_VOLUME: u64 = 1 << 40;
const MAX_DUMP: u64 = 5 << 30;
/// scrypt's cost as `2^n`: 256 MiB to open. A bundle that asks for more is refused, so a
/// hostile one cannot make the control plane allocate gigabytes.
const WORK_FACTOR: u8 = if cfg!(test) { 2 } else { 18 };
const BLOCK: usize = 512;
/// Held while a passphrase's key is derived: each derivation takes [`WORK_FACTOR`]'s memory,
/// and any number of requests may ask for one at once.
pub(super) static DERIVING: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn deriving() -> std::sync::MutexGuard<'static, ()> {
	DERIVING
		.lock()
		.unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// One piece of data, named as the `podkit.toml` of the bundle names it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum DataRef {
	/// A volume of the environment's `volumes`.
	Volume { environment: String, name: String },
	/// A volume an application made for itself, by where it mounts it.
	AppVolume {
		environment: String,
		app: String,
		path: String,
	},
	/// The dump of a database.
	Database { environment: String, name: String },
	/// A volume of a stack's compose file.
	StackVolume {
		environment: String,
		stack: String,
		volume: String,
	},
}

impl DataRef {
	/// How a person is told which data it is.
	#[must_use]
	pub fn describe(&self) -> String {
		match self {
			Self::Volume { environment, name } => format!("volume {environment}/{name}"),
			Self::AppVolume {
				environment,
				app,
				path,
			} => format!("volume {path} of {environment}/{app}"),
			Self::Database { environment, name } => format!("database {environment}/{name}"),
			Self::StackVolume {
				environment,
				stack,
				volume,
			} => format!("volume {volume} of stack {environment}/{stack}"),
		}
	}
}

/// The size and checksum of one entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
	pub size: u64,
	/// Hex SHA-256.
	pub sha256: String,
}

impl Entry {
	#[must_use]
	pub fn of(bytes: &[u8]) -> Self {
		Self {
			size: bytes.len() as u64,
			sha256: hex(&Sha256::digest(bytes)),
		}
	}
}

/// A gzip archive or dump.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Data {
	pub what: DataRef,
	pub size: u64,
	pub sha256: String,
	/// What the gzip inflates to: the agent stops a file that inflates past it.
	pub raw_bytes: u64,
}

/// Something of the source project the bundle does not carry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", schemars(rename = "BundleFormatNote"))]
pub struct Note {
	pub what: String,
	pub name: String,
	pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
	pub format: String,
	pub version: u32,
	/// Random; how a second import knows it is the same bundle.
	pub bundle_id: String,
	/// The slug of the project.
	pub project: String,
	pub toml: Entry,
	pub secrets: Entry,
	pub data: Vec<Data>,
	#[serde(default)]
	pub left_out: Vec<Note>,
	#[serde(default)]
	pub warnings: Vec<String>,
}

/// Why a bundle was not opened or read.
#[derive(Debug, thiserror::Error)]
pub enum BundleError {
	#[error("cannot open the bundle: wrong passphrase or key, or not a podkit bundle")]
	Key,
	#[error("this key is not an age {0}")]
	BadKey(&'static str),
	#[error("the bundle is damaged or was not made by podkit: {0}")]
	Damaged(String),
	#[error("bundle version {0} is not one this podkit reads; update podkit")]
	Version(u32),
}

fn damaged(what: impl Into<String>) -> BundleError {
	BundleError::Damaged(what.into())
}

fn io_damaged(e: &io::Error) -> BundleError {
	damaged(format!("it ends early or cannot be read ({e})"))
}

#[must_use]
pub fn hex(bytes: &[u8]) -> String {
	use std::fmt::Write as _;
	bytes.iter().fold(String::new(), |mut out, b| {
		let _ = write!(out, "{b:02x}");
		out
	})
}

/// What a bundle is encrypted to.
pub enum Seal {
	Passphrase(SecretString),
	/// An `age1…` public key.
	Recipient(String),
}

impl Seal {
	/// # Errors
	/// An empty passphrase, or a recipient age cannot read.
	pub fn wrap<W: Write>(&self, out: W) -> Result<age::stream::StreamWriter<W>, BundleError> {
		let recipient: Box<dyn age::Recipient> = match self {
			Self::Passphrase(passphrase) => {
				let mut r = age::scrypt::Recipient::new(passphrase.clone());
				r.set_work_factor(WORK_FACTOR);
				Box::new(r)
			}
			Self::Recipient(key) => parse_recipient(key)?,
		};
		let _one_at_a_time = deriving();
		age::Encryptor::with_recipients(std::iter::once(recipient.as_ref()))
			.map_err(|_| BundleError::BadKey("recipient"))?
			.wrap_output(out)
			.map_err(|e| io_damaged(&e))
	}
}

/// # Errors
/// Not an `age1…` X25519 or post-quantum public key.
// A key made before the post-quantum ones still works.
#[allow(deprecated)]
pub fn parse_recipient(key: &str) -> Result<Box<dyn age::Recipient>, BundleError> {
	let key = key.trim();
	if let Ok(post_quantum) = key.parse::<age::pq::Recipient>() {
		return Ok(Box::new(post_quantum));
	}
	key.parse::<age::x25519::Recipient>()
		.map(|r| Box::new(r) as Box<dyn age::Recipient>)
		.map_err(|_| BundleError::BadKey("public key (age1…)"))
}

/// What opens it.
pub enum Key {
	Passphrase(SecretString),
	/// An `AGE-SECRET-KEY-…` identity.
	Identity(SecretString),
}

impl Key {
	fn identity(&self) -> Result<Box<dyn age::Identity>, BundleError> {
		use age::secrecy::ExposeSecret;
		match self {
			Self::Passphrase(passphrase) => {
				let mut identity = age::scrypt::Identity::new(passphrase.clone());
				identity.set_max_work_factor(WORK_FACTOR);
				Ok(Box::new(identity))
			}
			Self::Identity(key) => {
				let key = key.expose_secret().trim();
				if let Ok(post_quantum) = key.parse::<age::pq::Identity>() {
					return Ok(Box::new(post_quantum));
				}
				key.parse::<age::x25519::Identity>()
					.map(|i| Box::new(i) as Box<dyn age::Identity>)
					.map_err(|_| BundleError::BadKey("identity (AGE-SECRET-KEY-…)"))
			}
		}
	}
}

/// Appends one entry of `size` bytes from `data` to the tar stream.
///
/// # Errors
/// Writing fails, or `data` is not `size` bytes long.
pub fn append(out: &mut impl Write, name: &str, size: u64, data: impl Read) -> io::Result<()> {
	let mut header = tar::Header::new_gnu();
	header.set_path(name)?;
	header.set_size(size);
	header.set_mode(0o600);
	header.set_entry_type(tar::EntryType::Regular);
	header.set_cksum();
	out.write_all(header.as_bytes())?;
	let copied = io::copy(&mut data.take(size), out)?;
	if copied != size {
		return Err(io::Error::other(format!("{name} ended early")));
	}
	out.write_all(&[0; BLOCK][..padding(size)])
}

/// The two zero blocks that end a tar.
///
/// # Errors
/// Writing fails.
pub fn end(out: &mut impl Write) -> io::Result<()> {
	out.write_all(&[0; 2 * BLOCK])
}

fn padding(size: u64) -> usize {
	let over = usize::try_from(size % BLOCK as u64).unwrap_or_default();
	(BLOCK - over) % BLOCK
}

/// What comes before the data.
#[derive(Debug)]
pub struct Head {
	pub manifest: Manifest,
	pub toml: String,
	pub secrets: String,
}

/// What is read of a manifest first, so a newer one is named as such.
#[derive(Deserialize)]
struct Kind {
	format: String,
	version: u32,
}

/// Reads a bundle's plaintext in order.
pub struct Reader<R: Read> {
	input: R,
}

impl<R: Read> Reader<age::stream::StreamReader<R>> {
	/// Decrypts `input` with `key`.
	///
	/// # Errors
	/// The key does not open it.
	pub fn open(input: R, key: &Key) -> Result<Self, BundleError> {
		let identity = key.identity()?;
		// The header is read before the lock: a slow upload must not keep others waiting.
		let input = age::Decryptor::new(input).map_err(|_| BundleError::Key)?;
		let _one_at_a_time = deriving();
		let input = input
			.decrypt(std::iter::once(identity.as_ref()))
			.map_err(|_| BundleError::Key)?;
		Ok(Self { input })
	}
}

impl<R: Read> Reader<R> {
	fn exact(&mut self, buf: &mut [u8]) -> Result<(), BundleError> {
		self.input.read_exact(buf).map_err(|e| io_damaged(&e))
	}

	/// The header of the next entry, which must be a regular file called `name` of at
	/// most `max` bytes.
	fn header(&mut self, name: &str, max: u64) -> Result<u64, BundleError> {
		let mut block = [0u8; BLOCK];
		self.exact(&mut block)?;
		if block.iter().all(|&b| b == 0) {
			return Err(damaged(format!("{name} is missing")));
		}
		let header = tar::Header::from_byte_slice(&block);
		if header.path_bytes().as_ref() != name.as_bytes() {
			return Err(damaged(format!("expected {name}, found another entry")));
		}
		if header.entry_type() != tar::EntryType::Regular {
			return Err(damaged(format!("{name} is not a regular file")));
		}
		let size = header.size().map_err(|e| io_damaged(&e))?;
		if size > max {
			return Err(damaged(format!("{name} is larger than a bundle may hold")));
		}
		Ok(size)
	}

	/// Passes the `entry` of the next entry, called `name`, to `sink` chunk by chunk,
	/// then checks its checksum.
	///
	/// # Errors
	/// The entry is not the declared one, or `sink` refuses a chunk.
	pub fn entry<E: From<BundleError>>(
		&mut self,
		name: &str,
		entry: (u64, &str),
		mut sink: impl FnMut(&[u8]) -> Result<(), E>,
	) -> Result<(), E> {
		let (size, sha256) = entry;
		if self.header(name, size)? != size {
			return Err(damaged(format!("{name} is not the size the manifest says")).into());
		}
		let mut hasher = Sha256::new();
		let mut buf = vec![0u8; 64 * 1024];
		let mut left = size;
		while left > 0 {
			let n = usize::try_from(left).map_or(buf.len(), |l| l.min(buf.len()));
			self.exact(&mut buf[..n])?;
			hasher.update(&buf[..n]);
			sink(&buf[..n])?;
			left -= n as u64;
		}
		self.exact(&mut buf[..padding(size)])?;
		if hex(&hasher.finalize()) != sha256 {
			return Err(damaged(format!("{name} does not match its checksum")).into());
		}
		Ok(())
	}

	fn text(&mut self, name: &str, entry: &Entry) -> Result<String, BundleError> {
		if entry.size > MAX_TEXT {
			return Err(damaged(format!("{name} is larger than a bundle may hold")));
		}
		let mut out = Vec::new();
		self.entry(name, (entry.size, &entry.sha256), |chunk| {
			out.extend_from_slice(chunk);
			Ok::<_, BundleError>(())
		})?;
		String::from_utf8(out).map_err(|_| damaged(format!("{name} is not text")))
	}

	/// The manifest, the `podkit.toml` and the secrets.
	///
	/// # Errors
	/// Another format or version, or any entry that is not as declared.
	pub fn head(&mut self) -> Result<Head, BundleError> {
		let size = self.header("bundle.json", MAX_TEXT)?;
		let mut json = vec![0u8; usize::try_from(size).map_err(|_| damaged("bundle.json"))?];
		self.exact(&mut json)?;
		let mut pad = [0u8; BLOCK];
		self.exact(&mut pad[..padding(size)])?;

		let kind: Kind =
			serde_json::from_slice(&json).map_err(|_| damaged("bundle.json is not a manifest"))?;
		if kind.format != FORMAT {
			return Err(damaged("bundle.json is not a podkit manifest"));
		}
		if kind.version != VERSION {
			return Err(BundleError::Version(kind.version));
		}
		let manifest: Manifest = serde_json::from_slice(&json)
			.map_err(|e| damaged(format!("bundle.json is not a manifest: {e}")))?;
		check(&manifest)?;
		let toml = self.text("podkit.toml", &manifest.toml)?;
		let secrets = self.text("secrets.toml", &manifest.secrets)?;
		Ok(Head {
			manifest,
			toml,
			secrets,
		})
	}

	/// Nothing but the end of the tar is left. Reading to the last byte also makes age
	/// check that the bundle was not cut short.
	///
	/// # Errors
	/// Something follows.
	pub fn finish(&mut self) -> Result<(), BundleError> {
		let mut buf = [0u8; BLOCK];
		let mut total = 0u64;
		loop {
			let n = self.input.read(&mut buf).map_err(|e| io_damaged(&e))?;
			if n == 0 {
				break;
			}
			total += n as u64;
			// GNU tar pads to records of 20 blocks; anything longer is not an ending.
			if total > 40 * BLOCK as u64 || buf[..n].iter().any(|&b| b != 0) {
				return Err(damaged("it holds more than its manifest lists"));
			}
		}
		if total < 2 * BLOCK as u64 {
			return Err(damaged("it ends early"));
		}
		Ok(())
	}
}

fn check(manifest: &Manifest) -> Result<(), BundleError> {
	if manifest.data.len() > MAX_DATA {
		return Err(damaged("it lists too many data files"));
	}
	let mut seen = std::collections::BTreeSet::new();
	for data in &manifest.data {
		if !seen.insert(&data.what) {
			return Err(damaged(format!("{} is listed twice", data.what.describe())));
		}
		let max = match data.what {
			DataRef::Database { .. } => MAX_DUMP,
			_ => MAX_VOLUME,
		};
		if data.size > max {
			return Err(damaged(format!(
				"{} is larger than podkit backs up",
				data.what.describe()
			)));
		}
	}
	Ok(())
}
