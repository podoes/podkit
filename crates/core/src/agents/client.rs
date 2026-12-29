use std::fmt::Display;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::http::{Method, StatusCode};
use bytes::{Bytes, BytesMut};
use futures_util::StreamExt;
use futures_util::stream::BoxStream;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::header::{CONTENT_TYPE, HOST};
use hyper::{Request, Response, client::conn::http1};
use hyper_util::rt::TokioIo;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::net::UnixStream;

use super::tunnel::SshTunnel;
use crate::error::ServerError;
use crate::quotas::guard::Admitted;

/// What `GET /v1/podgate/events` answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PodgateEventsAnswer {
	/// The batch, and what in it could not be read. An entry with a readable `seq` stays in the
	/// batch as [`proto::PodgateEvent::Other`], so the position moves past it.
	Events(proto::PodgateEvents, Vec<MalformedEvent>),
	/// `after` is older than the agent keeps, or from another boot.
	Gone(proto::PodgateEventsGone),
}

/// An entry of the agent's event log that this build cannot read: a kind it knows with fields it
/// does not, from an agent of another version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MalformedEvent {
	/// Its position in the agent's log, when it has one.
	pub seq: Option<u64>,
	pub why: String,
}

/// A batch read entry by entry, so that one entry that does not parse costs that entry and not
/// the batch.
#[derive(serde::Deserialize)]
struct LenientEvents {
	boot_id: String,
	#[serde(default)]
	latest: u64,
	events: Vec<serde_json::Value>,
}

fn lenient_events(
	bytes: &[u8],
) -> Result<(proto::PodgateEvents, Vec<MalformedEvent>), serde_json::Error> {
	let LenientEvents {
		boot_id,
		latest,
		events,
	} = serde_json::from_slice(bytes)?;
	let mut kept = Vec::with_capacity(events.len());
	let mut malformed = Vec::new();
	for value in events {
		let seq = value.get("seq").and_then(serde_json::Value::as_u64);
		match serde_json::from_value::<proto::PodgateEventRecord>(value) {
			Ok(record) => kept.push(record),
			Err(e) => {
				if let Some(seq) = seq {
					kept.push(proto::PodgateEventRecord {
						seq,
						at: 0,
						event: proto::PodgateEvent::Other,
					});
				}
				malformed.push(MalformedEvent {
					seq,
					why: e.to_string(),
				});
			}
		}
	}
	Ok((
		proto::PodgateEvents {
			boot_id,
			latest,
			events: kept,
		},
		malformed,
	))
}

/// The requests that create a container from a spec carrying limits. They go through
/// [`AgentClient::deploy`], [`AgentClient::cron_run`] and [`AgentClient::build`], which take what
/// [`crate::quotas::guard`] admitted; every other method of the client refuses them.
const LAUNCH_PATHS: [&str; 4] = ["/v1/deploy", "/v1/cron/run", "/v1/build", "/v1/sandboxes"];

const HEALTH_TIMEOUT: Duration = Duration::from_secs(5);
/// `df` and `nvidia-smi` may each take a few seconds on a busy host.
const HARDWARE_TIMEOUT: Duration = Duration::from_secs(20);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(if cfg!(test) { 10 } else { 30 });
/// How long a person's proxy setup waits: it may begin with a pull of the proxy's image, which
/// the agent bounds at ten minutes. The agent finishes the setup whether the caller waits or not.
const INGRESS_TIMEOUT: Duration = Duration::from_mins(11);
/// A DNS provider test looks up the zone (10 s), calls the provider twice (8 s each) and waits up
/// to 38 s twice for a name server to show and drop the record: 102 s at the worst.
const DNS_TEST_TIMEOUT: Duration = Duration::from_secs(120);
/// The helper runs `nft`, which takes a moment on a big ruleset.
const FIREWALL_TIMEOUT: Duration = Duration::from_secs(25);
/// A scan exports the image and runs two containers; the biggest images take minutes.
const SCAN_TIMEOUT: Duration = Duration::from_mins(25);
/// Removing layers one by one on a big cache takes a while.
const PRUNE_TIMEOUT: Duration = Duration::from_mins(5);
/// The agent pulls the `cloudflared` image before it answers.
const TUNNEL_TIMEOUT: Duration = Duration::from_mins(3);
/// Shipping WAL compresses and uploads a few dozen segments of 16 MiB in one call.
const WAL_SHIP_TIMEOUT: Duration = Duration::from_mins(10);
const MAX_LINE_BYTES: usize = 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
/// The most a successful answer of an agent is read for: an agent is another host's program, and
/// what it sends is held in memory until it is decoded.
const MAX_ANSWER_BYTES: usize = 32 * 1024 * 1024;
/// A scan answer holds the whole `CycloneDX` SBOM as a JSON string next to the findings. The agent
/// refuses a scanner output over 64 MiB, and escaping the quotes in it can make it several times
/// longer in the answer, so the scan call reads up to eight times that.
const MAX_SCAN_ANSWER_BYTES: usize = 512 * 1024 * 1024;

/// An open terminal on an agent: the WebSocket, plus the tunnel it runs through (kept
/// alive while the shell is).
pub struct AgentTerminal {
	pub socket: tokio_tungstenite::WebSocketStream<UnixStream>,
	_tunnel: Option<Arc<SshTunnel>>,
}

/// Who asks the agent to set the reverse proxy up, which decides how long the call waits.
/// A setup runs detached on the agent, so giving up early loses nothing: the work goes on and
/// whoever asked repeats the call (and gets the answer) later.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngressCall {
	/// A switch a person waits for, from the task that outlives its request. Waits up to
	/// [`INGRESS_TIMEOUT`] and queues behind a running setup.
	Switch,
	/// The 30 s status sync: waits as any other call of it does, and is answered `409`
	/// ([`proto::INGRESS_SETUP_BUSY`]) instead of queueing while a setup runs, so one stuck
	/// agent cannot hold up the sweep of every other server.
	Sweep,
	/// A best-effort nudge (a tunnel change): waits as an ordinary call does and queues.
	BestEffort,
}

