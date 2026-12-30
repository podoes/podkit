use std::any::Any;
use std::fmt::Display;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use futures_util::StreamExt;
use futures_util::stream::BoxStream;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::header::{CONTENT_TYPE, HOST};
use hyper::{Method, Request, Response, StatusCode, client::conn::http1};
use hyper_util::rt::TokioIo;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::net::UnixStream;

use crate::error::FleetError;

/// What an agent does, event by event.
pub type EventStream = BoxStream<'static, Result<proto::Event, FleetError>>;

/// The requests that create a container from a spec carrying limits. They go through
/// `LaunchUnguarded`; every other method of the client refuses them.
const LAUNCH_PATHS: [&str; 4] = ["/v1/deploy", "/v1/cron/run", "/v1/build", "/v1/sandboxes"];

pub(crate) const HEALTH_TIMEOUT: Duration = Duration::from_secs(5);
/// `df` and `nvidia-smi` may each take a few seconds on a busy host.
pub(crate) const HARDWARE_TIMEOUT: Duration = Duration::from_secs(20);
pub(crate) const REQUEST_TIMEOUT: Duration =
	Duration::from_secs(if cfg!(any(test, feature = "testing")) {
		10
	} else {
		30
	});
const MAX_LINE_BYTES: usize = 1024 * 1024;
pub(crate) const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
/// The most a successful answer of an agent is read for: an agent is another host's program, and
/// what it sends is held in memory until it is decoded.
pub(crate) const MAX_ANSWER_BYTES: usize = 32 * 1024 * 1024;

/// Talks to one server's agent over its unix socket.
#[derive(Clone)]
pub struct AgentClient {
	pub(crate) socket: PathBuf,
	/// Keeps a remote tunnel (and its socket file) alive while requests and
	/// streams made through this client are in flight.
	pub(crate) keep_alive: Option<Arc<dyn Any + Send + Sync>>,
}

impl AgentClient {
	/// A client for an agent on a unix socket of this machine, with no tunnel: the local
	/// server's, the other agent of a test, or a second agent run by hand next to the first.
	#[must_use]
	pub fn local(socket: PathBuf) -> Self {
		Self {
			socket,
			keep_alive: None,
		}
	}

	/// # Errors
	/// `Unavailable` if the agent cannot be reached or answers badly.
	pub async fn health(&self) -> Result<proto::Health, FleetError> {
		self.json_within(HEALTH_TIMEOUT, Method::GET, "/v1/health", None::<&()>)
			.await
	}

	/// # Errors
	/// See [`AgentClient::health`].
	pub async fn hardware(&self) -> Result<proto::Hardware, FleetError> {
		self.json_within(HARDWARE_TIMEOUT, Method::GET, "/v1/hardware", None::<&()>)
			.await
	}

	/// # Errors
	/// See [`AgentClient::health`]; 409 maps to `Conflict`, 404 to `Invalid`.
	pub async fn json<T: DeserializeOwned>(
		&self,
		method: Method,
		path: &str,
		body: Option<&(impl Serialize + Sync)>,
	) -> Result<T, FleetError> {
		self.json_within(REQUEST_TIMEOUT, method, path, body).await
	}

	/// [`AgentClient::json`] with a time limit of its own.
	///
	/// # Errors
	/// As [`AgentClient::json`].
	pub async fn json_within<T: DeserializeOwned>(
		&self,
		limit: Duration,
		method: Method,
		path: &str,
		body: Option<&(impl Serialize + Sync)>,
	) -> Result<T, FleetError> {
		let body = encode(body)?;
		let request = self.request(method, path, body);
		with_timeout(limit, async {
			let resp = ok_or_error(request?.await?).await?;
			let bytes = answer_bytes(resp).await?;
			serde_json::from_slice(&bytes).map_err(unavailable("decode agent response"))
		})
		.await
	}

