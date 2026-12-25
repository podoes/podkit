//! Postgres point-in-time recovery on the agent. The server holds the target's credentials, so
//! everything here moves bytes through presigned urls and runs inside the database's container.
//!
//! A PITR database archives its WAL into a spool volume mounted at [`SPOOL`]; [`wal_list`] and
//! [`wal_ship`] empty it into the target. [`base`] streams a `pg_basebackup` to the target.
//! [`restore`] and [`prepare`] rebuild a data volume from a base backup and the WAL that
//! followed it, set to stop at a time; [`wait_recovered`] waits for the server to get there.
//!
//! Each streaming entry point sends exactly one terminal event on `tx`.

use proto::names;
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bollard::container::LogOutput;
use bytes::Bytes;
use flate2::Compression;
use flate2::write::GzEncoder;
use futures_util::StreamExt;
use proto::{
	Event, PitrBaseRequest, PitrFinishRequest, PitrPlan, PitrRelaxRequest, PitrRestoreRequest,
	Stream, UploadRequest, WalList, WalSegment, WalShip, WalShipRequest, WalShipResult, WalShipped,
};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;

use crate::Ctx;
use crate::backup::{
	DumpSink, Exec, StderrLines, TempFile, backups_dir, body_prefix, create_private_file, download,
	drain_output, exec_sh, exit_code, exit_failure, forward_stderr, hex, http_error,
	next_restore_seq,
};
use crate::model_download::{ensure_image, valid_ref};
use crate::oneoff::OneOff;
use crate::podman::{ContainerSpec, Podman, summary_name};
use crate::volume_backup::helper_guard;

/// Where Postgres archives its WAL, inside the container.
pub const SPOOL: &str = "/wal-spool";
/// Where a recovering server reads its WAL from, inside the container.
pub const RESTORE_DIR: &str = "/wal-restore";
/// A WAL segment is 16 MiB unless the operator changed it; anything bigger is not one.
const MAX_SEGMENT_BYTES: usize = 512 << 20;
const MAX_LABEL_BYTES: u64 = 64 * 1024;
const POLL: Duration = Duration::from_secs(2);

/// Whether `name` is a file Postgres archives: a WAL segment, a backup label (`.backup`) or a
/// timeline history file. Also keeps odd input out of paths and shell commands.
#[must_use]
pub fn valid_wal_name(name: &str) -> bool {
	let hex = |s: &str, len: usize| {
		s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'A'..=b'F'))
	};
	match name.split_once('.') {
		None => hex(name, 24),
		Some((head, "history")) => hex(head, 8),
		Some((head, tail)) => {
			hex(head, 24)
				&& tail
					.strip_suffix(".backup")
					.is_some_and(|offset| hex(offset, 8))
		}
	}
}

/// Reads the spool listing: one `name unix-seconds` per line. Anything else, such as the
/// `.tmp` file being written, is left out.
#[must_use]
pub fn parse_wal_list(output: &str) -> Vec<WalSegment> {
	let mut segments: Vec<WalSegment> = output
		.lines()
		.filter_map(|line| {
			let (name, modified) = line.split_once(' ')?;
			Some(WalSegment {
				name: valid_wal_name(name).then(|| name.to_owned())?,
				modified: modified.trim().parse().ok()?,
			})
		})
		.collect();
	segments.sort_by(|a, b| a.name.cmp(&b.name));
	segments
}

/// The first WAL segment a restore from the backup needs: the `(file …)` of the label's
/// `START WAL LOCATION` line.
#[must_use]
pub fn parse_start_segment(label: &str) -> Option<String> {
	let line = label
		.lines()
		.find_map(|l| l.strip_prefix("START WAL LOCATION:"))?;
	let (_, rest) = line.split_once("(file ")?;
	let (name, _) = rest.split_once(')')?;
	valid_wal_name(name).then(|| name.to_owned())
}

fn valid_target_time(t: &str) -> bool {
	!t.is_empty()
		&& t.len() <= 40
		&& t.bytes()
			.all(|b| b.is_ascii_digit() || matches!(b, b' ' | b':' | b'.' | b'+' | b'-'))
}

