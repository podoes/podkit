//! The files of a project bundle on this server: a dump or an archive the control plane
//! reads out, or one it sends in to be restored.
//!
//! A sent file is measured as it lands, so a gzip that inflates past what it declared is
//! refused before anything reads it into a volume or a database.

use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use proto::Event;
use proto::bundle::{RestoreStagedDatabase, RestoreStagedVolume, StagedFile};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;

use crate::Ctx;
use crate::backup::{TempFile, backups_dir, create_private_file, hex};

/// The staged file `path` names, when it is one of the files in the backup directory.
///
/// # Errors
/// The path leads anywhere else.
pub fn staged(ctx: &Ctx, path: &str) -> Result<PathBuf, String> {
	let backups = ctx.data_dir.join("backups");
	let path = PathBuf::from(path);
	let inside =
		path.starts_with(&backups) && !path.components().any(|c| matches!(c, Component::ParentDir));
	if inside {
		Ok(path)
	} else {
		Err("refusing a file outside the backup directory".to_owned())
	}
}

/// Marks a staged file as in use, so the sweep of old files leaves it for another day.
pub fn touch(path: &Path) {
	// A failure only means the sweep goes by when the file was written.
	let _ = std::fs::File::open(path).and_then(|f| f.set_modified(std::time::SystemTime::now()));
}

/// Size, checksum and inflated size of a gzip file, refusing one that inflates past
/// `max_raw`.
///
/// # Errors
/// The file cannot be read, is not gzip, or inflates past the limit.
pub fn measure(path: &Path, max_raw: u64) -> io::Result<StagedFile> {
	struct Hashed<R>(R, Sha256, u64);
	impl<R: Read> Read for Hashed<R> {
		fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
			let n = self.0.read(buf)?;
			self.1.update(&buf[..n]);
			self.2 += n as u64;
			Ok(n)
		}
	}
	let mut file = Hashed(std::fs::File::open(path)?, Sha256::new(), 0);
	let mut gz = flate2::bufread::MultiGzDecoder::new(io::BufReader::new(&mut file));
	let mut buf = vec![0u8; 64 * 1024];
	let mut raw = 0u64;
	loop {
		let n = gz.read(&mut buf)?;
		if n == 0 {
			break;
		}
		raw += n as u64;
		if raw > max_raw {
			return Err(io::Error::new(
				io::ErrorKind::InvalidData,
				"the file inflates to more than the bundle declares",
			));
		}
	}
	drop(gz);
	// The decoder's buffer may stop short of the end; the checksum covers every byte.
	io::copy(&mut file, &mut io::sink())?;
	Ok(StagedFile {
		path: path.to_string_lossy().into_owned(),
		size: file.2,
		sha256: hex(&file.1.finalize()),
		raw_bytes: raw,
	})
}

/// Writes `body` to a new staged file of at most `max_size` bytes and measures it. The
/// file is gone again when anything fails.
///
/// # Errors
/// The body breaks off, is too large, or is not a gzip within `max_raw`.
pub async fn receive<E: std::fmt::Display>(
	ctx: &Ctx,
	name: &str,
	max_size: u64,
	max_raw: u64,
	mut body: impl Stream<Item = Result<Bytes, E>> + Unpin,
) -> Result<StagedFile, String> {
	if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
		return Err("invalid staged file name".to_owned());
	}
	let guard = TempFile::new(backups_dir(ctx).await?.join(format!("bundle-{name}")));
	let mut file = create_private_file(&guard.path).await?;
	let mut size = 0u64;
	while let Some(chunk) = body.next().await {
		let chunk = chunk.map_err(|e| format!("the upload broke off: {e}"))?;
		size += chunk.len() as u64;
		if size > max_size {
			return Err("the file is larger than the bundle declares".to_owned());
		}
		file.write_all(&chunk)
			.await
			.map_err(|e| format!("write staged file: {e}"))?;
	}
	file.flush()
		.await
		.map_err(|e| format!("write staged file: {e}"))?;
	let path = guard.path.clone();
	let measured = tokio::task::spawn_blocking(move || measure(&path, max_raw))
		.await
		.map_err(|e| format!("measure task failed: {e}"))?
		.map_err(|e| e.to_string())?;
	guard.keep();
	Ok(measured)
}

/// Writes a staged volume archive into its volume, emptied first.
pub async fn restore_volume(ctx: Arc<Ctx>, req: RestoreStagedVolume, tx: mpsc::Sender<Event>) {
	let event = match async {
		let path = staged(&ctx, &req.path)?;
		touch(&path);
		crate::volume_backup::extract(&ctx, &path, &req.volume, true, &tx).await
	}
	.await
	{
		Ok(()) => Event::Done,
		Err(message) => Event::Failed { message },
	};
	let _ = tx.send(event).await;
}

/// Feeds a staged dump to the database in its container.
pub async fn restore_database(ctx: Arc<Ctx>, req: RestoreStagedDatabase, tx: mpsc::Sender<Event>) {
	let event = match async {
		let path = staged(&ctx, &req.path)?;
		touch(&path);
		let cmd = req
			.engine
			.bundle_restore_cmd()
			.ok_or("redis restores are not supported")?;
		crate::backup::restore_from(
			&ctx,
			&req.container,
			cmd,
			crate::backup::DumpSource::File(&path),
			&tx,
		)
		.await
	}
	.await
	{
		Ok(()) => Event::Done,
		Err(message) => Event::Failed { message },
	};
	let _ = tx.send(event).await;
}

#[cfg(test)]
mod tests {
	use std::io::Write as _;

	use super::*;

	#[test]
	fn bundle_a_file_that_inflates_past_what_it_declared_is_refused() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("f.gz");
		let mut gz = flate2::write::GzEncoder::new(
			std::fs::File::create(&path).unwrap(),
			flate2::Compression::default(),
		);
		gz.write_all(&vec![0; 100_000]).unwrap();
		gz.finish().unwrap();

		assert_eq!(measure(&path, 100_000).unwrap().raw_bytes, 100_000);
		let refused = measure(&path, 99_999).unwrap_err().to_string();
		assert!(refused.contains("inflates to more"), "{refused}");
	}
}