/// Talks to one server's agent over its unix socket.
#[derive(Clone)]
pub struct AgentClient {
	socket: PathBuf,
	/// Keeps a remote tunnel (and its socket file) alive while requests and
	/// streams made through this client are in flight.
	tunnel: Option<Arc<SshTunnel>>,
}

impl AgentClient {
	pub(super) fn new(socket: PathBuf, tunnel: Option<Arc<SshTunnel>>) -> Self {
		Self { socket, tunnel }
	}

	/// A client for an agent on a unix socket of this machine, with no tunnel: the other
	/// agent of a test, or a second agent run by hand next to the first.
	#[must_use]
	#[cfg(test)]
	pub fn at(socket: PathBuf) -> Self {
		Self::new(socket, None)
	}

	/// What the layer cache of builds on this server takes.
	///
	/// # Errors
	/// See [`AgentClient::health`].
	pub async fn build_cache(&self) -> Result<proto::BuildCacheInfo, ServerError> {
		self.json_within(
			HARDWARE_TIMEOUT,
			Method::GET,
			"/v1/build-cache",
			None::<&()>,
		)
		.await
	}

	/// Prunes the layer cache down to `max_bytes` (0 empties it).
	///
	/// # Errors
	/// See [`AgentClient::health`].
	pub async fn prune_build_cache(
		&self,
		max_bytes: u64,
	) -> Result<proto::BuildCachePruned, ServerError> {
		self.json_within(
			PRUNE_TIMEOUT,
			Method::POST,
			"/v1/build-cache/prune",
			Some(&proto::BuildCachePrune { max_bytes }),
		)
		.await
	}

	/// The image `reference` as a tar archive, and its content id. The body is streamed:
	/// nothing is held in memory.
	///
	/// # Errors
	/// `Validation` with the agent's message when the server has no such image; see
	/// [`AgentClient::health`] otherwise. A failure halfway shows as an `Err` item.
	pub async fn export_image(
		&self,
		reference: &str,
	) -> Result<(String, BoxStream<'static, Result<Bytes, ServerError>>), ServerError> {
		let path = format!("/v1/images/export?reference={}", urlencode(reference));
		let resp = ok_or_error(self.request(Method::GET, &path, None)?.await?).await?;
		let id = resp
			.headers()
			.get(proto::IMAGE_ID_HEADER)
			.and_then(|v| v.to_str().ok())
			.map(str::to_owned)
			.ok_or_else(|| {
				tracing::warn!("agent sent an image without its id");
				ServerError::AgentUnavailable
			})?;
		let tunnel = self.tunnel.clone();
		let body = http_body_util::BodyStream::new(resp.into_body())
			.filter_map(move |frame| {
				let _keep = &tunnel;
				std::future::ready(match frame {
					Ok(frame) => frame.into_data().ok().map(Ok),
					Err(e) => Some(Err(unavailable("read the image")(e))),
				})
			})
			.boxed();
		Ok((id, body))
	}

	/// Sends `body` as the request body, unbuffered and with no overall timeout.
	async fn upload(
		&self,
		method: Method,
		uri: String,
		content_type: &str,
		body: BoxStream<'static, Result<Bytes, ServerError>>,
	) -> Result<Response<Incoming>, ServerError> {
		use http_body_util::StreamBody;
		let body = StreamBody::new(body.map(|chunk| {
			chunk
				.map(hyper::body::Frame::data)
				.map_err(|e| std::io::Error::other(e.to_string()))
		}))
		.boxed_unsync();
		let request = Request::builder()
			.method(method)
			.uri(uri)
			.header(HOST, "agent")
			.header(CONTENT_TYPE, content_type)
			.body(body)
			.map_err(|e| {
				tracing::error!(error = %e, "invalid agent request");
				ServerError::Internal
			})?;
		let stream = UnixStream::connect(&self.socket)
			.await
			.map_err(unavailable("connect to agent"))?;
		let (mut sender, conn) = http1::handshake::<
			_,
			http_body_util::combinators::UnsyncBoxBody<Bytes, std::io::Error>,
		>(TokioIo::new(stream))
		.await
		.map_err(unavailable("agent handshake"))?;
		tokio::spawn(async move {
			if let Err(e) = conn.await {
				tracing::debug!(error = %e, "agent connection closed with error");
			}
		});
		let resp = sender
			.send_request(request)
			.await
			.map_err(unavailable("agent request"))?;
		ok_or_error(resp).await
	}

	/// Refuses to start a bundle transfer with an agent that has no route for it.
	///
	/// # Errors
	/// It is too old, named by its version, or does not answer.
	pub async fn require_bundle(&self, server: &str) -> Result<(), ServerError> {
		let health = self.health().await?;
		if health
			.features
			.iter()
			.any(|f| f == proto::bundle::FEATURE_BUNDLE)
		{
			return Ok(());
		}
		Err(ServerError::Conflict(format!(
			"the agent of {server} (version {}) is too old to export or import data: update podkit-agent",
			health.version
		)))
	}

