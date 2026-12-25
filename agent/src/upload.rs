//! Unpacks the archive of `podkit up` into a build workspace. The archive is whatever a
//! caller sent, so nothing in it is trusted: only regular files, directories and symlinks that
//! stay inside the tree are taken, and how much it may hold is bounded before it is written.
//!
//! Files and directories are written first and links last, so no write ever goes through a
//! link the archive brought.

use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::ffi::OsStr;
use std::fs::{DirBuilder, OpenOptions};
use std::io::{self, BufReader, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use flate2::bufread::MultiGzDecoder;
use tar::EntryType;

/// Bytes of headers and long names read ahead of one entry.
const HEADER_BYTES: u64 = 128 * 1024;
/// Longest one unpack may take.
const DEADLINE: Duration = Duration::from_secs(600);
/// Links followed in one link's target before it is called a loop.
const MAX_HOPS: u32 = 40;
/// Longest path or link target taken, the kernel's own limit.
const MAX_PATH: usize = 4096;
/// Bytes of the paths and targets of all links: they are held in memory until the end.
const MAX_LINK_BYTES: usize = 16 << 20;

/// What an archive may hold.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
	/// Bytes of all files.
	pub bytes: u64,
	/// Files, links and directories, those that only a longer path names included.
	pub entries: u64,
	/// Time to unpack.
	pub deadline: Duration,
}

impl Default for Limits {
	fn default() -> Self {
		Self {
			bytes: proto::upload::MAX_UNPACKED_BYTES,
			entries: proto::upload::MAX_ENTRIES,
			deadline: DEADLINE,
		}
	}
}

/// Why an archive was refused.
#[derive(Debug, thiserror::Error)]
pub enum Refused {
	/// A name with `..`.
	#[error("the archive has a path that leaves the directory: {0}")]
	Traversal(String),
	/// A name starting with `/`.
	#[error("the archive has an absolute path: {0}")]
	Absolute(String),
	/// A link pointing outside the tree.
	#[error("the archive has a link that leads outside the directory: {0}")]
	Link(String),
	/// A device node, pipe, hard link or other entry that is not a file, directory or link.
	#[error("the archive has an entry that is not a file, directory or symlink: {0}")]
	Special(String),
	/// A setuid or setgid bit.
	#[error("the archive has a setuid or setgid file: {0}")]
	SetId(String),
	/// Two entries for one path, or a file under a link.
	#[error("the archive has two entries for one path: {0}")]
	Duplicate(String),
	/// More entries than [`Limits::entries`].
	#[error("the archive has more than {0} files")]
	TooMany(u64),
	/// More bytes than [`Limits::bytes`].
	#[error("the archive unpacks to more than {0} MB")]
	TooBig(u64),
	/// Longer than [`Limits::deadline`].
	#[error("unpacking the archive took too long")]
	Slow,
	/// Not a gzip of a tar, or a header too large.
	#[error("the archive cannot be read: {0}")]
	Corrupt(io::Error),
	/// The workspace could not be written.
	#[error("cannot write the archive's files: {0}")]
	Write(io::Error),
}

/// Reads at most `budget` more bytes, and nothing after `deadline`.
struct Budgeted<R> {
	inner: R,
	budget: Rc<Cell<u64>>,
	deadline: Instant,
}

impl<R: Read> Read for Budgeted<R> {
	fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
		if Instant::now() > self.deadline {
			return Err(io::ErrorKind::TimedOut.into());
		}
		let left = self.budget.get();
		if left == 0 {
			return Err(io::Error::other("an entry's headers are too large"));
		}
		let take = usize::try_from(left).map_or(buf.len(), |l| l.min(buf.len()));
		let n = self.inner.read(&mut buf[..take])?;
		self.budget.set(left - n as u64);
		Ok(n)
	}
}

fn corrupt(e: io::Error) -> Refused {
	if e.kind() == io::ErrorKind::TimedOut {
		Refused::Slow
	} else {
		Refused::Corrupt(e)
	}
}

