//! The live log of a container, line by line.
//!
//! Podman's `k8s-file` reader is not safe with `tail` and `follow` in one request: it reads the
//! last lines, then seeks to the end of the file, and what the container writes in between is
//! never sent. So the last lines are read first, with their timestamps, and then the log is
//! followed from the last of them, without what was already read.

use std::time::Duration;

use bollard::container::LogOutput;
use futures_util::StreamExt;
use proto::{Event, Stream};
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};

use crate::logstore::detect::split_timestamp;
use crate::podman::{Podman, PodmanError};

/// A line without a newline is sent once it grows to this.
const MAX_PENDING: usize = 64 * 1024;
/// How long the start of a line waits for its rest. Then it is sent as it is, because it may be a
/// prompt. Podman looks for new output every 250 ms.
const QUIET: Duration = Duration::from_secs(1);
/// Podman refuses to read the last lines while the newest is half written.
const TAIL_ATTEMPTS: u32 = 5;

/// Puts output back together into lines. A line ends at `\n`; one cut short by the end of the
/// stream is still a line.
#[derive(Default)]
pub(crate) struct Lines {
	out: Vec<u8>,
	err: Vec<u8>,
}

impl Lines {
	pub(crate) fn feed(&mut self, chunk: &LogOutput) -> Vec<(Stream, String)> {
		self.push(stream_of(chunk), chunk.as_ref())
	}

	fn push(&mut self, stream: Stream, bytes: &[u8]) -> Vec<(Stream, String)> {
		let buf = match stream {
			Stream::Stderr => &mut self.err,
			_ => &mut self.out,
		};
		buf.extend_from_slice(bytes);
		let mut lines = Vec::new();
		while let Some(end) = buf.iter().position(|b| *b == b'\n') {
			let rest = buf.split_off(end + 1);
			let line = std::mem::replace(buf, rest);
			lines.push((stream, text(&line[..end])));
		}
		if buf.len() > MAX_PENDING {
			lines.push((stream, text(&std::mem::take(buf))));
		}
		lines
	}

	pub(crate) fn finish(&mut self) -> Vec<(Stream, String)> {
		let mut lines = Vec::new();
		for (stream, buf) in [
			(Stream::Stdout, &mut self.out),
			(Stream::Stderr, &mut self.err),
		] {
			if !buf.is_empty() {
				lines.push((stream, text(&std::mem::take(buf))));
			}
		}
		lines
	}

	fn is_empty(&self) -> bool {
		self.out.is_empty() && self.err.is_empty()
	}
}

fn text(bytes: &[u8]) -> String {
	String::from_utf8_lossy(bytes.strip_suffix(b"\r").unwrap_or(bytes)).into_owned()
}

fn stream_of(chunk: &LogOutput) -> Stream {
	match chunk {
		LogOutput::StdErr { .. } => Stream::Stderr,
		_ => Stream::Stdout,
	}
}

/// Podman's timestamp in front of a piece of output, and the piece.
fn unstamp(bytes: &[u8]) -> (&str, &[u8]) {
	bytes
		.iter()
		.position(|b| *b == b' ')
		.and_then(|i| Some((std::str::from_utf8(&bytes[..i]).ok()?, &bytes[i + 1..])))
		.unwrap_or(("", bytes))
}

/// Where the last lines ended: the newest timestamp, and how many pieces that carry it were read.
/// Lines written at once share one.
#[derive(Debug, Default, PartialEq)]
struct Seen {
	stamp: String,
	count: usize,
}

impl Seen {
	/// `None` when more pieces with the same timestamp may come before these `asked` ones.
	fn of<'a>(
		stamps: impl DoubleEndedIterator<Item = &'a str> + ExactSizeIterator,
		asked: usize,
	) -> Option<Self> {
		let read = stamps.len();
		let mut stamps = stamps.rev().peekable();
		let Some(last) = stamps.peek().copied() else {
			return Some(Self::default());
		};
		let count = stamps.take_while(|s| *s == last).count();
		(count < read || read < asked).then(|| Self {
			stamp: last.to_owned(),
			count,
		})
	}

	/// The second to follow from: a whole one, before the newest timestamp.
	fn since(&self) -> i64 {
		millis(&self.stamp).map_or(0, |ms| ms.div_euclid(1000) - 1)
	}

	/// Whether the next piece of the log was read already.
	fn skips(&mut self, stamp: &str) -> bool {
		if self.count == 0 {
			return false;
		}
		if stamp == self.stamp {
			self.count -= 1;
			return true;
		}
		// Past it without meeting it: the log was rotated.
		if millis(stamp) > millis(&self.stamp) {
			self.count = 0;
			return false;
		}
		true
	}
}