	/// The staged file at `path`, streamed.
	///
	/// # Errors
	/// As [`AgentClient::export_image`].
	pub async fn bundle_read(
		&self,
		path: &str,
	) -> Result<BoxStream<'static, Result<Bytes, ServerError>>, ServerError> {
		let uri = format!("/v1/bundle/file?path={}", urlencode(path));
		let resp = ok_or_error(self.request(Method::GET, &uri, None)?.await?).await?;
		let tunnel = self.tunnel.clone();
		Ok(http_body_util::BodyStream::new(resp.into_body())
			.filter_map(move |frame| {
				let _keep = &tunnel;
				std::future::ready(match frame {
					Ok(frame) => frame.into_data().ok().map(Ok),
					Err(e) => Some(Err(unavailable("read a bundle file")(e))),
				})
			})
			.boxed())
	}

	/// Stages `body` on this server, which refuses it past `size` bytes or `raw_bytes`
	/// inflated.
	///
	/// # Errors
	/// As [`AgentClient::import_image`].
	pub async fn bundle_write(
		&self,
		name: &str,
		size: u64,
		raw_bytes: u64,
		body: BoxStream<'static, Result<Bytes, ServerError>>,
	) -> Result<proto::bundle::StagedFile, ServerError> {
		let uri = format!(
			"/v1/bundle/file?name={}&size={size}&raw_bytes={raw_bytes}",
			urlencode(name)
		);
		let resp = self
			.upload(Method::PUT, uri, "application/gzip", body)
			.await?;
		let bytes = resp
			.into_body()
			.collect()
			.await
			.map_err(unavailable("read agent response"))?
			.to_bytes();
		serde_json::from_slice(&bytes).map_err(|e| {
			tracing::warn!("agent answered a staged file badly: {e}");
			ServerError::AgentUnavailable
		})
	}

	/// Size and checksums of a file the agent made.
	///
	/// # Errors
	/// See [`AgentClient::health`].
	pub async fn bundle_measure(
		&self,
		path: &str,
	) -> Result<proto::bundle::StagedFile, ServerError> {
		// Reading the whole file back takes as long as the file is big.
		self.json_within(
			Duration::from_secs(3600),
			Method::POST,
			"/v1/bundle/measure",
			Some(&proto::bundle::StagedPath {
				path: path.to_owned(),
			}),
		)
		.await
	}

	/// Removes a staged file.
	///
	/// # Errors
	/// See [`AgentClient::health`].
	pub async fn bundle_delete(&self, path: &str) -> Result<(), ServerError> {
		let uri = format!("/v1/bundle/file?path={}", urlencode(path));
		self.send(Method::DELETE, &uri).await
	}

	/// Loads the archive `body` on this server as `reference` and returns the content id of
	/// the image it now has. There is no overall timeout: a big image takes as long as the
	/// wire does, and dropping the future closes the connection, which stops the load.
	///
	/// # Errors
	/// See [`AgentClient::health`]; the source stream failing is an error too.
	pub async fn import_image(
		&self,
		reference: &str,
		body: BoxStream<'static, Result<Bytes, ServerError>>,
	) -> Result<proto::ImageImported, ServerError> {
		let uri = format!("/v1/images/import?reference={}", urlencode(reference));
		let resp = self
			.upload(Method::POST, uri, "application/x-tar", body)
			.await?;
		let bytes = resp
			.into_body()
			.collect()
			.await
			.map_err(unavailable("read agent response"))?
			.to_bytes();
		serde_json::from_slice(&bytes).map_err(unavailable("decode agent response"))
	}

	/// # Errors
	/// `AgentUnavailable` if the agent cannot be reached or answers badly.
	pub async fn health(&self) -> Result<proto::Health, ServerError> {
		self.json_within(HEALTH_TIMEOUT, Method::GET, "/v1/health", None::<&()>)
			.await
	}

	/// # Errors
	/// See [`AgentClient::health`].
	pub async fn hardware(&self) -> Result<proto::Hardware, ServerError> {
		self.json_within(HARDWARE_TIMEOUT, Method::GET, "/v1/hardware", None::<&()>)
			.await
	}

	/// One live sample of the host and its containers.
	///
	/// # Errors
	/// See [`AgentClient::health`].
	pub async fn stats(&self) -> Result<proto::Stats, ServerError> {
		self.json_within(HARDWARE_TIMEOUT, Method::GET, "/v1/stats", None::<&()>)
			.await
	}

	/// Restarts, OOM kills and crashes of podkit containers in `since..until` (unix seconds),
	/// from Podman's event log.
	///
	/// # Errors
	/// See [`AgentClient::health`].
	pub async fn events(
		&self,
		since: i64,
		until: i64,
	) -> Result<Vec<proto::ContainerEvent>, ServerError> {
		self.json_within(
			HARDWARE_TIMEOUT,
			Method::GET,
			&format!("/v1/events?since={since}&until={until}"),
			None::<&()>,
		)
		.await
	}

	/// Connections, size and activity of the database containers in `targets`. A database
	/// that does not answer is missing from the reply.
	///
	/// # Errors
	/// See [`AgentClient::health`].
	pub async fn db_stats(
		&self,
		targets: Vec<proto::DbStatsTarget>,
	) -> Result<Vec<proto::DbStat>, ServerError> {
		self.json_within(
			HARDWARE_TIMEOUT,
			Method::POST,
			"/v1/db-stats",
			Some(&proto::DbStatsRequest { targets }),
		)
		.await
	}

	/// One request to the firewall helper on the server, through the agent. A server without
	/// the helper is answered as `not_installed`.
	///
	/// # Errors
	/// `Validation` carrying the agent's message when it cannot reach the helper; see
	/// [`AgentClient::health`] otherwise.
	pub async fn firewall(
		&self,
		request: &podkit_firewall::protocol::Request,
	) -> Result<podkit_firewall::protocol::Response, ServerError> {
		self.json_within_messages(
			FIREWALL_TIMEOUT,
			Method::POST,
			"/v1/firewall",
			Some(request),
		)
		.await
	}

	/// Searches the container logs the agent keeps.
	///
	/// # Errors
	/// `Validation` carrying the agent's message for a query it refuses (a regular expression
	/// that does not compile); see [`AgentClient::health`] otherwise.
	pub async fn log_search(
		&self,
		req: &proto::LogSearchRequest,
	) -> Result<proto::LogSearchResult, ServerError> {
		self.json_within_messages(REQUEST_TIMEOUT, Method::POST, "/v1/logs/search", Some(req))
			.await
	}

	/// Tells the agent how long and how much to keep, and where to forward.
	///
	/// # Errors
	/// See [`AgentClient::json`].
	pub async fn log_config(&self, config: &proto::LogConfig) -> Result<(), ServerError> {
		self.send_json(Method::PUT, "/v1/logs/config", config).await
	}

	/// Tells the agent which applications of its server log their requests.
	///
	/// # Errors
	/// See [`AgentClient::json`].
	pub async fn request_log_config(
		&self,
		config: &proto::requests::RequestLogConfig,
	) -> Result<proto::requests::RequestLogStatus, ServerError> {
		self.json_within(
			REQUEST_TIMEOUT,
			Method::PUT,
			"/v1/requests/config",
			Some(config),
		)
		.await
	}

	/// Searches one application's request log.
	///
	/// # Errors
	/// See [`AgentClient::json`].
	pub async fn request_search(
		&self,
		req: &proto::requests::RequestSearchRequest,
	) -> Result<proto::requests::RequestSearchResult, ServerError> {
		self.json_within_messages(
			REQUEST_TIMEOUT,
			Method::POST,
			"/v1/requests/search",
			Some(req),
		)
		.await
	}

	/// What the agent's log store holds and how forwarding is doing.
	///
	/// # Errors
	/// See [`AgentClient::health`].
	pub async fn log_status(&self) -> Result<proto::LogStatus, ServerError> {
		self.json_within(HEALTH_TIMEOUT, Method::GET, "/v1/logs/status", None::<&()>)
			.await
	}

	/// Which image id a reference names on the server.
	///
	/// # Errors
	/// `Validation` carrying the agent's message when the image is missing;
	/// see [`AgentClient::health`] otherwise.
	pub async fn scan_resolve(&self, image: &str) -> Result<String, ServerError> {
		let body = proto::ScanResolveRequest {
			image: image.to_owned(),
		};
		let resp: proto::ScanResolveResponse = self
			.json_within_messages(
				REQUEST_TIMEOUT,
				Method::POST,
				"/v1/scan/resolve",
				Some(&body),
			)
			.await?;
		Ok(resp.image_id)
	}

	/// Which digest an image tag names at its registry now, asked from this server (the place
	/// its pulls come from), with the digests of the image it runs.
	///
	/// # Errors
	/// `Validation` carrying the agent's message when the registry cannot be asked; see
	/// [`AgentClient::health`] otherwise (an agent too old for the request is unavailable).
	pub async fn image_digest(
		&self,
		req: &proto::ImageDigestRequest,
	) -> Result<proto::ImageDigestResult, ServerError> {
		self.json_within_messages(REQUEST_TIMEOUT, Method::POST, "/v1/image-digest", Some(req))
			.await
	}

	/// Runs a scan (or a rescan from an SBOM). Takes minutes for a big image.
	///
	/// # Errors
	/// `Validation` carrying the agent's message when the scan fails (an
	/// out-of-memory scanner says so); see [`AgentClient::health`] otherwise.
	pub async fn scan(&self, req: &proto::ScanRequest) -> Result<proto::ScanResult, ServerError> {
		self.json_within_messages_capped(
			SCAN_TIMEOUT,
			MAX_SCAN_ANSWER_BYTES,
			Method::POST,
			"/v1/scan",
			Some(req),
		)
		.await
	}

	/// The complete WAL files waiting in the spool of a point-in-time database.
	///
	/// # Errors
	/// See [`AgentClient::health`].
	pub async fn wal_list(&self, container: &str) -> Result<proto::WalList, ServerError> {
		self.json(
			Method::GET,
			&format!("/v1/pitr/{container}/wal"),
			None::<&()>,
		)
		.await
	}

	/// Has the agent upload `req`'s segments through their presigned urls and remove the ones
	/// that arrived from the spool.
	///
	/// # Errors
	/// See [`AgentClient::json_within_messages`].
	pub async fn wal_ship(
		&self,
		container: &str,
		req: &proto::WalShipRequest,
	) -> Result<proto::WalShipped, ServerError> {
		self.json_within_messages(
			WAL_SHIP_TIMEOUT,
			Method::POST,
			&format!("/v1/pitr/{container}/wal/ship"),
			Some(req),
		)
		.await
	}

	/// What podgate's event feed made the agent do since `after` (`GET /v1/podgate/events`).
	///
	/// # Errors
	/// See [`AgentClient::health`].
	pub async fn podgate_events(&self, after: u64) -> Result<PodgateEventsAnswer, ServerError> {
		let request = self.request(
			Method::GET,
			&format!("/v1/podgate/events?after={after}"),
			None,
		);
		with_timeout(REQUEST_TIMEOUT, async {
			let resp = request?.await?;
			let status = resp.status();
			let bytes = answer_bytes(resp).await?;
			if status == StatusCode::GONE {
				return serde_json::from_slice(&bytes)
					.map(PodgateEventsAnswer::Gone)
					.map_err(unavailable("decode agent response"));
			}
			if !status.is_success() {
				tracing::warn!(%status, "agent returned an error");
				return Err(ServerError::AgentUnavailable);
			}
			lenient_events(&bytes)
				.map(|(batch, malformed)| PodgateEventsAnswer::Events(batch, malformed))
				.map_err(unavailable("decode agent response"))
		})
		.await
	}

	/// Like `json_within`, but a non-2xx answer keeps the agent's message.
	async fn json_within_messages<T: DeserializeOwned>(
		&self,
		limit: Duration,
		method: Method,
		path: &str,
		body: Option<&(impl Serialize + Sync)>,
	) -> Result<T, ServerError> {
		self.json_within_messages_capped(limit, MAX_ANSWER_BYTES, method, path, body)
			.await
	}

	/// [`Self::json_within_messages`] for an answer that may be longer than [`MAX_ANSWER_BYTES`].
	async fn json_within_messages_capped<T: DeserializeOwned>(
		&self,
		limit: Duration,
		max_answer: usize,
		method: Method,
		path: &str,
		body: Option<&(impl Serialize + Sync)>,
	) -> Result<T, ServerError> {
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
				Err(ServerError::Validation(message))
			} else {
				tracing::warn!(%status, "agent returned an error");
				Err(ServerError::AgentUnavailable)
			}
		})
		.await
	}

	/// # Errors
	/// See [`AgentClient::health`]; 409 maps to `Conflict`, 404 to `Validation`.
	pub async fn json<T: DeserializeOwned>(
		&self,
		method: Method,
		path: &str,
		body: Option<&(impl Serialize + Sync)>,
	) -> Result<T, ServerError> {
		self.json_within(REQUEST_TIMEOUT, method, path, body).await
	}

	/// What a prune of the host would remove (`POST /v1/host/reclaimable`).
	///
	/// # Errors
	/// See [`AgentClient::json`].
	pub async fn reclaimable(
		&self,
		request: &proto::host::ReclaimableRequest,
	) -> Result<proto::host::Reclaimable, ServerError> {
		self.json(Method::POST, "/v1/host/reclaimable", Some(request))
			.await
	}

	/// Removes what a preview showed (`POST /v1/host/prune`).
	///
	/// # Errors
	/// See [`AgentClient::json`].
	pub async fn prune_host(
		&self,
		request: &proto::host::PruneRequest,
	) -> Result<proto::host::Pruned, ServerError> {
		self.json_within(PRUNE_TIMEOUT, Method::POST, "/v1/host/prune", Some(request))
			.await
	}

	/// Expects a 2xx response and ignores its body.
	///
	/// # Errors
	/// See [`AgentClient::json`].
	pub async fn send(&self, method: Method, path: &str) -> Result<(), ServerError> {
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
	) -> Result<(), ServerError> {
		let request = self.request(method, path, None);
		with_timeout(limit, async {
			let resp = ok_or_error(request?.await?).await?;
			drain(resp).await
		})
		.await
	}

	/// [`AgentClient::send`], where an error the agent explains is returned with its words
	/// (`AgentFailed`) instead of as `AgentUnavailable`: for a caller that tells a person why.
	///
	/// # Errors
	/// See [`AgentClient::json`]; `AgentFailed` for a 5xx the agent gave a reason for.
	pub async fn send_reasoned(&self, method: Method, path: &str) -> Result<(), ServerError> {
		let request = self.request(method, path, None);
		with_timeout(REQUEST_TIMEOUT, async {
			let resp = ok_or_reason(request?.await?).await?;
			drain(resp).await
		})
		.await
	}

	/// Has the agent set the reverse proxy up as `ingress` says (`POST /v1/ingress/ensure`). How
	/// long the call waits, and whether it queues behind a setup that already runs, is `call`.
	///
	/// # Errors
	/// See [`AgentClient::json`]; `Conflict` for [`IngressCall::Sweep`] when the agent is busy.
	pub async fn ensure_ingress(
		&self,
		ingress: &proto::Ingress,
		call: IngressCall,
	) -> Result<(), ServerError> {
		let (limit, path) = match call {
			IngressCall::Switch => (INGRESS_TIMEOUT, "/v1/ingress/ensure"),
			IngressCall::Sweep => (REQUEST_TIMEOUT, "/v1/ingress/ensure?if_idle=true"),
			IngressCall::BestEffort => (REQUEST_TIMEOUT, "/v1/ingress/ensure"),
		};
		let body = encode(Some(ingress))?;
		let request = self.request(Method::POST, path, body);
		with_timeout(limit, async {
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
	) -> Result<(), ServerError> {
		self.send_json_within(REQUEST_TIMEOUT, method, path, body)
			.await
	}

	async fn send_json_within(
		&self,
		limit: Duration,
		method: Method,
		path: &str,
		body: &(impl Serialize + Sync),
	) -> Result<(), ServerError> {
		let body = encode(Some(body))?;
		let request = self.request(method, path, body);
		with_timeout(limit, async {
			let resp = ok_or_error(request?.await?).await?;
			drain(resp).await
		})
		.await
	}

	/// Opens the socket a sandbox's command streams over; the caller sends the command first
	/// (`agent/src/sandbox_stream.rs`). Dropping it kills the command.
	///
	/// # Errors
	/// `AgentUnavailable` when the agent does not take it.
	pub async fn sandbox_stream(&self, container: &str) -> Result<AgentTerminal, ServerError> {
		let stream = with_timeout(HEALTH_TIMEOUT, async {
			UnixStream::connect(&self.socket)
				.await
				.map_err(unavailable("connect to agent"))
		})
		.await?;
		let uri = format!("ws://agent/v1/sandboxes/{container}/exec/stream");
		let handshake = tokio_tungstenite::client_async(uri, stream);
		let (socket, _) = with_timeout(REQUEST_TIMEOUT, async {
			handshake
				.await
				.map_err(unavailable("agent stream handshake"))
		})
		.await?;
		Ok(AgentTerminal {
			socket,
			_tunnel: self.tunnel.clone(),
		})
	}

	/// Opens an interactive shell in `container` and returns the agent's WebSocket (the
	/// frames are described at [`proto::TerminalControl`]). The handshake happens here, so
	/// a container that is gone or not running fails now, before the caller upgrades its
	/// own client. There is no timeout once it is open; dropping the socket ends the shell.
	///
	/// # Errors
	/// `Conflict` when the container is not running, `Validation` when it does not exist,
	/// `AgentUnavailable` otherwise.
	pub async fn terminal(
		&self,
		containers: &str,
		container: &str,
		cols: u16,
		rows: u16,
	) -> Result<AgentTerminal, ServerError> {
		self.socket_to(containers, container, "terminal", cols, rows)
			.await
	}

	/// Opens the socket a command is run over (`GET /v1/containers/{container}/command`).
	///
	/// # Errors
	/// As [`AgentClient::terminal`], and `Conflict` naming `server` when its agent is too old.
	pub async fn exec(
		&self,
		server: &str,
		containers: &str,
		container: &str,
		cols: u16,
		rows: u16,
	) -> Result<AgentTerminal, ServerError> {
		let health = self.health().await?;
		if !health
			.features
			.iter()
			.any(|f| f == proto::FEATURE_TERMINAL_EXEC)
		{
			return Err(ServerError::Conflict(format!(
				"the agent of server {server} (version {}) is too old to run a command: update podkit-agent",
				health.version
			)));
		}
		self.socket_to(containers, container, "command", cols, rows)
			.await
	}

	async fn socket_to(
		&self,
		containers: &str,
		container: &str,
		route: &str,
		cols: u16,
		rows: u16,
	) -> Result<AgentTerminal, ServerError> {
		use tokio_tungstenite::tungstenite::Error as WsError;

		let stream = with_timeout(HEALTH_TIMEOUT, async {
			UnixStream::connect(&self.socket)
				.await
				.map_err(unavailable("connect to agent"))
		})
		.await?;
		let uri = format!("ws://agent{containers}/{container}/{route}?cols={cols}&rows={rows}");
		let handshake = tokio_tungstenite::client_async(uri, stream);
		match with_timeout(REQUEST_TIMEOUT, async { Ok(handshake.await) }).await? {
			Ok((socket, _)) => Ok(AgentTerminal {
				socket,
				_tunnel: self.tunnel.clone(),
			}),
			Err(WsError::Http(resp)) => {
				let message = resp
					.body()
					.as_deref()
					.and_then(|b| serde_json::from_slice::<proto::ErrorBody>(b).ok())
					.map(|b| b.error);
				Err(match (resp.status(), message) {
					(StatusCode::CONFLICT, _) => {
						ServerError::Conflict("The container is not running.".to_owned())
					}
					(StatusCode::NOT_FOUND, _) => {
						ServerError::Validation("The container does not exist.".to_owned())
					}
					(status, message) => {
						tracing::warn!(%status, ?message, "agent refused the terminal");
						ServerError::AgentUnavailable
					}
				})
			}
			Err(e) => Err(unavailable("agent terminal handshake")(e)),
		}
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
	) -> Result<BoxStream<'static, Result<proto::Event, ServerError>>, ServerError> {
		let body = encode(body)?;
		let request = self.request(method, path, body)?;
		self.events_of(request).await
	}

	async fn events_of(
		&self,
		request: impl Future<Output = Result<Response<Incoming>, ServerError>>,
	) -> Result<BoxStream<'static, Result<proto::Event, ServerError>>, ServerError> {
		let resp = ok_or_error(request.await?).await?;
		let state = StreamState {
			body: resp.into_body(),
			lines: LineSplitter::new(MAX_LINE_BYTES),
			done: false,
			_tunnel: self.tunnel.clone(),
		};
		Ok(futures_util::stream::unfold(state, next_event).boxed())
	}

	/// Starts a container from `spec` (`POST /v1/deploy`) and streams what the agent does.
	///
	/// # Errors
	/// As [`AgentClient::stream`].
	pub async fn deploy(
		&self,
		spec: Admitted<'_, proto::DeploySpec>,
	) -> Result<BoxStream<'static, Result<proto::Event, ServerError>>, ServerError> {
		self.require_egress(spec.get().egress.as_ref()).await?;
		self.require_sources(&spec.get().volumes).await?;
		let body = encode(Some(spec.get()))?;
		self.events_of(self.send_request(Method::POST, "/v1/deploy", body)?)
			.await
	}

	/// Has the agent create and start a sandbox (`POST /v1/sandboxes`).
	///
	/// # Errors
	/// As [`AgentClient::sandbox`].
	pub async fn create_sandbox(
		&self,
		spec: Admitted<'_, proto::sandbox::SandboxSpec>,
	) -> Result<(), ServerError> {
		self.require_egress(spec.get().egress.as_ref()).await?;
		let body = encode(Some(spec.get()))?;
		let request = self.send_request(Method::POST, "/v1/sandboxes", body);
		sandbox_answer(crate::sandboxes::service::CREATE_LIMIT, request)
			.await
			.map(drop)
	}

	/// A call about a sandbox that exists. What the agent refuses is returned in its words.
	///
	/// # Errors
	/// `Validation`, `Conflict`, `PayloadTooLarge` or `AgentFailed` with the agent's reason;
	/// `AgentUnavailable` when it cannot be asked.
	pub async fn sandbox(
		&self,
		method: Method,
		path: &str,
		body: Option<Bytes>,
		limit: Duration,
	) -> Result<Bytes, ServerError> {
		sandbox_answer(limit, self.request(method, path, body)).await
	}

	/// Refuses to send a mount an older agent would turn into an empty named volume.
	async fn require_sources(&self, volumes: &[proto::VolumeMount]) -> Result<(), ServerError> {
		if volumes.iter().all(|v| v.source.is_named()) {
			return Ok(());
		}
		self.require_volume_sources().await
	}

	/// Whether the agent mounts volume sources and tmpfs.
	///
	/// # Errors
	/// It is too old, named by its version, or does not answer.
	pub async fn require_volume_sources(&self) -> Result<(), ServerError> {
		let health = self.health().await?;
		if health
			.features
			.iter()
			.any(|f| f == proto::FEATURE_VOLUME_SOURCES)
		{
			return Ok(());
		}
		Err(ServerError::Conflict(format!(
			"this server's agent (version {}) is too old to mount volume sources and tmpfs volumes: update podkit-agent",
			health.version
		)))
	}

	/// Refuses to send a container whose outbound limits are required to an agent that would
	/// ignore them.
	async fn require_egress(&self, stamp: Option<&proto::Egress>) -> Result<(), ServerError> {
		if stamp.is_none_or(|e| !e.required) {
			return Ok(());
		}
		let health = self.health().await?;
		if health.features.iter().any(|f| f == proto::FEATURE_EGRESS) {
			return Ok(());
		}
		Err(ServerError::QuotaExceeded(
			"this server's agent is too old to apply the outbound limits of this team: update the agent, or set the outbound policy to best effort".to_owned(),
		))
	}

	/// Runs a command or a one-shot container (`POST /v1/cron/run`) and streams its output.
	///
	/// # Errors
	/// As [`AgentClient::stream`].
	pub async fn cron_run(
		&self,
		request: Admitted<'_, proto::CronRunRequest>,
	) -> Result<BoxStream<'static, Result<proto::Event, ServerError>>, ServerError> {
		if let proto::CronTarget::Container { egress, .. } = &request.get().target {
			self.require_egress(egress.as_deref()).await?;
		}
		if let proto::CronTarget::Container { volumes, .. } = &request.get().target {
			self.require_sources(volumes).await?;
		}
		let body = encode(Some(request.get()))?;
		self.events_of(self.send_request(Method::POST, "/v1/cron/run", body)?)
			.await
	}

	/// Clones and builds (`POST /v1/build`) and streams the build.
	///
	/// # Errors
	/// As [`AgentClient::stream`].
	pub async fn build(
		&self,
		request: Admitted<'_, proto::BuildRequest>,
	) -> Result<BoxStream<'static, Result<proto::Event, ServerError>>, ServerError> {
		let body = encode(Some(request.get()))?;
		self.events_of(self.send_request(Method::POST, "/v1/build", body)?)
			.await
	}

	/// Gives the agent the outbound rules now in force (`PUT /v1/egress`).
	///
	/// # Errors
	/// See [`AgentClient::json`].
	pub async fn put_egress(&self, egress: &proto::Egress) -> Result<(), ServerError> {
		self.send_json(Method::PUT, "/v1/egress", egress).await
	}

	/// Takes every network off the agent's limited list (`DELETE /v1/egress`).
	///
	/// # Errors
	/// See [`AgentClient::json`].
	pub async fn clear_egress(&self) -> Result<(), ServerError> {
		self.send(Method::DELETE, "/v1/egress").await
	}

	/// Publishes and removes a test TXT record through DNS provider `id`, which the agent holds.
	///
	/// # Errors
	/// The agent does not hold the provider, cannot be reached, or took longer than 90 seconds.
	pub async fn dns_test(
		&self,
		id: i64,
		request: &proto::DnsTestRequest,
	) -> Result<proto::DnsTestReport, ServerError> {
		self.json_within(
			DNS_TEST_TIMEOUT,
			Method::POST,
			&format!("/v1/dns-providers/{id}/test"),
			Some(request),
		)
		.await
	}

	/// Gives the agent a tunnel's run token and has it run `cloudflared` (`PUT /v1/tunnel`).
	///
	/// # Errors
	/// See [`AgentClient::json`].
	pub async fn put_tunnel(
		&self,
		credentials: &proto::TunnelCredentials,
	) -> Result<(), ServerError> {
		let body = encode(Some(credentials))?;
		let request = self.request(Method::PUT, "/v1/tunnel", body);
		with_timeout(TUNNEL_TIMEOUT, async {
			let resp = ok_or_error(request?.await?).await?;
			drain(resp).await
		})
		.await
	}

	pub(crate) async fn json_within<T: DeserializeOwned>(
		&self,
		limit: Duration,
		method: Method,
		path: &str,
		body: Option<&(impl Serialize + Sync)>,
	) -> Result<T, ServerError> {
		let body = encode(body)?;
		let request = self.request(method, path, body);
		with_timeout(limit, async {
			let resp = ok_or_error(request?.await?).await?;
			let bytes = answer_bytes(resp).await?;
			serde_json::from_slice(&bytes).map_err(unavailable("decode agent response"))
		})
		.await
	}

	/// Connects and returns a future for the response head. Connecting and
	/// building the request happen here so the returned future owns no borrow
	/// of `self`.
	fn request(
		&self,
		method: Method,
		path: &str,
		body: Option<Bytes>,
	) -> Result<impl Future<Output = Result<Response<Incoming>, ServerError>> + use<>, ServerError>
	{
		let route = path
			.split(['?', '#'])
			.next()
			.unwrap_or(path)
			.trim_end_matches('/');
		if LAUNCH_PATHS.contains(&route) {
			tracing::error!(path, "a container was requested without the quota guard");
			return Err(ServerError::Internal);
		}
		self.send_request(method, path, body)
	}

	/// [`AgentClient::request`] without the refusal of launch paths: only the methods that take an
	/// [`Admitted`] call it for them.
	fn send_request(
		&self,
		method: Method,
		path: &str,
		body: Option<Bytes>,
	) -> Result<impl Future<Output = Result<Response<Incoming>, ServerError>> + use<>, ServerError>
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
				ServerError::Internal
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