	/// Like [`AgentClient::json_within`], but a non-2xx answer keeps the agent's message.
	///
	/// # Errors
	/// `Invalid` carrying the agent's message; as [`AgentClient::json`] when it gave none.
	pub async fn json_within_messages<T: DeserializeOwned>(
		&self,
		limit: Duration,
		method: Method,
		path: &str,
		body: Option<&(impl Serialize + Sync)>,
	) -> Result<T, FleetError> {
		self.json_within_messages_capped(limit, MAX_ANSWER_BYTES, method, path, body)
			.await
	}

	/// [`Self::json_within_messages`] for an answer that may be longer than [`MAX_ANSWER_BYTES`].
	pub(crate) async fn json_within_messages_capped<T: DeserializeOwned>(
		&self,
		limit: Duration,
		max_answer: usize,
		method: Method,
		path: &str,
		body: Option<&(impl Serialize + Sync)>,
	) -> Result<T, FleetError> {
		let body = encode(body)?;
		let request = self.request(method, path, body);
		with_timeout(limit, async {
			let resp = request?.await?;
			let status = resp.status();
			let bytes = read_limited(resp.into_body(), max_answer).await?;
			if status.is_success() {
				return serde_json::from_slice(&bytes)
					.map_err(unavailable("decode agent response"));
			}
			let message = serde_json::from_slice::<proto::ErrorBody>(&bytes)
				.ok()
				.map(|b| b.error);
			if let Some(message) = message {
				Err(FleetError::Invalid(message))
			} else {
				tracing::warn!(%status, "agent returned an error");
				Err(FleetError::Unavailable)
			}
		})
		.await
	}

	/// Expects a 2xx response and ignores its body.
	///
	/// # Errors
	/// See [`AgentClient::json`].
	pub async fn send(&self, method: Method, path: &str) -> Result<(), FleetError> {
		self.send_within(REQUEST_TIMEOUT, method, path).await
	}

	/// [`AgentClient::send`] for a call the agent may take longer than usual to answer.
	///
	/// # Errors
	/// As [`AgentClient::send`].
	pub async fn send_within(
		&self,
		limit: Duration,
		method: Method,
		path: &str,
	) -> Result<(), FleetError> {
		let request = self.request(method, path, None);
		with_timeout(limit, async {
			let resp = ok_or_error(request?.await?).await?;
			drain(resp).await
		})
		.await
	}

	/// [`AgentClient::send`], where an error the agent explains is returned with its words
	/// (`Failed`) instead of as `Unavailable`: for a caller that tells a person why.
	///
	/// # Errors
	/// See [`AgentClient::json`]; `Failed` for a 5xx the agent gave a reason for.
	pub async fn send_reasoned(&self, method: Method, path: &str) -> Result<(), FleetError> {
		let request = self.request(method, path, None);
		with_timeout(REQUEST_TIMEOUT, async {
			let resp = ok_or_reason(request?.await?).await?;
			drain(resp).await
		})
		.await
	}

	/// Like [`AgentClient::send`], with a JSON request body.
	///
	/// # Errors
	/// See [`AgentClient::json`].
	pub async fn send_json(
		&self,
		method: Method,
		path: &str,
		body: &(impl Serialize + Sync),
	) -> Result<(), FleetError> {
		self.send_json_within(REQUEST_TIMEOUT, method, path, body)
			.await
	}

	async fn send_json_within(
		&self,
		limit: Duration,
		method: Method,
		path: &str,
		body: &(impl Serialize + Sync),
	) -> Result<(), FleetError> {
		let body = encode(Some(body))?;
		let request = self.request(method, path, body);
		with_timeout(limit, async {
			let resp = ok_or_error(request?.await?).await?;
			drain(resp).await
		})
		.await
	}

