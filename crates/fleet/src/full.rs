use std::any::Any;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures_util::StreamExt;
use futures_util::stream::BoxStream;
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::header::{CONTENT_TYPE, HOST};
use hyper::{Method, Request, Response, StatusCode, client::conn::http1};
use hyper_util::rt::TokioIo;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::net::UnixStream;

use crate::client::{
	AgentClient, HARDWARE_TIMEOUT, HEALTH_TIMEOUT, MAX_ANSWER_BYTES, REQUEST_TIMEOUT, answer_bytes,
	drain, encode, ok_or_error, ok_or_reason, read_limited, unavailable, with_timeout,
};
use crate::error::FleetError;
use crate::launch::sandbox_answer;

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
	/// Why it could not be read.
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
/// A scan answer holds the whole `CycloneDX` SBOM as a JSON string next to the findings. The agent
/// refuses a scanner output over 64 MiB, and escaping the quotes in it can make it several times
/// longer in the answer, so the scan call reads up to eight times that.
const MAX_SCAN_ANSWER_BYTES: usize = 512 * 1024 * 1024;

/// An open terminal on an agent: the WebSocket, plus the tunnel it runs through (kept
/// alive while the shell is).
pub struct AgentTerminal {
	/// Carries the frames of the shell.
	pub socket: tokio_tungstenite::WebSocketStream<UnixStream>,
	_tunnel: Option<Arc<dyn Any + Send + Sync>>,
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

impl AgentClient {
	/// What the layer cache of builds on this server takes.
	///
	/// # Errors
	/// See [`AgentClient::health`].
	pub async fn build_cache(&self) -> Result<proto::BuildCacheInfo, FleetError> {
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
	) -> Result<proto::BuildCachePruned, FleetError> {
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
	/// `Invalid` with the agent's message when the server has no such image; see
	/// [`AgentClient::health`] otherwise. A failure halfway shows as an `Err` item.
	pub async fn export_image(
		&self,
		reference: &str,
	) -> Result<(String, BoxStream<'static, Result<Bytes, FleetError>>), FleetError> {
		let path = format!("/v1/images/export?reference={}", urlencode(reference));
		let resp = ok_or_error(self.request(Method::GET, &path, None)?.await?).await?;
		let id = resp
			.headers()
			.get(proto::IMAGE_ID_HEADER)
			.and_then(|v| v.to_str().ok())
			.map(str::to_owned)
			.ok_or_else(|| {
				tracing::warn!("agent sent an image without its id");
				FleetError::Unavailable
			})?;
		let tunnel = self.keep_alive.clone();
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
		body: BoxStream<'static, Result<Bytes, FleetError>>,
	) -> Result<Response<Incoming>, FleetError> {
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
				FleetError::Internal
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
	pub async fn require_bundle(&self, server: &str) -> Result<(), FleetError> {
		let health = self.health().await?;
		if health
			.features
			.iter()
			.any(|f| f == proto::bundle::FEATURE_BUNDLE)
		{
			return Ok(());
		}
		Err(FleetError::Conflict(format!(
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
	) -> Result<BoxStream<'static, Result<Bytes, FleetError>>, FleetError> {
		let uri = format!("/v1/bundle/file?path={}", urlencode(path));
		let resp = ok_or_error(self.request(Method::GET, &uri, None)?.await?).await?;
		let tunnel = self.keep_alive.clone();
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
		body: BoxStream<'static, Result<Bytes, FleetError>>,
	) -> Result<proto::bundle::StagedFile, FleetError> {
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
			FleetError::Unavailable
		})
	}

	/// Size and checksums of a file the agent made.
	///
	/// # Errors
	/// See [`AgentClient::health`].
	pub async fn bundle_measure(
		&self,
		path: &str,
	) -> Result<proto::bundle::StagedFile, FleetError> {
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
	pub async fn bundle_delete(&self, path: &str) -> Result<(), FleetError> {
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
		body: BoxStream<'static, Result<Bytes, FleetError>>,
	) -> Result<proto::ImageImported, FleetError> {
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

	/// One live sample of the host and its containers.
	///
	/// # Errors
	/// See [`AgentClient::health`].
	pub async fn stats(&self) -> Result<proto::Stats, FleetError> {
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
	) -> Result<Vec<proto::ContainerEvent>, FleetError> {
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
	) -> Result<Vec<proto::DbStat>, FleetError> {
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
	/// `Invalid` carrying the agent's message when it cannot reach the helper; see
	/// [`AgentClient::health`] otherwise.
	pub async fn firewall(
		&self,
		request: &podkit_firewall::protocol::Request,
	) -> Result<podkit_firewall::protocol::Response, FleetError> {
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
	/// `Invalid` carrying the agent's message for a query it refuses (a regular expression
	/// that does not compile); see [`AgentClient::health`] otherwise.
	pub async fn log_search(
		&self,
		req: &proto::LogSearchRequest,
	) -> Result<proto::LogSearchResult, FleetError> {
		self.json_within_messages(REQUEST_TIMEOUT, Method::POST, "/v1/logs/search", Some(req))
			.await
	}

	/// Tells the agent how long and how much to keep, and where to forward.
	///
	/// # Errors
	/// See [`AgentClient::json`].
	pub async fn log_config(&self, config: &proto::LogConfig) -> Result<(), FleetError> {
		self.send_json(Method::PUT, "/v1/logs/config", config).await
	}

	/// Tells the agent which applications of its server log their requests.
	///
	/// # Errors
	/// See [`AgentClient::json`].
	pub async fn request_log_config(
		&self,
		config: &proto::requests::RequestLogConfig,
	) -> Result<proto::requests::RequestLogStatus, FleetError> {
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
	) -> Result<proto::requests::RequestSearchResult, FleetError> {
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
	pub async fn log_status(&self) -> Result<proto::LogStatus, FleetError> {
		self.json_within(HEALTH_TIMEOUT, Method::GET, "/v1/logs/status", None::<&()>)
			.await
	}

	/// Which image id a reference names on the server.
	///
	/// # Errors
	/// `Invalid` carrying the agent's message when the image is missing;
	/// see [`AgentClient::health`] otherwise.
	pub async fn scan_resolve(&self, image: &str) -> Result<String, FleetError> {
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
	/// `Invalid` carrying the agent's message when the registry cannot be asked; see
	/// [`AgentClient::health`] otherwise (an agent too old for the request is unavailable).
	pub async fn image_digest(
		&self,
		req: &proto::ImageDigestRequest,
	) -> Result<proto::ImageDigestResult, FleetError> {
		self.json_within_messages(REQUEST_TIMEOUT, Method::POST, "/v1/image-digest", Some(req))
			.await
	}

	/// Runs a scan (or a rescan from an SBOM). Takes minutes for a big image.
	///
	/// # Errors
	/// `Invalid` carrying the agent's message when the scan fails (an
	/// out-of-memory scanner says so); see [`AgentClient::health`] otherwise.
	pub async fn scan(&self, req: &proto::ScanRequest) -> Result<proto::ScanResult, FleetError> {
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
	pub async fn wal_list(&self, container: &str) -> Result<proto::WalList, FleetError> {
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
	) -> Result<proto::WalShipped, FleetError> {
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
	pub async fn podgate_events(&self, after: u64) -> Result<PodgateEventsAnswer, FleetError> {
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
				return Err(FleetError::Unavailable);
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
	) -> Result<T, FleetError> {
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

	/// What a prune of the host would remove (`POST /v1/host/reclaimable`).
	///
	/// # Errors
	/// See [`AgentClient::json`].
	pub async fn reclaimable(
		&self,
		request: &proto::host::ReclaimableRequest,
	) -> Result<proto::host::Reclaimable, FleetError> {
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
	) -> Result<proto::host::Pruned, FleetError> {
		self.json_within(PRUNE_TIMEOUT, Method::POST, "/v1/host/prune", Some(request))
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
	) -> Result<(), FleetError> {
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

	/// Opens the socket a sandbox's command streams over; the caller sends the command first
	/// (`agent/src/sandbox_stream.rs`). Dropping it kills the command.
	///
	/// # Errors
	/// `Unavailable` when the agent does not take it.
	pub async fn sandbox_stream(&self, container: &str) -> Result<AgentTerminal, FleetError> {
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
			_tunnel: self.keep_alive.clone(),
		})
	}

	/// Opens an interactive shell in `container` and returns the agent's WebSocket (the
	/// frames are described at [`proto::TerminalControl`]). The handshake happens here, so
	/// a container that is gone or not running fails now, before the caller upgrades its
	/// own client. There is no timeout once it is open; dropping the socket ends the shell.
	///
	/// # Errors
	/// `Conflict` when the container is not running, `Invalid` when it does not exist,
	/// `Unavailable` otherwise.
	pub async fn terminal(
		&self,
		containers: &str,
		container: &str,
		cols: u16,
		rows: u16,
	) -> Result<AgentTerminal, FleetError> {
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
	) -> Result<AgentTerminal, FleetError> {
		let health = self.health().await?;
		if !health
			.features
			.iter()
			.any(|f| f == proto::FEATURE_TERMINAL_EXEC)
		{
			return Err(FleetError::Conflict(format!(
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
	) -> Result<AgentTerminal, FleetError> {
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
				_tunnel: self.keep_alive.clone(),
			}),
			Err(WsError::Http(resp)) => {
				let message = resp
					.body()
					.as_deref()
					.and_then(|b| serde_json::from_slice::<proto::ErrorBody>(b).ok())
					.map(|b| b.error);
				Err(match (resp.status(), message) {
					(StatusCode::CONFLICT, _) => {
						FleetError::Conflict("The container is not running.".to_owned())
					}
					(StatusCode::NOT_FOUND, _) => {
						FleetError::Invalid("The container does not exist.".to_owned())
					}
					(status, message) => {
						tracing::warn!(%status, ?message, "agent refused the terminal");
						FleetError::Unavailable
					}
				})
			}
			Err(e) => Err(unavailable("agent terminal handshake")(e)),
		}
	}

	/// A call about a sandbox that exists. What the agent refuses is returned in its words.
	///
	/// # Errors
	/// `Invalid`, `Conflict`, `TooLarge` or `Failed` with the agent's reason;
	/// `Unavailable` when it cannot be asked.
	pub async fn sandbox(
		&self,
		method: Method,
		path: &str,
		body: Option<Bytes>,
		limit: Duration,
	) -> Result<Bytes, FleetError> {
		sandbox_answer(limit, self.request(method, path, body)).await
	}

	/// Gives the agent the outbound rules now in force (`PUT /v1/egress`).
	///
	/// # Errors
	/// See [`AgentClient::json`].
	pub async fn put_egress(&self, egress: &proto::Egress) -> Result<(), FleetError> {
		self.send_json(Method::PUT, "/v1/egress", egress).await
	}

	/// Takes every network off the agent's limited list (`DELETE /v1/egress`).
	///
	/// # Errors
	/// See [`AgentClient::json`].
	pub async fn clear_egress(&self) -> Result<(), FleetError> {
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
	) -> Result<proto::DnsTestReport, FleetError> {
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
	) -> Result<(), FleetError> {
		let body = encode(Some(credentials))?;
		let request = self.request(Method::PUT, "/v1/tunnel", body);
		with_timeout(TUNNEL_TIMEOUT, async {
			let resp = ok_or_error(request?.await?).await?;
			drain(resp).await
		})
		.await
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
		let client = AgentClient::local(socket);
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
			matches!(ordinary, Err(FleetError::Unavailable)),
			"{ordinary:?}"
		);
		for short in [IngressCall::Sweep, IngressCall::BestEffort] {
			let answer = client.ensure_ingress(&ingress, short).await;
			assert!(
				matches!(answer, Err(FleetError::Unavailable)),
				"{short:?} gives up at 30 s: {answer:?}"
			);
		}
		client
			.ensure_ingress(&ingress, IngressCall::Switch)
			.await
			.unwrap();
	}
}