fn encode(body: Option<&impl Serialize>) -> Result<Option<Bytes>, ServerError> {
	body.map(|b| {
		serde_json::to_vec(b).map(Bytes::from).map_err(|e| {
			tracing::error!(error = %e, "failed to encode agent request body");
			ServerError::Internal
		})
	})
	.transpose()
}

async fn with_timeout<T>(
	limit: Duration,
	fut: impl Future<Output = Result<T, ServerError>>,
) -> Result<T, ServerError> {
	tokio::time::timeout(limit, fut).await.unwrap_or_else(|_| {
		tracing::warn!(?limit, "agent request timed out");
		Err(ServerError::AgentUnavailable)
	})
}

fn unavailable<E: Display>(what: &'static str) -> impl FnOnce(E) -> ServerError {
	move |e| {
		tracing::warn!(error = %e, "{what} failed");
		ServerError::AgentUnavailable
	}
}

async fn drain(resp: Response<Incoming>) -> Result<(), ServerError> {
	answer_bytes(resp).await.map(drop)
}

/// The whole body of an answer, refused past [`MAX_ANSWER_BYTES`].
async fn sandbox_answer<F>(
	limit: Duration,
	request: Result<F, ServerError>,
) -> Result<Bytes, ServerError>
where
	F: Future<Output = Result<Response<Incoming>, ServerError>>,
{
	with_timeout(limit, async {
		let resp = request?.await?;
		let status = resp.status();
		if status.is_success() {
			return answer_bytes(resp).await;
		}
		let bytes = read_limited(resp.into_body(), MAX_ERROR_BODY_BYTES).await?;
		let Ok(answer) = serde_json::from_slice::<proto::ErrorBody>(&bytes) else {
			tracing::warn!(%status, "the agent refused a sandbox call without a reason");
			return Err(ServerError::AgentUnavailable);
		};
		let reason = reason_of(&answer.error);
		Err(match status {
			StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND => ServerError::Validation(reason),
			StatusCode::CONFLICT => ServerError::Conflict(reason),
			StatusCode::PAYLOAD_TOO_LARGE => ServerError::PayloadTooLarge(reason),
			_ => ServerError::AgentFailed(reason),
		})
	})
	.await
}