/// The complete files in the spool of `container`.
///
/// # Errors
/// The exec fails or the spool is missing.
pub async fn wal_list(ctx: &Ctx, container: &str) -> Result<WalList, String> {
	let script = format!(
		r#"cd {SPOOL} || exit 3; for f in *; do [ -f "$f" ] && echo "$f $(stat -c %Y "$f")"; done; true"#
	);
	let (code, out) = ctx
		.podman()
		.exec_output(container, &["sh", "-c", &script])
		.await
		.map_err(|e| format!("listing the WAL spool of {container}: {e}"))?;
	if code != 0 {
		return Err(format!("listing the WAL spool exited with code {code}"));
	}
	Ok(WalList {
		segments: parse_wal_list(&out),
	})
}

fn gzip(raw: &[u8]) -> io::Result<Vec<u8>> {
	let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
	encoder.write_all(raw)?;
	encoder.finish()
}

/// Compresses, uploads and removes each segment. A segment that fails stays in the spool for
/// the next call; the others are not held back by it.
pub async fn wal_ship(ctx: &Ctx, container: &str, req: WalShipRequest) -> WalShipped {
	let mut results = Vec::with_capacity(req.segments.len());
	for segment in &req.segments {
		let error = ship_one(ctx, container, segment).await.err();
		results.push(WalShipResult {
			name: segment.name.clone(),
			error,
		});
	}
	WalShipped { results }
}

async fn ship_one(ctx: &Ctx, container: &str, segment: &WalShip) -> Result<(), String> {
	if !valid_wal_name(&segment.name) {
		return Err(format!("invalid segment name {:?}", segment.name));
	}
	let path = format!("{SPOOL}/{}", segment.name);
	let mut exec = exec_sh(&ctx.docker, container, format!("cat {path}"), false).await?;
	let mut raw = Vec::new();
	let mut stderr = StderrLines::default();
	while let Some(item) = exec.output.next().await {
		match item.map_err(|e| format!("exec stream: {e}"))? {
			LogOutput::StdOut { message } | LogOutput::Console { message } => {
				raw.extend_from_slice(&message);
				if raw.len() > MAX_SEGMENT_BYTES {
					return Err(format!(
						"{} is larger than {} MiB",
						segment.name,
						MAX_SEGMENT_BYTES >> 20
					));
				}
			}
			LogOutput::StdErr { message } => {
				stderr.push(&message);
			}
			LogOutput::StdIn { .. } => {}
		}
	}
	stderr.finish();
	let code = exit_code(&ctx.docker, &exec.id).await?;
	if code != 0 {
		return Err(exit_failure("reading the segment", code, &stderr));
	}

	let compressed = tokio::task::spawn_blocking(move || gzip(&raw))
		.await
		.map_err(|e| format!("compress task failed: {e}"))?
		.map_err(|e| format!("compress: {e}"))?;
	// Content-Length is required: S3 rejects chunked PUTs.
	let resp = ctx
		.http
		.put(&segment.url)
		.header(reqwest::header::CONTENT_LENGTH, compressed.len())
		.body(compressed)
		.send()
		.await
		.map_err(|e| format!("S3 upload failed: {}", http_error(e)))?;
	let status = resp.status();
	if !status.is_success() {
		return Err(format!(
			"S3 upload failed: {status} {}",
			body_prefix(resp).await
		));
	}

	let (code, _) = ctx
		.podman()
		.exec_output(container, &["rm", "-f", &path])
		.await
		.map_err(|e| format!("removing {} from the spool: {e}", segment.name))?;
	if code == 0 {
		Ok(())
	} else {
		Err(format!(
			"removing {} from the spool exited with code {code}",
			segment.name
		))
	}
}

// --- base backup ---

struct ChunkReader {
	rx: mpsc::Receiver<Bytes>,
	current: Bytes,
}

impl Read for ChunkReader {
	fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
		while self.current.is_empty() {
			match self.rx.blocking_recv() {
				Some(chunk) => self.current = chunk,
				None => return Ok(0),
			}
		}
		let n = buf.len().min(self.current.len());
		buf[..n].copy_from_slice(&self.current[..n]);
		bytes::Buf::advance(&mut self.current, n);
		Ok(n)
	}
}

/// Passes what is read on to `out`.
struct Tee<R, W> {
	inner: R,
	out: W,
}

impl<R: Read, W: Write> Read for Tee<R, W> {
	fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
		let n = self.inner.read(buf)?;
		self.out.write_all(&buf[..n])?;
		Ok(n)
	}
}