/// The relative path `name` means, `None` for the root itself.
fn inside(name: &[u8]) -> Result<Option<PathBuf>, Refused> {
	let path = Path::new(OsStr::from_bytes(name));
	let mut out = PathBuf::new();
	for part in path.components() {
		match part {
			Component::Normal(p) => out.push(p),
			Component::CurDir => {}
			Component::ParentDir => return Err(Refused::Traversal(show(path))),
			Component::RootDir | Component::Prefix(_) => return Err(Refused::Absolute(show(path))),
		}
	}
	Ok((!out.as_os_str().is_empty()).then_some(out))
}

fn show(path: &Path) -> String {
	path.to_string_lossy().chars().take(200).collect()
}

fn write_error(path: &Path, e: io::Error) -> Refused {
	match e.kind() {
		io::ErrorKind::AlreadyExists | io::ErrorKind::NotADirectory => {
			Refused::Duplicate(show(path))
		}
		_ => Refused::Write(e),
	}
}

/// Makes `name` and the directories above it in `root`, each counted against the entries.
fn make_dirs(root: &Path, name: &Path, count: &mut u64, limit: u64) -> Result<(), Refused> {
	let mut at = root.to_path_buf();
	for part in name {
		at.push(part);
		match DirBuilder::new().mode(0o755).create(&at) {
			Ok(()) => {
				*count += 1;
				if *count > limit {
					return Err(Refused::TooMany(limit));
				}
			}
			// Links are made last, but one of them can stand here by then.
			Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
				if !std::fs::symlink_metadata(&at)
					.map_err(Refused::Write)?
					.is_dir()
				{
					return Err(Refused::Duplicate(show(name)));
				}
			}
			Err(e) => return Err(write_error(name, e)),
		}
	}
	Ok(())
}

fn check_length(name: &[u8]) -> Result<(), Refused> {
	if name.len() > MAX_PATH {
		return Err(Refused::Corrupt(io::Error::other("a path is too long")));
	}
	Ok(())
}

/// Unpacks the gzipped tar `archive` into `root`, which must be empty.
///
/// # Errors
/// [`Refused`]; what was already written stays in `root`, which the caller removes.
pub fn unpack(archive: &Path, root: &Path, limits: Limits) -> Result<(), Refused> {
	let file = std::fs::File::open(archive).map_err(Refused::Write)?;
	let budget = Rc::new(Cell::new(HEADER_BYTES));
	let deadline = Instant::now() + limits.deadline;
	let mut tar = tar::Archive::new(Budgeted {
		inner: MultiGzDecoder::new(BufReader::new(file)),
		budget: budget.clone(),
		deadline,
	});
	DirBuilder::new()
		.recursive(true)
		.mode(0o755)
		.create(root)
		.map_err(Refused::Write)?;
	let mut links = HashMap::new();
	let (mut count, mut bytes, mut link_bytes) = (0u64, 0u64, 0usize);
	let mut entries = tar.entries().map_err(corrupt)?;
	loop {
		budget.set(HEADER_BYTES);
		let Some(entry) = entries.next() else { break };
		let mut entry = entry.map_err(corrupt)?;
		let kind = entry.header().entry_type();
		if kind == EntryType::XGlobalHeader {
			continue;
		}
		count += 1;
		if count > limits.entries {
			return Err(Refused::TooMany(limits.entries));
		}
		let name = entry.path_bytes();
		check_length(&name)?;
		let Some(path) = inside(&name)? else {
			continue;
		};
		if entry.header().mode().map_err(corrupt)? & 0o6000 != 0 {
			return Err(Refused::SetId(show(&path)));
		}
		let target = root.join(&path);
		match kind {
			EntryType::Directory => make_dirs(root, &path, &mut count, limits.entries)?,
			EntryType::Regular | EntryType::Continuous => {
				let size = entry.size();
				bytes = bytes.saturating_add(size);
				if bytes > limits.bytes {
					return Err(Refused::TooBig(limits.bytes >> 20));
				}
				let above = path.parent().unwrap_or(Path::new(""));
				make_dirs(root, above, &mut count, limits.entries)?;
				let executable = entry.header().mode().map_err(corrupt)? & 0o111 != 0;
				let mut out = OpenOptions::new()
					.write(true)
					.create_new(true)
					.mode(if executable { 0o755 } else { 0o644 })
					.open(&target)
					.map_err(|e| write_error(&path, e))?;
				// The entry and its padding are all the decoder may be asked for now.
				budget.set(size.saturating_add(1024));
				let copied = io::copy(&mut entry, &mut out).map_err(corrupt)?;
				if copied != size {
					return Err(corrupt(io::ErrorKind::UnexpectedEof.into()));
				}
			}
			EntryType::Symlink => {
				let to = entry
					.link_name_bytes()
					.ok_or_else(|| Refused::Link(show(&path)))?;
				check_length(&to)?;
				link_bytes += to.len() + path.as_os_str().len();
				if link_bytes > MAX_LINK_BYTES {
					return Err(Refused::Corrupt(io::Error::other("it has too many links")));
				}
				let to = PathBuf::from(OsStr::from_bytes(&to));
				if links.insert(path.clone(), to).is_some() {
					return Err(Refused::Duplicate(show(&path)));
				}
			}
			_ => return Err(Refused::Special(show(&path))),
		}
	}
	link(root, &links, &mut count, limits.entries, deadline)
}