async fn answer_bytes(resp: Response<Incoming>) -> Result<Bytes, ServerError> {
	read_limited(resp.into_body(), MAX_ANSWER_BYTES).await
}

async fn read_limited<B>(body: B, max: usize) -> Result<Bytes, ServerError>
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
				return ServerError::AgentFailed(format!(
					"the agent's answer is longer than {} MiB, which podkit does not read",
					max / (1024 * 1024)
				));
			}
			unavailable("read agent response")(e)
		})
}

/// Passes 2xx responses through; maps everything else per the agent error contract.
async fn ok_or_error(resp: Response<Incoming>) -> Result<Response<Incoming>, ServerError> {
	classify(resp, false).await
}

/// [`ok_or_error`] for a caller that shows the reason: a 5xx the agent explains is `AgentFailed`.
async fn ok_or_reason(resp: Response<Incoming>) -> Result<Response<Incoming>, ServerError> {
	classify(resp, true).await
}

/// What the agent said, as one line a person can read: its first line only (Podman's detail
/// follows it; a lone carriage return ends it too), with everything between `://` and the last
/// `@` before the next space or quote dropped (a URL's credentials, whatever characters the
/// password has), no control characters, at most 300 characters.
fn reason_of(message: &str) -> String {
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
) -> Result<Response<Incoming>, ServerError> {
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
			ServerError::Conflict(message)
		}
		(StatusCode::NOT_FOUND, Some(message)) => ServerError::Validation(message),
		(status, Some(message)) if reasoned && status.is_server_error() => {
			tracing::warn!(%status, "agent returned an error: {message}");
			ServerError::AgentFailed(reason_of(&message))
		}
		_ => {
			tracing::warn!(%status, body = %String::from_utf8_lossy(&bytes), "agent returned an error");
			ServerError::AgentUnavailable
		}
	})
}