/// What [`write_base`] found: the compressed file's size and SHA-256, and the first WAL
/// segment of the backup, when the tar had a readable `backup_label`.
type BaseWritten = (u64, String, Option<String>);

/// Gzips the tar chunks arriving on `rx` into `file`, hashing the result, and reads the
/// start segment out of the tar's `backup_label` on the way.
fn write_base(file: std::fs::File, rx: mpsc::Receiver<Bytes>) -> io::Result<BaseWritten> {
	let sink = DumpSink {
		file,
		hasher: Sha256::new(),
		bytes: 0,
	};
	let mut tee = Tee {
		inner: ChunkReader {
			rx,
			current: Bytes::new(),
		},
		out: GzEncoder::new(sink, Compression::default()),
	};
	let mut label = None;
	{
		let mut archive = tar::Archive::new(&mut tee);
		for entry in archive.entries()? {
			let mut entry = entry?;
			if entry.path()?.as_ref() == Path::new("backup_label") {
				let mut text = String::new();
				(&mut entry)
					.take(MAX_LABEL_BYTES)
					.read_to_string(&mut text)?;
				label = Some(text);
			} else {
				io::copy(&mut entry, &mut io::sink())?;
			}
		}
	}
	// The tar's padding after its last entry still belongs to the file.
	io::copy(&mut tee, &mut io::sink())?;
	let mut sink = tee.out.finish()?;
	sink.flush()?;
	Ok((
		sink.bytes,
		hex(&sink.hasher.finalize()),
		label.as_deref().and_then(parse_start_segment),
	))
}

/// Runs `pg_basebackup` in `container`, gzips its tar to a temp file and uploads it.
pub async fn base(ctx: Arc<Ctx>, container: String, req: PitrBaseRequest, tx: mpsc::Sender<Event>) {
	let event = match base_inner(&ctx, &container, &req, &tx).await {
		Ok(event) => event,
		Err(message) => Event::Failed { message },
	};
	let _ = tx.send(event).await;
}

async fn base_inner(
	ctx: &Ctx,
	container: &str,
	req: &PitrBaseRequest,
	tx: &mpsc::Sender<Event>,
) -> Result<Event, String> {
	let dir = backups_dir(ctx).await?;
	let guard = TempFile::new(dir.join(format!("pitr-base-{}.tar.gz", next_restore_seq())));
	// Opened here, not in the blocking task, so dropping this future always leaves nothing to delete late.
	let file = create_private_file(&guard.path).await?.into_std().await;

	// The server trusts local connections, as the image's own scripts rely on.
	let cmd = r#"pg_basebackup -U "$POSTGRES_USER" -D - -Ft -X none --checkpoint=fast"#;
	let mut exec = exec_sh(&ctx.docker, container, cmd.to_owned(), false).await?;
	log(tx, "running pg_basebackup".to_owned()).await?;

	let (chunk_tx, chunk_rx) = mpsc::channel::<Bytes>(16);
	let writer = tokio::task::spawn_blocking(move || write_base(file, chunk_rx));
	let mut stderr = StderrLines::default();
	let mut stream_error = None;
	while let Some(item) = exec.output.next().await {
		match item {
			Ok(LogOutput::StdOut { message } | LogOutput::Console { message }) => {
				// A closed channel means the writer stopped; its result is read below.
				if chunk_tx.send(message).await.is_err() {
					break;
				}
			}
			Ok(LogOutput::StdErr { message }) => {
				for line in stderr.push(&message) {
					forward_stderr(tx, line).await?;
				}
			}
			Ok(LogOutput::StdIn { .. }) => {}
			Err(e) => {
				stream_error = Some(format!("exec stream: {e}"));
				break;
			}
		}
	}
	drop(chunk_tx);
	let written = writer
		.await
		.map_err(|e| format!("backup writer failed: {e}"))?;
	if let Some(message) = stream_error {
		return Err(message);
	}
	if let Some(line) = stderr.finish() {
		forward_stderr(tx, line).await?;
	}
	// A failed pg_basebackup leaves a short tar, so its own message comes before the writer's.
	let code = exit_code(&ctx.docker, &exec.id).await?;
	if code != 0 {
		return Err(exit_failure("pg_basebackup", code, &stderr));
	}
	let (size, sha256, start_segment) = written.map_err(|e| {
		if e.kind() == io::ErrorKind::FileTooLarge {
			format!(
				"the base backup exceeds the {} GiB limit (compressed)",
				crate::backup::MAX_DUMP_BYTES >> 30
			)
		} else {
			format!("write the base backup: {e}")
		}
	})?;
	let start_segment =
		start_segment.ok_or_else(|| "the base backup has no readable backup_label".to_owned())?;

	crate::backup::upload_inner(
		ctx,
		&UploadRequest {
			path: guard.path.to_string_lossy().into_owned(),
			url: req.url.clone(),
		},
	)
	.await?;
	Ok(Event::BaseBackedUp {
		size,
		sha256,
		start_segment,
	})
}