	/// Starts an NDJSON stream. There is no overall timeout: callers cancel by
	/// dropping the stream, which closes the connection.
	///
	/// # Errors
	/// Fails before the first event if the request is rejected; later failures
	/// are yielded as stream items.
	pub async fn stream(
		&self,
		method: Method,
		path: &str,
		body: Option<&(impl Serialize + Sync)>,
	) -> Result<BoxStream<'static, Result<proto::Event, FleetError>>, FleetError> {
		let body = encode(body)?;
		let request = self.request(method, path, body)?;
		self.events_of(request).await
	}

	pub(crate) async fn events_of(
		&self,
		request: impl Future<Output = Result<Response<Incoming>, FleetError>>,
	) -> Result<BoxStream<'static, Result<proto::Event, FleetError>>, FleetError> {
		let resp = ok_or_error(request.await?).await?;
		let state = StreamState {
			body: resp.into_body(),
			lines: LineSplitter::new(MAX_LINE_BYTES),
			done: false,
			_tunnel: self.keep_alive.clone(),
		};
		Ok(futures_util::stream::unfold(state, next_event).boxed())
	}

	/// Refuses to send a mount an older agent would turn into an empty named volume.
	///
	/// [`AgentClient::require_volume_sources`], only when `volumes` has a mount that needs it.
	///
	/// # Errors
	/// As [`AgentClient::require_volume_sources`].
	pub async fn require_sources(&self, volumes: &[proto::VolumeMount]) -> Result<(), FleetError> {
		if volumes.iter().all(|v| v.source.is_named()) {
			return Ok(());
		}
		self.require_volume_sources().await
	}

	/// Whether the agent mounts volume sources and tmpfs.
	///
	/// # Errors
	/// It is too old, named by its version, or does not answer.
	pub async fn require_volume_sources(&self) -> Result<(), FleetError> {
		let health = self.health().await?;
		if health
			.features
			.iter()
			.any(|f| f == proto::FEATURE_VOLUME_SOURCES)
		{
			return Ok(());
		}
		Err(FleetError::Conflict(format!(
			"this server's agent (version {}) is too old to mount volume sources and tmpfs volumes: update podkit-agent",
			health.version
		)))
	}

	/// Refuses to send a container whose outbound limits are required to an agent that would
	/// ignore them.
	///
	/// # Errors
	/// `Unenforced` when the agent is too old, or it does not answer.
	pub async fn require_egress(&self, stamp: Option<&proto::Egress>) -> Result<(), FleetError> {
		if stamp.is_none_or(|e| !e.required) {
			return Ok(());
		}
		let health = self.health().await?;
		if health.features.iter().any(|f| f == proto::FEATURE_EGRESS) {
			return Ok(());
		}
		Err(FleetError::Unenforced(
			"this server's agent is too old to apply the outbound limits of this team: update the agent, or set the outbound policy to best effort".to_owned(),
		))
	}

	/// Connects and returns a future for the response head. Connecting and
	/// building the request happen here so the returned future owns no borrow
	/// of `self`.
	pub(crate) fn request(
		&self,
		method: Method,
		path: &str,
		body: Option<Bytes>,
	) -> Result<impl Future<Output = Result<Response<Incoming>, FleetError>> + use<>, FleetError>
	{
		let route = path
			.split(['?', '#'])
			.next()
			.unwrap_or(path)
			.trim_end_matches('/');
		if LAUNCH_PATHS.contains(&route) {
			tracing::error!(path, "a container was requested without the quota guard");
			return Err(FleetError::Internal);
		}
		self.send_request(method, path, body)
	}

	/// [`AgentClient::request`] without the refusal of launch paths: only the launch methods call
	/// it.
	pub(crate) fn send_request(
		&self,
		method: Method,
		path: &str,
		body: Option<Bytes>,
	) -> Result<impl Future<Output = Result<Response<Incoming>, FleetError>> + use<>, FleetError>
	{
		let mut builder = Request::builder()
			.method(method)
			.uri(path)
			.header(HOST, "agent");
		if body.is_some() {
			builder = builder.header(CONTENT_TYPE, "application/json");
		}
		let request = builder
			.body(Full::new(body.unwrap_or_default()))
			.map_err(|e| {
				tracing::error!(error = %e, path, "invalid agent request");
				FleetError::Internal
			})?;
		let socket = self.socket.clone();
		Ok(async move {
			let stream = UnixStream::connect(&socket)
				.await
				.map_err(unavailable("connect to agent"))?;
			let (mut sender, conn) = http1::handshake::<_, Full<Bytes>>(TokioIo::new(stream))
				.await
				.map_err(unavailable("agent handshake"))?;
			tokio::spawn(async move {
				if let Err(e) = conn.await {
					tracing::debug!(error = %e, "agent connection closed with error");
				}
			});
			sender
				.send_request(request)
				.await
				.map_err(unavailable("agent request"))
		})
	}
}

