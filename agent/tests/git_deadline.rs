//! A git server that accepts the connection and never answers does not hold the clone for ever,
//! and a repository address the outbound policy refuses is never connected to.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use agent::source;
use outbound::GitHosts;
use proto::{Build, GitAuth};

/// A TCP server that accepts connections, counts them and never writes a byte.
async fn silent_server() -> (u16, Arc<AtomicUsize>) {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let port = listener.local_addr().unwrap().port();
	let accepted = Arc::new(AtomicUsize::new(0));
	let count = accepted.clone();
	tokio::spawn(async move {
		let mut held = Vec::new();
		while let Ok((stream, _)) = listener.accept().await {
			count.fetch_add(1, Ordering::SeqCst);
			held.push(stream);
		}
	});
	(port, accepted)
}

fn policy(loopback: bool) -> GitHosts {
	let policy = GitHosts::new(false);
	policy.loopback_ok(loopback);
	policy
}

async fn clone(
	policy: &GitHosts,
	url: &str,
	timeout: Duration,
) -> Result<source::Prepared, source::SourceError> {
	let work = tempfile::tempdir().unwrap();
	let data = tempfile::tempdir().unwrap();
	source::prepare_with(
		(policy, timeout),
		work.path(),
		data.path(),
		url,
		("main", None),
		&GitAuth::None,
		&Build::Dockerfile {
			path: "Dockerfile".to_owned(),
		},
	)
	.await
}

#[tokio::test]
async fn a_git_server_that_never_answers_is_given_up_on_at_the_time_limit() {
	let (port, accepted) = silent_server().await;
	let started = Instant::now();
	let err = clone(
		&policy(true),
		&format!("https://127.0.0.1:{port}/acme/app.git"),
		Duration::from_secs(2),
	)
	.await
	.unwrap_err();
	assert_eq!(
		err.to_string(),
		"git clone did not finish within 2s and was stopped"
	);
	assert!(started.elapsed() < Duration::from_secs(10));
	assert_eq!(accepted.load(Ordering::SeqCst), 1, "git did connect");
}

#[tokio::test]
async fn a_loopback_repository_is_refused_without_a_connection() {
	let (port, accepted) = silent_server().await;
	for url in [
		format!("https://127.0.0.1:{port}/acme/app.git"),
		format!("ssh://git@127.0.0.1:{port}/acme/app.git"),
		format!("git@127.0.0.1:{port}/acme/app.git"),
	] {
		let err = clone(&policy(false), &url, Duration::from_secs(30))
			.await
			.unwrap_err();
		assert_eq!(
			err.to_string(),
			"the repository address cannot be reached from this server (see docs/outbound.md)",
			"{url}"
		);
	}
	assert_eq!(accepted.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_plain_http_repository_is_refused_with_a_message_that_names_the_scheme() {
	let (port, accepted) = silent_server().await;
	for url in [
		format!("http://127.0.0.1:{port}/acme/app.git"),
		"http://git.example.com/acme/app.git".to_owned(),
		"git://git.example.com/acme/app.git".to_owned(),
	] {
		let err = clone(&policy(true), &url, Duration::from_secs(30))
			.await
			.unwrap_err();
		let message = err.to_string();
		assert!(
			message.contains("https:// or ssh://") && message.contains("plain http://"),
			"{url}: {message}"
		);
		assert!(!message.contains("cannot be reached"), "{url}: {message}");
	}
	assert_eq!(accepted.load(Ordering::SeqCst), 0);
}