// --- restore ---

async fn log(tx: &mpsc::Sender<Event>, line: String) -> Result<(), String> {
	tx.send(Event::Log {
		stream: Stream::System,
		line,
	})
	.await
	.map_err(|_| "client disconnected".to_owned())
}

/// Streams the body of `resp` into the stdin of `script` in the helper. Fails with the
/// download's error, else the script's.
async fn exec_feed(
	ctx: &Ctx,
	helper: &str,
	script: String,
	resp: reqwest::Response,
	tx: &mpsc::Sender<Event>,
) -> Result<(), String> {
	let Exec {
		id,
		output,
		mut input,
	} = exec_sh(&ctx.docker, helper, script, true).await?;
	let mut stderr = StderrLines::default();
	let mut download_error = None;
	let feed = async {
		let mut body = std::pin::pin!(resp.bytes_stream());
		while let Some(chunk) = body.next().await {
			let chunk = match chunk {
				Ok(chunk) => chunk,
				Err(e) => {
					download_error = Some(format!("download interrupted: {}", http_error(e)));
					break;
				}
			};
			// A script that died closes its stdin; its exit code says why.
			if input.write_all(&chunk).await.is_err() {
				break;
			}
		}
		let _ = input.shutdown().await;
	};
	let ((), drained) = tokio::join!(feed, drain_output(output, tx, &mut stderr));
	drained?;
	if let Some(message) = download_error {
		return Err(message);
	}
	let code = exit_code(&ctx.docker, &id).await?;
	if code == 0 {
		Ok(())
	} else {
		Err(exit_failure("restore", code, &stderr))
	}
}

async fn exec_run(
	ctx: &Ctx,
	helper: &str,
	script: String,
	tx: &mpsc::Sender<Event>,
) -> Result<(), String> {
	let exec = exec_sh(&ctx.docker, helper, script, false).await?;
	let mut stderr = StderrLines::default();
	drain_output(exec.output, tx, &mut stderr).await?;
	let code = exit_code(&ctx.docker, &exec.id).await?;
	if code == 0 {
		Ok(())
	} else {
		Err(exit_failure("restore", code, &stderr))
	}
}

/// A throwaway container of the database's image with its data volume at `data_path` and, when
/// given, the WAL volume at [`RESTORE_DIR`]. It is removed when the guard is dropped.
async fn start_helper(
	_ctx: &Ctx,
	podman: &Podman,
	image: &str,
	data_volume: &str,
	wal_volume: Option<&str>,
	data_path: &str,
) -> Result<(String, OneOff), String> {
	let name = names::Helper::Pitr(next_restore_seq()).name();
	// A helper left by a crashed agent would hold the name.
	podman
		.remove(&name)
		.await
		.map_err(|e| format!("removing stale helper failed: {e}"))?;
	let mut binds = vec![format!("{data_volume}:{data_path}")];
	binds.extend(wal_volume.map(|w| format!("{w}:{RESTORE_DIR}")));
	podman
		.create_container(ContainerSpec {
			name: name.clone(),
			image: image.to_owned(),
			command: Some(vec!["sleep".to_owned(), "86400".to_owned()]),
			labels: vec![("podkit.pitr-helper".to_owned(), data_volume.to_owned())],
			binds,
			stop_timeout_s: Some(0),
			..Default::default()
		})
		.await
		.map_err(|e| format!("helper create failed: {e}"))?;
	let guard = helper_guard(podman.clone(), &name);
	podman
		.start(&name)
		.await
		.map_err(|e| format!("helper start failed: {e}"))?;
	Ok((name, guard))
}