pub(crate) fn encode(body: Option<&impl Serialize>) -> Result<Option<Bytes>, FleetError> {
	body.map(|b| {
		serde_json::to_vec(b).map(Bytes::from).map_err(|e| {
			tracing::error!(error = %e, "failed to encode agent request body");
			FleetError::Internal
		})
	})
	.transpose()
}

pub(crate) async fn with_timeout<T>(
	limit: Duration,
	fut: impl Future<Output = Result<T, FleetError>>,
) -> Result<T, FleetError> {
	tokio::time::timeout(limit, fut).await.unwrap_or_else(|_| {
		tracing::warn!(?limit, "agent request timed out");
		Err(FleetError::Unavailable)
	})
}

pub(crate) fn unavailable<E: Display>(what: &'static str) -> impl FnOnce(E) -> FleetError {
	move |e| {
		tracing::warn!(error = %e, "{what} failed");
		FleetError::Unavailable
	}
}

pub(crate) async fn drain(resp: Response<Incoming>) -> Result<(), FleetError> {
	answer_bytes(resp).await.map(drop)
}

pub(crate) async fn answer_bytes(resp: Response<Incoming>) -> Result<Bytes, FleetError> {
	read_limited(resp.into_body(), MAX_ANSWER_BYTES).await
}

pub(crate) async fn read_limited<B>(body: B, max: usize) -> Result<Bytes, FleetError>
where
	B: hyper::body::Body<Data = Bytes>,
	B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
	Limited::new(body, max)
		.collect()
		.await
		.map(http_body_util::Collected::to_bytes)
		.map_err(|e| {
			let too_long = e
				.downcast_ref::<http_body_util::LengthLimitError>()
				.is_some();
			if too_long {
				return FleetError::Failed(format!(
					"the agent's answer is longer than {} MiB, which podkit does not read",
					max / (1024 * 1024)
				));
			}
			unavailable("read agent response")(e)
		})
}

/// Passes 2xx responses through; maps everything else per the agent error contract.
pub(crate) async fn ok_or_error(
	resp: Response<Incoming>,
) -> Result<Response<Incoming>, FleetError> {
	classify(resp, false).await
}

/// [`ok_or_error`] for a caller that shows the reason: a 5xx the agent explains is `Failed`.
pub(crate) async fn ok_or_reason(
	resp: Response<Incoming>,
) -> Result<Response<Incoming>, FleetError> {
	classify(resp, true).await
}

/// What the agent said, as one line a person can read: its first line only (Podman's detail
/// follows it; a lone carriage return ends it too), with everything between `://` and the last
/// `@` before the next space or quote dropped (a URL's credentials, whatever characters the
/// password has), no control characters, at most 300 characters.
pub(crate) fn reason_of(message: &str) -> String {
	let first = message.split(['\n', '\r']).next().unwrap_or_default();
	let mut clean = String::with_capacity(first.len());
	let mut rest = first;
	while let Some(at) = rest.find("://") {
		let (head, tail) = rest.split_at(at + 3);
		clean.push_str(head);
		let end = tail
			.find(|c: char| c.is_whitespace() || c == '"' || c == '\'')
			.unwrap_or(tail.len());
		let authority = &tail[..end];
		clean.push_str(
			authority
				.rsplit_once('@')
				.map_or(authority, |(_, host)| host),
		);
		rest = &tail[end..];
	}
	clean.push_str(rest);
	clean
		.chars()
		.map(|c| if c.is_control() { ' ' } else { c })
		.take(300)
		.collect::<String>()
		.trim()
		.to_owned()
}