/// Makes the links, after checking that none is under another and none leads out of the tree.
fn link(
	root: &Path,
	links: &HashMap<PathBuf, PathBuf>,
	count: &mut u64,
	limit: u64,
	deadline: Instant,
) -> Result<(), Refused> {
	for (path, to) in links {
		if Instant::now() > deadline {
			return Err(Refused::Slow);
		}
		if path.ancestors().skip(1).any(|a| links.contains_key(a)) {
			return Err(Refused::Duplicate(show(path)));
		}
		if !stays_inside(links, path, to) {
			return Err(Refused::Link(show(path)));
		}
	}
	for (path, to) in links {
		let at = root.join(path);
		make_dirs(root, path.parent().unwrap_or(Path::new("")), count, limit)?;
		std::os::unix::fs::symlink(to, &at).map_err(|e| write_error(path, e))?;
	}
	Ok(())
}

/// Whether following the link at `path` to `to`, through every other link of the archive,
/// never steps above the root.
fn stays_inside(links: &HashMap<PathBuf, PathBuf>, path: &Path, to: &Path) -> bool {
	let mut at = path.parent().map(Path::to_path_buf).unwrap_or_default();
	let mut todo: VecDeque<Component<'_>> = to.components().collect();
	let mut hops = 0;
	while let Some(part) = todo.pop_front() {
		match part {
			Component::CurDir => {}
			Component::ParentDir => {
				if !at.pop() {
					return false;
				}
			}
			Component::Normal(name) => {
				at.push(name);
				if let Some(next) = links.get(&at) {
					hops += 1;
					if hops > MAX_HOPS {
						return false;
					}
					at.pop();
					for part in next.components().rev() {
						todo.push_front(part);
					}
				}
			}
			Component::RootDir | Component::Prefix(_) => return false,
		}
	}
	true
}

#[cfg(test)]
mod tests {
	use std::io::Write as _;
	use std::os::unix::fs::PermissionsExt;

	use super::*;