fn millis(stamp: &str) -> Option<i64> {
	split_timestamp(stamp).0
}

/// The last `tail` pieces of the log, without their timestamps, and where they end.
async fn last_lines(
	podman: &Podman,
	id: &str,
	tail: u32,
) -> Result<(Vec<(Stream, Vec<u8>)>, Seen), PodmanError> {
	let mut asked = tail;
	let mut attempt = 1;
	loop {
		// Under a fast writer this read would never end, so it stops at what was asked for.
		let read: Vec<_> = podman
			.logs_stamped(id, Some(asked), 0, false)
			.take(asked as usize)
			.collect()
			.await;
		let read = match read.into_iter().collect::<Result<Vec<_>, _>>() {
			Ok(read) => read,
			Err(_) if attempt < TAIL_ATTEMPTS => {
				attempt += 1;
				sleep(Duration::from_millis(50)).await;
				continue;
			}
			Err(e) => return Err(e),
		};
		let Some(seen) = Seen::of(read.iter().map(|o| unstamp(o.as_ref()).0), asked as usize)
		else {
			asked = asked.saturating_mul(2);
			continue;
		};
		let surplus = read.len().saturating_sub(tail as usize);
		let last = read[surplus..]
			.iter()
			.map(|o| (stream_of(o), unstamp(o.as_ref()).1.to_vec()))
			.collect();
		return Ok((last, seen));
	}
}

/// Sends a container's log as events: the last `tail` lines, or all of them, and with `follow`
/// what the container writes from then on.
pub(crate) async fn send(
	podman: Podman,
	id: String,
	tail: Option<u32>,
	follow: bool,
	tx: mpsc::Sender<Event>,
) {
	let sent = match tail {
		Some(tail @ 1..) if follow => follow_tail(&podman, &id, tail, &tx).await,
		_ => forward(podman.logs(&id, tail, follow), Lines::default(), None, &tx).await,
	};
	let _ = tx
		.send(match sent {
			Ok(()) => Event::Done,
			Err(e) => Event::Failed {
				message: e.to_string(),
			},
		})
		.await;
}

async fn follow_tail(
	podman: &Podman,
	id: &str,
	tail: u32,
	tx: &mpsc::Sender<Event>,
) -> Result<(), PodmanError> {
	let (last, seen) = last_lines(podman, id, tail).await?;
	let mut lines = Lines::default();
	for (stream, piece) in last {
		emit(tx, lines.push(stream, &piece)).await;
	}
	let logs = podman.logs_stamped(id, None, seen.since(), true);
	forward(logs, lines, Some(seen), tx).await
}

/// Sends what `logs` yields until it ends. With `seen`, its pieces carry timestamps.
async fn forward(
	logs: impl futures_util::Stream<Item = Result<LogOutput, PodmanError>>,
	mut lines: Lines,
	mut seen: Option<Seen>,
	tx: &mpsc::Sender<Event>,
) -> Result<(), PodmanError> {
	let mut logs = std::pin::pin!(logs);
	loop {
		let next = if lines.is_empty() {
			logs.next().await
		} else if let Ok(next) = timeout(QUIET, logs.next()).await {
			next
		} else {
			emit(tx, lines.finish()).await;
			continue;
		};
		let Some(output) = next.transpose()? else {
			emit(tx, lines.finish()).await;
			return Ok(());
		};
		let mut piece = output.as_ref();
		if let Some(seen) = &mut seen {
			let (stamp, rest) = unstamp(piece);
			if seen.skips(stamp) {
				continue;
			}
			piece = rest;
		}
		emit(tx, lines.push(stream_of(&output), piece)).await;
	}
}

/// A receiver that is gone needs no check: the route drops this work with it.
async fn emit(tx: &mpsc::Sender<Event>, lines: Vec<(Stream, String)>) {
	for (stream, line) in lines {
		let _ = tx.send(Event::Log { stream, line }).await;
	}
}

#[cfg(test)]
mod tests {
	use bytes::Bytes;

	use super::*;

	fn out(s: &str) -> LogOutput {
		LogOutput::StdOut {
			message: Bytes::from(s.to_owned()),
		}
	}

	fn err(s: &str) -> LogOutput {
		LogOutput::StdErr {
			message: Bytes::from(s.to_owned()),
		}
	}