async fn classify(
	resp: Response<Incoming>,
	reasoned: bool,
) -> Result<Response<Incoming>, FleetError> {
	let status = resp.status();
	if status.is_success() {
		return Ok(resp);
	}
	let bytes = Limited::new(resp.into_body(), MAX_ERROR_BODY_BYTES)
		.collect()
		.await
		.map(http_body_util::Collected::to_bytes)
		.unwrap_or_default();
	let message = serde_json::from_slice::<proto::ErrorBody>(&bytes)
		.ok()
		.map(|b| b.error);
	Err(match (status, message) {
		(StatusCode::CONFLICT | StatusCode::TOO_MANY_REQUESTS, Some(message)) => {
			FleetError::Conflict(message)
		}
		(StatusCode::NOT_FOUND, Some(message)) => FleetError::Invalid(message),
		(status, Some(message)) if reasoned && status.is_server_error() => {
			tracing::warn!(%status, "agent returned an error: {message}");
			FleetError::Failed(reason_of(&message))
		}
		_ => {
			tracing::warn!(%status, body = %String::from_utf8_lossy(&bytes), "agent returned an error");
			FleetError::Unavailable
		}
	})
}

struct StreamState {
	body: Incoming,
	lines: LineSplitter,
	done: bool,
	_tunnel: Option<Arc<dyn Any + Send + Sync>>,
}

async fn next_event(
	mut st: StreamState,
) -> Option<(Result<proto::Event, FleetError>, StreamState)> {
	loop {
		if st.done {
			return None;
		}
		match st.lines.next_line() {
			Ok(Some(line)) => {
				let event = parse_event(&line);
				st.done = event.is_err();
				return Some((event, st));
			}
			Ok(None) => {}
			Err(e) => {
				st.done = true;
				return Some((Err(unavailable("read agent stream")(e)), st));
			}
		}
		match st.body.frame().await {
			Some(Ok(frame)) => {
				if let Ok(data) = frame.into_data() {
					st.lines.push(&data);
				}
			}
			Some(Err(e)) => {
				st.done = true;
				return Some((Err(unavailable("read agent stream")(e)), st));
			}
			None => {
				st.done = true;
				return st.lines.finish().map(|line| (parse_event(&line), st));
			}
		}
	}
}

fn parse_event(line: &[u8]) -> Result<proto::Event, FleetError> {
	serde_json::from_slice(line).map_err(unavailable("decode agent event"))
}

#[derive(Debug, PartialEq, Eq)]
struct LineTooLong(usize);

impl Display for LineTooLong {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "line exceeds {} bytes", self.0)
	}
}

fn trim_cr(line: Bytes) -> Bytes {
	if line.ends_with(b"\r") {
		line.slice(..line.len() - 1)
	} else {
		line
	}
}

/// Splits a byte stream into newline-terminated lines across arbitrary chunk
/// boundaries.
struct LineSplitter {
	buf: BytesMut,
	max_line: usize,
}

impl LineSplitter {
	fn new(max_line: usize) -> Self {
		Self {
			buf: BytesMut::new(),
			max_line,
		}
	}

	fn push(&mut self, chunk: &[u8]) {
		self.buf.extend_from_slice(chunk);
	}

	/// Next complete non-empty line without its terminator, or `None` when more
	/// bytes are needed.
	fn next_line(&mut self) -> Result<Option<Bytes>, LineTooLong> {
		loop {
			let Some(end) = self.buf.iter().position(|&b| b == b'\n') else {
				return if self.buf.len() > self.max_line {
					Err(LineTooLong(self.max_line))
				} else {
					Ok(None)
				};
			};
			if end > self.max_line {
				return Err(LineTooLong(self.max_line));
			}
			let line = trim_cr(self.buf.split_to(end + 1).freeze().slice(..end));
			if !line.is_empty() {
				return Ok(Some(line));
			}
		}
	}