/// Checks a plan before it reaches a shell or a path.
///
/// # Errors
/// What is wrong with it.
pub fn validate_plan(plan: &PitrPlan) -> Result<(), String> {
	if let Some(t) = plan
		.target_time
		.as_deref()
		.filter(|t| !valid_target_time(t))
	{
		return Err(format!("invalid target time {t:?}"));
	}
	if !plan.data_path.starts_with('/') || plan.data_path.contains("..") {
		return Err(format!("invalid data path {:?}", plan.data_path));
	}
	if let Some(w) = plan.wal.iter().find(|w| !valid_wal_name(&w.name)) {
		return Err(format!("invalid segment name {:?}", w.name));
	}
	Ok(())
}

/// Fills `data_volume` with the base backup, `wal_volume` with the WAL after it, and leaves
/// the data directory set to recover to the plan's time when a server starts on it. Both
/// volumes must be empty or new.
///
/// # Errors
/// What went wrong, in words for the database owner.
pub async fn prepare(
	ctx: &Ctx,
	image: &str,
	data_volume: &str,
	wal_volume: &str,
	plan: &PitrPlan,
	tx: &mpsc::Sender<Event>,
) -> Result<(), String> {
	validate_plan(plan)?;
	for volume in [data_volume, wal_volume] {
		if !valid_ref(volume, false) {
			return Err(format!("invalid volume name {volume:?}"));
		}
	}
	let podman = ctx.podman();
	ensure_image(&podman, image, tx).await?;
	for volume in [data_volume, wal_volume] {
		podman
			.ensure_volume(volume)
			.await
			.map_err(|e| format!("creating volume {volume} failed: {e}"))?;
	}

	let (name, _helper) = start_helper(
		ctx,
		&podman,
		image,
		data_volume,
		Some(wal_volume),
		&plan.data_path,
	)
	.await?;

	log(tx, "unpacking the base backup".to_owned()).await?;
	let base = download(&ctx.http, &plan.base_url).await?;
	exec_feed(
		ctx,
		&name,
		r#"set -e; mkdir -p "$PGDATA"; tar -xzf - -C "$PGDATA"; chown -R postgres:postgres "$PGDATA"; chmod 700 "$PGDATA""#.to_owned(),
		base,
		tx,
	)
	.await?;

	log(tx, format!("fetching {} WAL files", plan.wal.len())).await?;
	for wal in &plan.wal {
		let resp = download(&ctx.http, &wal.url).await?;
		exec_feed(
			ctx,
			&name,
			format!("set -e; gunzip > {RESTORE_DIR}/{}", wal.name),
			resp,
			tx,
		)
		.await?;
	}

	exec_run(ctx, &name, recovery_script(plan.target_time.as_deref()), tx).await
}

/// Shell that arms recovery in `$PGDATA`: from the WAL volume, to `target` or, without one, to
/// the end of the archive, where the server promotes by itself.
fn recovery_script(target: Option<&str>) -> String {
	let target = target.map_or_else(String::new, |t| {
		format!("recovery_target_time = '{t}'\nrecovery_target_action = 'promote'\n")
	});
	format!(
		r#"set -e
touch "$PGDATA/recovery.signal"
cat >> "$PGDATA/postgresql.auto.conf" <<'PGCONF'

restore_command = 'cp {RESTORE_DIR}/%f %p'
{target}PGCONF
chown postgres:postgres "$PGDATA/recovery.signal" "$PGDATA/postgresql.auto.conf""#
	)
}

/// What Postgres says when the WAL ends before the target time: nothing in the archive
/// committed after it.
const ENDED_EARLY: &str = "recovery ended before configured recovery target was reached";

/// Drops the recovery target of a server that stopped because the archive ends before it, so
/// that it replays everything there is and promotes. Nothing committed after the target, so
/// that is the state at the target.
pub async fn relax(ctx: Arc<Ctx>, req: PitrRelaxRequest, tx: mpsc::Sender<Event>) {
	let event = match relax_inner(&ctx, &req, &tx).await {
		Ok(()) => Event::Done,
		Err(message) => Event::Failed { message },
	};
	let _ = tx.send(event).await;
}

/// When Postgres says the last transaction it replayed committed, from a log tail.
fn last_commit_time(tail: &str) -> Option<&str> {
	const SAID: &str = "last completed transaction was at log time ";
	let (_, rest) = tail.rsplit_once(SAID)?;
	rest.lines().next().map(str::trim).filter(|t| !t.is_empty())
}