	enum Put<'a> {
		File(&'a str, &'a [u8], u32),
		Dir(&'a str),
		Link(&'a str, &'a str),
		Device(&'a str),
	}

	/// A header with `name` as it is, which the builder's own setters would refuse.
	fn header(name: &str, kind: EntryType, size: u64, mode: u32) -> tar::Header {
		let mut h = tar::Header::new_gnu();
		h.set_entry_type(kind);
		h.set_size(size);
		h.set_mode(mode);
		let raw = &mut h.as_gnu_mut().unwrap().name;
		raw[..name.len()].copy_from_slice(name.as_bytes());
		h
	}

	fn archive(dir: &Path, puts: &[Put<'_>]) -> PathBuf {
		let out = dir.join("a.tar.gz");
		let gz = flate2::write::GzEncoder::new(
			std::fs::File::create(&out).unwrap(),
			flate2::Compression::fast(),
		);
		let mut tar = tar::Builder::new(gz);
		for put in puts {
			let (mut h, data): (tar::Header, &[u8]) = match put {
				Put::File(name, data, mode) => (
					header(name, EntryType::Regular, data.len() as u64, *mode),
					data,
				),
				Put::Dir(name) => (header(name, EntryType::Directory, 0, 0o755), &[]),
				Put::Link(name, to) => {
					let mut h = header(name, EntryType::Symlink, 0, 0o777);
					let raw = &mut h.as_gnu_mut().unwrap().linkname;
					raw[..to.len()].copy_from_slice(to.as_bytes());
					(h, &[])
				}
				Put::Device(name) => (header(name, EntryType::Char, 0, 0o644), &[]),
			};
			h.set_cksum();
			tar.append(&h, data).unwrap();
		}
		tar.into_inner().unwrap().finish().unwrap().flush().unwrap();
		out
	}

	fn limits() -> Limits {
		Limits {
			bytes: 1000,
			entries: 5,
			deadline: Duration::from_secs(60),
		}
	}

	/// Unpacks into `<tmp>/root`; what is left beside it must be nothing but the archive.
	fn run(puts: &[Put<'_>]) -> (tempfile::TempDir, Result<(), Refused>) {
		let dir = tempfile::tempdir().unwrap();
		let got = unpack(
			&archive(dir.path(), puts),
			&dir.path().join("root"),
			limits(),
		);
		let mut left: Vec<_> = std::fs::read_dir(dir.path())
			.unwrap()
			.map(|e| e.unwrap().file_name())
			.collect();
		left.sort();
		assert_eq!(left, ["a.tar.gz", "root"], "something was written outside");
		(dir, got)
	}

	fn refused(puts: &[Put<'_>]) -> String {
		run(puts).1.unwrap_err().to_string()
	}

	#[test]
	fn a_tree_with_links_inside_it_unpacks() {
		let (dir, got) = run(&[
			Put::Dir("./src"),
			Put::File("src/run.sh", b"echo", 0o755),
			Put::File("Dockerfile", b"FROM x", 0o600),
			Put::Link("src/up", "../Dockerfile"),
		]);
		got.unwrap();
		let root = dir.path().join("root");
		assert_eq!(std::fs::read(root.join("src/up")).unwrap(), b"FROM x");
		let mode = |p: &str| {
			std::fs::metadata(root.join(p))
				.unwrap()
				.permissions()
				.mode()
				& 0o777
		};
		assert_eq!(mode("src/run.sh") & 0o100, 0o100);
		assert_eq!(mode("Dockerfile") & 0o111, 0);
	}

	#[test]
	fn long_names_and_relative_links_as_the_cli_writes_them_unpack() {
		let dir = tempfile::tempdir().unwrap();
		let out = dir.path().join("a.tar.gz");
		let gz = flate2::write::GzEncoder::new(
			std::fs::File::create(&out).unwrap(),
			flate2::Compression::fast(),
		);
		let mut tar = tar::Builder::new(gz);
		let long = format!("{}/{}", "d".repeat(150), "f".repeat(150));
		let mut file = tar::Header::new_gnu();
		file.set_size(2);
		file.set_mode(0o644);
		tar.append_data(&mut file, &long, &b"hi"[..]).unwrap();
		let mut link = tar::Header::new_gnu();
		link.set_entry_type(EntryType::Symlink);
		link.set_size(0);
		link.set_mode(0o777);
		tar.append_link(&mut link, "short", &long).unwrap();
		tar.into_inner().unwrap().finish().unwrap();

		let root = dir.path().join("root");
		unpack(&out, &root, limits()).unwrap();
		assert_eq!(std::fs::read(root.join("short")).unwrap(), b"hi");
	}

	#[test]
	fn directories_only_a_path_names_are_counted() {
		let why = refused(&[Put::File("a/b/c/d/e/f", b"x", 0o644)]);
		assert!(why.contains("more than 5 files"), "{why}");
	}

	#[test]
	fn a_link_target_too_long_for_the_kernel_is_not_kept() {
		let dir = tempfile::tempdir().unwrap();
		let out = dir.path().join("a.tar.gz");
		let gz = flate2::write::GzEncoder::new(
			std::fs::File::create(&out).unwrap(),
			flate2::Compression::fast(),
		);
		let mut tar = tar::Builder::new(gz);
		let mut link = tar::Header::new_gnu();
		link.set_entry_type(EntryType::Symlink);
		link.set_size(0);
		link.set_mode(0o777);
		tar.append_link(&mut link, "short", "d/".repeat(3000))
			.unwrap();
		tar.into_inner().unwrap().finish().unwrap();
		let why = unpack(&out, &dir.path().join("root"), limits())
			.unwrap_err()
			.to_string();
		assert!(why.contains("a path is too long"), "{why}");
	}

	#[test]
	fn a_traversing_path_is_refused() {
		let why = refused(&[Put::File("a/../../evil", b"x", 0o644)]);
		assert!(why.contains("leaves the directory"), "{why}");
	}

	#[test]
	fn an_absolute_path_is_refused() {
		let why = refused(&[Put::File("/tmp/evil", b"x", 0o644)]);
		assert!(why.contains("absolute path"), "{why}");
	}

	#[test]
	fn a_link_out_of_the_tree_is_refused_however_it_gets_there() {
		for puts in [
			vec![Put::Link("p", "/etc/passwd")],
			vec![Put::Link("a/p", "../../etc/passwd")],
			// `here` is the root, so `here/..` is above it although the text is not.
			vec![Put::Link("here", "."), Put::Link("p", "here/../x")],
			vec![Put::Link("p", "q"), Put::Link("q", "p")],
		] {
			let why = refused(&puts);
			assert!(why.contains("leads outside"), "{why}");
		}
	}

	#[test]
	fn a_file_is_never_written_through_a_link() {
		let why = refused(&[Put::Link("d", "sub"), Put::File("d/f", b"x", 0o644)]);
		assert!(why.contains("two entries"), "{why}");
	}

	#[test]
	fn a_second_file_for_a_path_is_refused() {
		let why = refused(&[Put::File("f", b"1", 0o644), Put::File("f", b"2", 0o644)]);
		assert!(why.contains("two entries"), "{why}");
	}

	#[test]
	fn a_device_is_refused() {
		let why = refused(&[Put::Device("null")]);
		assert!(why.contains("not a file, directory or symlink"), "{why}");
	}

	#[test]
	fn a_setuid_file_is_refused() {
		let why = refused(&[Put::File("su", b"x", 0o4755)]);
		assert!(why.contains("setuid"), "{why}");
	}

	#[test]
	fn more_files_than_the_limit_are_refused() {
		let puts: Vec<Put<'_>> = ["1", "2", "3", "4", "5", "6"]
			.into_iter()
			.map(Put::Dir)
			.collect();
		let why = refused(&puts);
		assert!(why.contains("more than 5 files"), "{why}");
	}

	#[test]
	fn more_bytes_than_the_limit_are_refused_before_they_are_written() {
		let big = [0u8; 600];
		let (dir, got) = run(&[Put::File("a", &big, 0o644), Put::File("b", &big, 0o644)]);
		let why = got.unwrap_err().to_string();
		assert!(why.contains("unpacks to more than"), "{why}");
		assert!(!dir.path().join("root/b").exists());
	}

	#[test]
	fn what_is_not_a_gzipped_tar_is_refused() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("a");
		std::fs::write(&path, b"not a gzip").unwrap();
		let why = unpack(&path, &dir.path().join("root"), limits())
			.unwrap_err()
			.to_string();
		assert!(why.contains("cannot be read"), "{why}");
	}

	#[test]
	fn an_unpack_past_its_deadline_is_stopped() {
		let dir = tempfile::tempdir().unwrap();
		let path = archive(dir.path(), &[Put::File("a", b"x", 0o644)]);
		let slow = Limits {
			deadline: Duration::ZERO,
			..limits()
		};
		let why = unpack(&path, &dir.path().join("root"), slow).unwrap_err();
		assert!(matches!(why, Refused::Slow), "{why}");
	}
}
