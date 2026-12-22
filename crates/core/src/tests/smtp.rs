//! A minimal SMTP server that keeps the transcript, for the tests of what podkit emails.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

/// The lines a client sent, in order.
pub type Transcript = Arc<Mutex<Vec<String>>>;

/// Starts the server on a free port.
pub async fn stub() -> (u16, Transcript) {
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let port = listener.local_addr().unwrap().port();
	let log: Transcript = Arc::default();
	let kept = log.clone();
	tokio::spawn(async move {
		while let Ok((socket, _)) = listener.accept().await {
			let log = kept.clone();
			tokio::spawn(async move {
				let (read, mut write) = socket.into_split();
				let mut lines = BufReader::new(read).lines();
				write.write_all(b"220 stub ESMTP\r\n").await.unwrap();
				let mut data = false;
				while let Ok(Some(line)) = lines.next_line().await {
					log.lock().unwrap().push(line.clone());
					if data {
						if line == "." {
							data = false;
							write.write_all(b"250 queued\r\n").await.unwrap();
						}
						continue;
					}
					let upper = line.to_ascii_uppercase();
					let reply: &[u8] = if upper.starts_with("EHLO") {
						b"250-stub\r\n250 8BITMIME\r\n"
					} else if upper.starts_with("DATA") {
						data = true;
						b"354 go ahead\r\n"
					} else if upper.starts_with("QUIT") {
						let _ = write.write_all(b"221 bye\r\n").await;
						return;
					} else {
						b"250 OK\r\n"
					};
					write.write_all(reply).await.unwrap();
				}
			});
		}
	});
	(port, log)
}

/// What was sent so far as one text, with a quoted-printable soft line break undone.
pub fn text(log: &Transcript) -> String {
	log.lock().unwrap().join("\n").replace("=\n", "")
}

/// Waits until the transcript holds `needle` (mail goes out after the request is answered)
/// and returns the text.
///
/// # Panics
/// When it does not appear within five seconds.
pub async fn wait_for(log: &Transcript, needle: &str) -> String {
	for _ in 0..100 {
		let t = text(log);
		if t.contains(needle) {
			return t;
		}
		tokio::time::sleep(Duration::from_millis(50)).await;
	}
	panic!("no {needle:?} in the mail: {}", text(log));
}

/// The 64-character token that follows `marker` in `transcript`.
///
/// # Panics
/// When `marker` is not there.
pub fn token_after(transcript: &str, marker: &str) -> String {
	let at = transcript.find(marker).expect("a link in the mail") + marker.len();
	transcript[at..at + 64].to_owned()
}