/// Whether the newest container's log tail says the server stopped for want of WAL after the
/// target. `None` is no container at all: nothing confirms why recovery stopped, so nothing
/// is let through.
fn confirm_ended_early(tail: Option<&str>) -> Result<(), String> {
	match tail {
		None => Err("found no server of this database to confirm why recovery stopped".to_owned()),
		Some(tail) if tail.contains(ENDED_EARLY) => Ok(()),
		Some(_) => Err("the server did not stop for want of WAL after the target".to_owned()),
	}
}

async fn relax_inner(
	ctx: &Ctx,
	req: &PitrRelaxRequest,
	tx: &mpsc::Sender<Event>,
) -> Result<(), String> {
	for value in [&req.service, &req.data_volume] {
		if !valid_ref(value, false) {
			return Err(format!("invalid name {value:?}"));
		}
	}
	if !req.data_path.starts_with('/') || req.data_path.contains("..") {
		return Err(format!("invalid data path {:?}", req.data_path));
	}
	if let Some(w) = req.wal.iter().find(|w| !valid_wal_name(&w.name)) {
		return Err(format!("invalid segment name {:?}", w.name));
	}
	let wal_volume = match (&req.wal_volume, req.wal.is_empty()) {
		(Some(volume), false) if valid_ref(volume, false) => Some(volume.as_str()),
		(_, true) => None,
		_ => return Err("more WAL needs a valid WAL volume".to_owned()),
	};
	let podman = ctx.podman();
	let prefix = names::replica_prefix(&req.service);
	let newest = podman
		.list(&prefix)
		.await
		.map_err(|e| format!("listing the database's containers failed: {e}"))?
		.into_iter()
		.max_by_key(|c| c.created)
		.and_then(|c| summary_name(&c).map(str::to_owned));
	let tail = match newest {
		Some(name) => {
			let mut tail = String::new();
			let mut logs = std::pin::pin!(podman.logs(&name, Some(200), false));
			while let Some(item) = logs.next().await {
				if let Ok(chunk) = item {
					tail.push_str(&String::from_utf8_lossy(&chunk.into_bytes()));
				}
			}
			Some(tail)
		}
		// A deploy that failed its health check removed the container before reporting.
		None => crate::deploy::failed_tail(&req.service),
	};
	confirm_ended_early(tail.as_deref())?;
	if req.wal.is_empty()
		&& let Some(at) = tail.as_deref().and_then(last_commit_time)
	{
		log(
			tx,
			format!(
				"the last transaction in the archive committed at {at}, before the target: the new database is as of then, not as of the target"
			),
		)
		.await?;
	}
	ensure_image(&podman, &req.image, tx).await?;
	let (name, _helper) = start_helper(
		ctx,
		&podman,
		&req.image,
		&req.data_volume,
		wal_volume,
		&req.data_path,
	)
	.await?;
	if wal_volume.is_some() {
		log(
			tx,
			format!(
				"the archive holds {} more WAL files after what was fetched; adding them",
				req.wal.len()
			),
		)
		.await?;
		for wal in &req.wal {
			let resp = download(&ctx.http, &wal.url).await?;
			exec_feed(
				ctx,
				&name,
				format!("set -e; gunzip > {RESTORE_DIR}/{}", wal.name),
				resp,
				tx,
			)
			.await?;
		}
		return Ok(());
	}
	log(
		tx,
		"the archive ends before the target time; replaying to its end".to_owned(),
	)
	.await?;
	exec_run(
		ctx,
		&name,
		r#"set -e; sed -i -e '/^recovery_target_time = /d' -e '/^recovery_target_action = /d' "$PGDATA/postgresql.auto.conf""#.to_owned(),
		tx,
	)
	.await
}

/// Builds the data volume of a database from `req.plan`; see [`prepare`].
pub async fn restore(ctx: Arc<Ctx>, req: PitrRestoreRequest, tx: mpsc::Sender<Event>) {
	let event = match prepare(
		&ctx,
		&req.image,
		&req.data_volume,
		&req.wal_volume,
		&req.plan,
		&tx,
	)
	.await
	{
		Ok(()) => Event::Done,
		Err(message) => Event::Failed { message },
	};
	let _ = tx.send(event).await;
}