struct StreamState {
	body: Incoming,
	lines: LineSplitter,
	done: bool,
	_tunnel: Option<Arc<SshTunnel>>,
}

async fn next_event(
	mut st: StreamState,
) -> Option<(Result<proto::Event, ServerError>, StreamState)> {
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

fn parse_event(line: &[u8]) -> Result<proto::Event, ServerError> {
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

/// Percent-encodes a query value: everything but unreserved characters.
fn urlencode(value: &str) -> String {
	use std::fmt::Write;
	value.bytes().fold(String::new(), |mut out, b| {
		if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
			out.push(char::from(b));
		} else {
			let _ = write!(out, "%{b:02X}");
		}
		out
	})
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
		assert_eq!(
			refused.to_string(),
			"the agent's answer is longer than 0 MiB, which podkit does not read"
		);
		// The fault is the agent's, so the answer is a bad gateway, not a bad request.
		assert_eq!(refused.status(), StatusCode::BAD_GATEWAY);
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

	/// A proxy setup that starts with an image pull takes minutes, and the agent finishes it
	/// whatever the caller does; an ordinary call gives up after 30 s.
	#[tokio::test(start_paused = true)]
	async fn a_proxy_setup_may_take_longer_than_an_ordinary_agent_call() {
		let dir = tempfile::tempdir().unwrap();
		let socket = dir.path().join("agent.sock");
		let listener = tokio::net::UnixListener::bind(&socket).unwrap();
		let app = axum::Router::new().fallback(|| async {
			tokio::time::sleep(Duration::from_secs(100)).await;
			StatusCode::NO_CONTENT
		});
		tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
		let client = AgentClient::at(socket);
		let ingress = proto::Ingress {
			http_port: 80,
			https_port: 443,
			acme_email: None,
			proxy: proto::Proxy::Traefik,
			acme_directory: None,
			acme_ca_file: None,
			dns: Vec::new(),
			private: None,
		};
		let ordinary = client
			.send_json(Method::POST, "/v1/ingress/ensure", &ingress)
			.await;
		assert!(
			matches!(ordinary, Err(ServerError::AgentUnavailable)),
			"{ordinary:?}"
		);
		for short in [IngressCall::Sweep, IngressCall::BestEffort] {
			let answer = client.ensure_ingress(&ingress, short).await;
			assert!(
				matches!(answer, Err(ServerError::AgentUnavailable)),
				"{short:?} gives up at 30 s: {answer:?}"
			);
		}
		client
			.ensure_ingress(&ingress, IngressCall::Switch)
			.await
			.unwrap();
	}

	#[test]
	fn line_at_cap_is_accepted() {
		let mut s = LineSplitter::new(4);
		s.push(b"abcd\n");
		assert_eq!(s.next_line().unwrap().as_deref(), Some(&b"abcd"[..]));
	}
}