	#[test]
	fn lines_are_split_across_chunks_and_streams() {
		let mut lines = Lines::default();
		assert_eq!(
			lines.feed(&out("one\ntw")),
			[(Stream::Stdout, "one".to_owned())]
		);
		assert_eq!(
			lines.feed(&err("bad\r\n")),
			[(Stream::Stderr, "bad".to_owned())]
		);
		assert_eq!(
			lines.feed(&out("o\nthree")),
			[(Stream::Stdout, "two".to_owned())]
		);
		assert_eq!(lines.finish(), [(Stream::Stdout, "three".to_owned())]);
		assert!(lines.finish().is_empty());
	}

	const A: &str = "2026-11-21T08:00:00.000000001Z";
	const B: &str = "2026-11-21T08:00:05.000000002Z";
	const C: &str = "2026-11-21T08:00:05.100000000Z";

	#[test]
	fn following_goes_on_after_the_lines_already_read() {
		// Two of the three lines written at B were there when the last lines were read.
		let mut seen = Seen::of([A, B, B].into_iter(), 3).unwrap();
		assert_eq!(seen.since(), millis(B).unwrap() / 1000 - 1);
		let new: Vec<bool> = [A, B, B, B, C].iter().map(|s| !seen.skips(s)).collect();
		assert_eq!(new, [false, false, false, true, true]);
	}

	#[test]
	fn following_an_empty_or_a_rotated_log_loses_nothing() {
		let mut empty = Seen::of([].into_iter(), 100).unwrap();
		assert_eq!(empty.since(), 0);
		assert!(!empty.skips(A));
		let mut rotated = Seen::of([A, B].into_iter(), 2).unwrap();
		assert!(!rotated.skips(C));
		assert!(!rotated.skips(C));
	}

	#[test]
	fn lines_written_at_once_are_counted_from_the_first() {
		assert_eq!(Seen::of([B, B].into_iter(), 2), None);
		assert_eq!(Seen::of([B, B].into_iter(), 4).unwrap().count, 2);
	}

	#[tokio::test]
	async fn a_line_in_pieces_is_one_and_a_prompt_does_not_wait_for_ever() {
		let (piece_tx, piece_rx) = mpsc::channel(8);
		let (tx, mut rx) = mpsc::channel(8);
		let logs = futures_util::stream::unfold(piece_rx, |mut rx| async move {
			rx.recv().await.map(|piece| (Ok(out(piece)), rx))
		});
		let work = tokio::spawn(async move { forward(logs, Lines::default(), None, &tx).await });
		let mut line = async || match timeout(QUIET * 2, rx.recv()).await {
			Ok(Some(Event::Log { line, .. })) => line,
			other => panic!("{other:?}"),
		};
		piece_tx.send("a player says").await.unwrap();
		sleep(QUIET / 2).await;
		piece_tx.send(" hello\nname: ").await.unwrap();
		assert_eq!(line().await, "a player says hello");
		assert_eq!(line().await, "name: ");
		drop(piece_tx);
		work.await.unwrap().unwrap();
	}

	/// Needs Podman. A container echoes a numbered line every millisecond or so while the log is
	/// opened again and again: from the first line shown on, none is missing and none comes twice.
	#[tokio::test]
	#[ignore = "needs Podman and the network"]
	async fn live_no_line_is_lost_when_the_log_is_opened() {
		const NAME: &str = "podkit-logstream-live";
		let cli = |args: &[&str]| {
			std::process::Command::new("podman")
				.args(args)
				.output()
				.unwrap()
		};
		let podman = Podman::connect(&crate::podman::local_socket_path()).unwrap();
		for driver in ["k8s-file", "journald"] {
			cli(&["rm", "-f", "-t0", NAME]);
			let run = cli(&[
				"run",
				"-d",
				"--name",
				NAME,
				"--log-driver",
				driver,
				"docker.io/library/alpine:3.20",
				"sh",
				"-c",
				"i=0; while :; do echo $i; i=$((i+1)); usleep 1000; done",
			]);
			assert!(
				run.status.success(),
				"{}",
				String::from_utf8_lossy(&run.stderr)
			);
			sleep(Duration::from_secs(2)).await;
			for round in 0..200 {
				let (tx, mut rx) = mpsc::channel(8);
				let work = tokio::spawn(send(podman.clone(), NAME.to_owned(), Some(100), true, tx));
				let mut before: Option<u64> = None;
				for _ in 0..300 {
					let event = timeout(Duration::from_secs(10), rx.recv()).await.unwrap();
					let Some(Event::Log { line, .. }) = event else {
						panic!("{driver} round {round}: {event:?}");
					};
					let n = line.parse().unwrap();
					assert!(
						before.is_none_or(|b| n == b + 1),
						"{driver} round {round}: {before:?} then {n}"
					);
					before = Some(n);
				}
				work.abort();
			}
		}
		cli(&["rm", "-f", "-t0", NAME]);
	}
}