/// Waits until the server in `container` is out of recovery, then drops the recovery
/// settings from its configuration, so a later start does not read them.
///
/// # Errors
/// The server stopped, or did not finish within `timeout`.
pub async fn wait_recovered(
	podman: &Podman,
	container: &str,
	timeout: Duration,
	tx: &mpsc::Sender<Event>,
) -> Result<(), String> {
	log(
		tx,
		"waiting for the server to replay the WAL and promote".to_owned(),
	)
	.await?;
	let deadline = Instant::now() + timeout;
	let query = r#"psql -U "$POSTGRES_USER" -d postgres -Atc 'select pg_is_in_recovery()'"#;
	loop {
		let info = podman
			.inspect(container)
			.await
			.map_err(|e| format!("inspect {container}: {e}"))?
			.ok_or("the container disappeared during recovery")?;
		let state = info.state.unwrap_or_default();
		if state.running != Some(true) {
			let code = state
				.exit_code
				.map_or_else(|| "unknown".to_owned(), |c| c.to_string());
			return Err(format!(
				"the server stopped during recovery (exit code {code}); its log says why"
			));
		}
		// A failed exec only means "not yet": the server may still be replaying.
		if matches!(
			podman.exec_output(container, &["sh", "-c", query]).await,
			Ok((0, out)) if out.trim() == "f"
		) {
			break;
		}
		if Instant::now() >= deadline {
			return Err(format!(
				"the server did not finish recovery within {} s",
				timeout.as_secs()
			));
		}
		tokio::time::sleep(POLL).await;
	}
	let reset = r#"psql -U "$POSTGRES_USER" -d postgres -c 'ALTER SYSTEM RESET restore_command' -c 'ALTER SYSTEM RESET recovery_target_time' -c 'ALTER SYSTEM RESET recovery_target_action' -c 'SELECT pg_reload_conf()'"#;
	match podman.exec_output(container, &["sh", "-c", reset]).await {
		Ok((0, _)) => Ok(()),
		Ok((code, _)) => Err(format!(
			"clearing the recovery settings exited with code {code}"
		)),
		Err(e) => Err(format!("clearing the recovery settings: {e}")),
	}
}