	/// The unterminated trailing line at end of stream, if any.
	fn finish(&mut self) -> Option<Bytes> {
		let rest = trim_cr(self.buf.split().freeze());
		(!rest.is_empty()).then_some(rest)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn an_agents_reason_is_one_short_line_without_credentials() {
		assert_eq!(
			reason_of("ingress setup failed: Permission denied\u{1b}[0m\nlistening on /run/x"),
			"ingress setup failed: Permission denied [0m"
		);
		assert_eq!(
			reason_of("pull https://bob:s3cret@registry.example.com/img failed: denied"),
			"pull https://registry.example.com/img failed: denied"
		);
		assert_eq!(
			reason_of("a http://u:p@h b https://x:y@z"),
			"a http://h b https://z"
		);
		assert_eq!(reason_of("first\rsecond"), "first");
		assert_eq!(
			reason_of("pull https://user:pa/ss@h.example/x failed"),
			"pull https://h.example/x failed"
		);
		assert_eq!(reason_of(&"x".repeat(900)).len(), 300);
	}

	fn drain_lines(s: &mut LineSplitter) -> Vec<String> {
		let mut out = Vec::new();
		while let Some(line) = s.next_line().unwrap() {
			out.push(String::from_utf8(line.to_vec()).unwrap());
		}
		out
	}

	#[tokio::test]
	async fn an_answer_over_the_cap_is_refused_and_one_at_the_cap_is_read() {
		let at_cap = Full::new(Bytes::from(vec![b'x'; 1024]));
		assert_eq!(read_limited(at_cap, 1024).await.unwrap().len(), 1024);
		let over = Full::new(Bytes::from(vec![b'x'; 1025]));
		let refused = read_limited(over, 1024).await.unwrap_err();
		assert!(matches!(refused, FleetError::Failed(_)), "{refused:?}");
		assert_eq!(
			refused.to_string(),
			"the agent's answer is longer than 0 MiB, which podkit does not read"
		);
		let over = Full::new(Bytes::from(vec![b'x'; 2 * 1024 * 1024 + 1]));
		assert_eq!(
			read_limited(over, 2 * 1024 * 1024)
				.await
				.unwrap_err()
				.to_string(),
			"the agent's answer is longer than 2 MiB, which podkit does not read"
		);
	}

	#[test]
	fn line_split_across_chunks() {
		let mut s = LineSplitter::new(64);
		s.push(b"{\"a\":");
		assert_eq!(drain_lines(&mut s), Vec::<String>::new());
		s.push(b"1}\n");
		assert_eq!(drain_lines(&mut s), ["{\"a\":1}"]);
		assert_eq!(s.finish(), None);
	}

	#[test]
	fn multiple_lines_in_one_chunk() {
		let mut s = LineSplitter::new(64);
		s.push(b"one\ntwo\r\n\nthree\n");
		assert_eq!(drain_lines(&mut s), ["one", "two", "three"]);
	}

	#[test]
	fn trailing_partial_line_is_returned_by_finish() {
		let mut s = LineSplitter::new(64);
		s.push(b"one\ntwo");
		assert_eq!(drain_lines(&mut s), ["one"]);
		assert_eq!(s.finish().as_deref(), Some(&b"two"[..]));
		assert_eq!(s.finish(), None);
	}

	#[test]
	fn over_cap_line_is_an_error() {
		let mut s = LineSplitter::new(4);
		s.push(b"abcdef");
		assert_eq!(s.next_line(), Err(LineTooLong(4)));

		let mut s = LineSplitter::new(4);
		s.push(b"abcdef\n");
		assert_eq!(s.next_line(), Err(LineTooLong(4)));
	}

	#[test]
	fn line_at_cap_is_accepted() {
		let mut s = LineSplitter::new(4);
		s.push(b"abcd\n");
		assert_eq!(s.next_line().unwrap().as_deref(), Some(&b"abcd"[..]));
	}
}