/// [`wait_recovered`] as a stream.
pub async fn finish(
	ctx: Arc<Ctx>,
	container: String,
	req: PitrFinishRequest,
	tx: mpsc::Sender<Event>,
) {
	let event = match wait_recovered(
		&ctx.podman(),
		&container,
		Duration::from_secs(u64::from(req.timeout_s)),
		&tx,
	)
	.await
	{
		Ok(()) => Event::Done,
		Err(message) => Event::Failed { message },
	};
	let _ = tx.send(event).await;
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn archived_names_are_segments_labels_and_histories_only() {
		assert!(valid_wal_name("000000010000000000000003"));
		assert!(valid_wal_name("000000010000000000000003.00000028.backup"));
		assert!(valid_wal_name("00000002.history"));
		assert!(!valid_wal_name("000000010000000000000003.tmp"));
		assert!(!valid_wal_name("000000010000000000000003.partial"));
		assert!(!valid_wal_name("00000001000000000000000g"));
		assert!(!valid_wal_name("../000000010000000000000003"));
		assert!(!valid_wal_name("0000000100000000000000030"));
		assert!(!valid_wal_name(""));
	}

	#[test]
	fn the_last_commit_is_read_from_what_postgres_says_at_the_end_of_recovery() {
		let tail = "LOG:  redo done at 0/5000060 system usage: CPU: user: 0.00 s\n\
			LOG:  last completed transaction was at log time 2026-12-20 10:00:01.123456+00\n\
			FATAL:  recovery ended before configured recovery target was reached\n";
		assert_eq!(
			last_commit_time(tail),
			Some("2026-12-20 10:00:01.123456+00")
		);
		assert_eq!(last_commit_time("FATAL: nothing replayed\n"), None);
	}

	#[test]
	fn a_server_that_did_not_stop_for_want_of_wal_is_not_let_through() {
		assert!(confirm_ended_early(Some(&format!("LOG: x\nFATAL: {ENDED_EARLY}\n"))).is_ok());
		assert!(confirm_ended_early(Some("FATAL: disk full")).is_err());
		assert!(
			confirm_ended_early(None).is_err(),
			"with no container there is nothing to confirm it by"
		);
	}

	#[test]
	fn the_spool_listing_skips_unfinished_files_and_sorts() {
		let out = "000000010000000000000004 1700000300\n\
			000000010000000000000003.tmp 1700000200\n\
			000000010000000000000003 1700000100\n\
			junk\n\
			000000010000000000000005 notanumber\n";
		assert_eq!(
			parse_wal_list(out),
			[
				WalSegment {
					name: "000000010000000000000003".to_owned(),
					modified: 1_700_000_100
				},
				WalSegment {
					name: "000000010000000000000004".to_owned(),
					modified: 1_700_000_300
				},
			]
		);
	}

	#[test]
	fn the_start_segment_comes_from_the_backup_label() {
		let label = "START WAL LOCATION: 0/3000028 (file 000000010000000000000003)\n\
			CHECKPOINT LOCATION: 0/3000060\n\
			BACKUP METHOD: streamed\n";
		assert_eq!(
			parse_start_segment(label).as_deref(),
			Some("000000010000000000000003")
		);
		assert_eq!(parse_start_segment("BACKUP METHOD: streamed\n"), None);
		assert_eq!(
			parse_start_segment("START WAL LOCATION: 0/3000028 (file ../../etc/passwd)"),
			None
		);
	}

	#[test]
	fn write_base_reads_the_label_out_of_the_tar_it_compresses() {
		let label = b"START WAL LOCATION: 0/5000028 (file 000000010000000000000005)\n";
		let mut tar = tar::Builder::new(Vec::new());
		for (name, data) in [
			("PG_VERSION", b"18\n".as_slice()),
			("backup_label", label.as_slice()),
		] {
			let mut header = tar::Header::new_gnu();
			header.set_size(data.len() as u64);
			header.set_mode(0o600);
			tar.append_data(&mut header, name, data).unwrap();
		}
		let bytes = tar.into_inner().unwrap();

		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("base.tar.gz");
		let (tx, rx) = mpsc::channel(8);
		for chunk in bytes.chunks(700) {
			tx.try_send(Bytes::copy_from_slice(chunk)).unwrap();
		}
		drop(tx);
		let (size, sha256, start) = write_base(std::fs::File::create(&path).unwrap(), rx).unwrap();

		assert_eq!(start.as_deref(), Some("000000010000000000000005"));
		let written = std::fs::read(&path).unwrap();
		assert_eq!(size, written.len() as u64);
		assert_eq!(sha256, hex(&Sha256::digest(&written)));
		let mut unpacked = Vec::new();
		flate2::read::GzDecoder::new(written.as_slice())
			.read_to_end(&mut unpacked)
			.unwrap();
		assert_eq!(unpacked, bytes);
	}

	#[test]
	fn recovery_stops_at_the_target_or_runs_to_the_end_of_the_archive() {
		let with = recovery_script(Some("2026-12-06 10:00:00.000000+00"));
		assert!(with.contains("recovery_target_time = '2026-12-06 10:00:00.000000+00'"));
		assert!(with.contains("recovery_target_action = 'promote'"));
		let without = recovery_script(None);
		assert!(without.contains("restore_command = 'cp /wal-restore/%f %p'"));
		assert!(!without.contains("recovery_target"));
		assert!(without.contains("recovery.signal"));
	}

	#[test]
	fn plans_that_could_reach_a_shell_are_refused() {
		let plan = || PitrPlan {
			base_url: "https://s3.example.com/b".to_owned(),
			wal: vec![proto::WalObject {
				name: "000000010000000000000003".to_owned(),
				url: "https://s3.example.com/w".to_owned(),
			}],
			target_time: Some("2026-12-06 10:00:00.000000+00".to_owned()),
			data_path: "/var/lib/postgresql".to_owned(),
		};
		assert_eq!(validate_plan(&plan()), Ok(()));
		let mut bad = plan();
		bad.target_time = Some("2026-12-06'; rm -rf /; echo '".to_owned());
		assert!(validate_plan(&bad).unwrap_err().contains("target time"));
		let mut bad = plan();
		bad.wal[0].name = "x; reboot".to_owned();
		assert!(validate_plan(&bad).unwrap_err().contains("segment name"));
		let mut bad = plan();
		bad.data_path = "var/lib/../..".to_owned();
		assert!(validate_plan(&bad).unwrap_err().contains("data path"));
	}
}
