//! The proxy of one `allowlist` sandbox: this binary, run as `--sandbox-proxy` in a container of
//! its own.
//!
//! It runs beside the agent and not inside it because every byte it reads is hostile: there it
//! has no capabilities, no user of its own on the host's files, a memory limit, and nothing of the
//! agent's. The sandbox sits on an internal network on which the proxy is the only other member,
//! so there is no other way out, whatever the programs in it do with proxy variables.
//!
//! It speaks HTTP/1.1 only. A request is parsed and written anew by hyper, never passed through
//! as bytes. A `CONNECT` tunnel carries nothing until its TLS hello names the host that was asked
//! for. For a host with a credential the proxy ends TLS with a certificate of the sandbox's
//! authority, puts the value in the one header, and masks the value in what comes back.
//!
//! What it cannot see: the `Host` header inside a tunnel it does not end. A shared front that
//! routes by that header and not by the server name can be asked for another site of its own.

pub mod certs;
pub mod deploy;
mod hello;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use http_body_util::{BodyExt as _, Empty, Full, combinators::BoxBody};
use hyper::body::{Body, Frame, Incoming};
use hyper::header::{HeaderMap, HeaderName, HeaderValue};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode, Uri};
use hyper_util::rt::{TokioIo, TokioTimer};
use outbound::allow::{self, Rule};
use outbound::scrub::Scrubber;
use outbound::{Class, classify};
use proto::sandbox::{SandboxBlocked, SandboxBlocks};
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio_rustls::{LazyConfigAcceptor, TlsConnector};

/// The port it listens on, at its address on the sandbox's network.
pub const PORT: u16 = 3128;
/// The configuration the agent writes, in the folder mounted into the container.
pub const CONFIG: &str = "config.json";
/// Certificate authorities for upstreams beside the public ones, when the file is there.
pub const ROOTS: &str = "roots.pem";

/// Connections at once; more are dropped.
const MAX_CONNECTIONS: usize = 128;
/// The most one request's head may be.
const MAX_HEAD: usize = 64 << 10;
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// A connection that carries nothing for this long is closed.
const IDLE: Duration = Duration::from_mins(5);
const RELOAD_EVERY: Duration = Duration::from_millis(500);
/// The counts go to the container's log at most this often, so refusals cannot fill the disk fast.
const REPORT_EVERY: Duration = Duration::from_secs(2);
const RECENT: usize = 10;
const SHOWN_HOST: usize = 100;

/// A credential and the certificate the proxy answers its host with.
#[derive(Clone, Serialize, Deserialize)]
pub struct Binding {
	/// The host, as [`allow::host`] writes it.
	pub host: String,
	/// Its TLS port.
	pub port: u16,
	/// The header the value goes in.
	pub header: String,
	/// What the sandbox holds.
	pub placeholder: String,
	/// The secret.
	pub value: String,
	/// The secrets `value` is made of.
	#[serde(default)]
	pub masks: Vec<String>,
	/// The server certificate, DER in base64.
	pub cert: String,
	/// Its PKCS#8 key, DER in base64.
	pub key: String,
}

/// What the agent tells the proxy.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Config {
	/// The only addresses served: the sandbox's network, as `address/prefix`.
	pub client_net: String,
	/// Unix seconds after which the proxy stops: the sandbox is gone by then.
	pub expires_at: u64,
	/// The allow list.
	pub allow: Vec<String>,
	/// Addresses refused beside every one that is not public.
	#[serde(default)]
	pub refused: Vec<IpAddr>,
	/// The credentials.
	#[serde(default)]
	pub inject: Vec<Binding>,
}

/// One host's credentials.
struct Intercept {
	tls: Arc<ServerConfig>,
	headers: Vec<Credential>,
}

struct Credential {
	header: HeaderName,
	placeholder: String,
	value: String,
	masks: Vec<String>,
}

struct Policy {
	client_net: (u32, u32),
	rules: Vec<Rule>,
	refused: Vec<IpAddr>,
	intercept: HashMap<(String, u16), Arc<Intercept>>,
	placeholders: Vec<String>,
}

fn network(text: &str) -> Option<(u32, u32)> {
	let (address, prefix) = text.split_once('/')?;
	let prefix: u32 = prefix.parse().ok().filter(|p| *p <= 32)?;
	let mask = u32::MAX.checked_shl(32 - prefix).unwrap_or(0);
	let address: Ipv4Addr = address.parse().ok()?;
	Some((u32::from(address) & mask, mask))
}

/// rustls deprecates ring for lacking post-quantum key exchange; the alternative adds a C build.
#[allow(deprecated)]
fn provider() -> Arc<rustls::crypto::CryptoProvider> {
	Arc::new(rustls::crypto::ring::default_provider())
}

fn server_tls(binding: &Binding) -> Result<Arc<ServerConfig>, String> {
	let bad = |_| "a certificate in the configuration cannot be read".to_owned();
	let cert = CertificateDer::from(STANDARD.decode(&binding.cert).map_err(bad)?);
	let key = PrivatePkcs8KeyDer::from(STANDARD.decode(&binding.key).map_err(bad)?);
	let provider = provider();
	let mut config = ServerConfig::builder_with_provider(provider)
		.with_safe_default_protocol_versions()
		.map_err(|e| e.to_string())?
		.with_no_client_auth()
		.with_single_cert(vec![cert], PrivateKeyDer::Pkcs8(key))
		.map_err(|e| e.to_string())?;
	config.alpn_protocols = vec![b"http/1.1".to_vec()];
	Ok(Arc::new(config))
}

impl Policy {
	fn new(config: &Config) -> Result<Self, String> {
		let rules = config
			.allow
			.iter()
			.map(|r| Rule::parse(r))
			.collect::<Result<_, _>>()?;
		let mut intercept: HashMap<(String, u16), (Arc<ServerConfig>, Vec<_>)> = HashMap::new();
		for binding in &config.inject {
			let header = HeaderName::from_bytes(binding.header.as_bytes())
				.map_err(|_| format!("{:?} is not a header name", binding.header))?;
			let key = (binding.host.clone(), binding.port);
			if !intercept.contains_key(&key) {
				intercept.insert(key.clone(), (server_tls(binding)?, Vec::new()));
			}
			if let Some((_, headers)) = intercept.get_mut(&key) {
				headers.push(Credential {
					header,
					placeholder: binding.placeholder.clone(),
					value: binding.value.clone(),
					masks: binding.masks.clone(),
				});
			}
		}
		Ok(Self {
			client_net: network(&config.client_net)
				.ok_or("the sandbox's network is not an address")?,
			rules,
			refused: config.refused.clone(),
			intercept: intercept
				.into_iter()
				.map(|(k, (tls, headers))| (k, Arc::new(Intercept { tls, headers })))
				.collect(),
			placeholders: config
				.inject
				.iter()
				.map(|b| b.placeholder.clone())
				.collect(),
		})
	}

	fn allows(&self, host: &str, port: u16) -> bool {
		self.rules.iter().any(|r| r.allows(host, port))
	}
}

#[derive(Default)]
struct Stats {
	blocks: SandboxBlocks,
	recent: VecDeque<SandboxBlocked>,
	changed: bool,
}

struct Proxy {
	policy: watch::Receiver<Arc<Policy>>,
	stats: Mutex<Stats>,
	upstream: TlsConnector,
	/// Lets a test put its upstreams on loopback; nothing else sets it.
	#[cfg(test)]
	loopback: bool,
	/// [`IDLE`], but for a test.
	idle: Duration,
}

/// Why an upstream was not reached.
enum Unreached {
	/// The address may not be reached.
	Refused(&'static str),
	/// It did not answer, or has no address.
	Failed,
}

/// Printable ASCII only, cut short: it is shown to people and written to logs.
fn shown(text: &str) -> String {
	text.chars()
		.map(|c| if c.is_ascii_graphic() { c } else { '?' })
		.take(SHOWN_HOST)
		.collect()
}

impl Proxy {
	fn policy(&self) -> Arc<Policy> {
		self.policy.borrow().clone()
	}

	fn block(&self, host: &str, port: u16, reason: &str) {
		let mut stats = self.stats.lock().unwrap_or_else(PoisonError::into_inner);
		stats.blocks.blocked += 1;
		let host = shown(host);
		stats.recent.retain(|b| b.host != host || b.port != port);
		if stats.recent.len() == RECENT {
			stats.recent.pop_front();
		}
		stats.recent.push_back(SandboxBlocked {
			host,
			port,
			reason: reason.to_owned(),
		});
		stats.changed = true;
	}

	/// The counts, when they changed since the last call.
	fn report(&self) -> Option<SandboxBlocks> {
		let mut stats = self.stats.lock().unwrap_or_else(PoisonError::into_inner);
		if !std::mem::take(&mut stats.changed) {
			return None;
		}
		Some(SandboxBlocks {
			blocked: stats.blocks.blocked,
			recent: stats.recent.iter().cloned().collect(),
		})
	}

	#[cfg_attr(not(test), allow(clippy::unused_self, reason = "tests reach loopback"))]
	fn public(&self, policy: &Policy, address: IpAddr) -> bool {
		#[cfg(test)]
		if self.loopback && address.is_loopback() {
			return true;
		}
		classify(address) == Class::Public && !policy.refused.contains(&address)
	}

	/// A connection to `host`, made to an address that was checked: the name is resolved once,
	/// here, so what it answers next does not matter.
	async fn connect(
		&self,
		policy: &Policy,
		host: &str,
		port: u16,
	) -> Result<TcpStream, Unreached> {
		let found = tokio::time::timeout(CONNECT_TIMEOUT, tokio::net::lookup_host((host, port)))
			.await
			.map_err(|_| Unreached::Failed)?
			.map_err(|_| Unreached::Failed)?;
		// The sandbox's networks are IPv4 only.
		let addresses: Vec<SocketAddr> = found.filter(SocketAddr::is_ipv4).collect();
		// One forbidden answer refuses the name: a name with both is a trick.
		if addresses.iter().any(|a| !self.public(policy, a.ip())) {
			return Err(Unreached::Refused(
				"the name resolves to a private or refused address",
			));
		}
		for address in addresses {
			if let Ok(Ok(stream)) =
				tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(address)).await
			{
				return Ok(stream);
			}
		}
		Err(Unreached::Failed)
	}

	/// Waits until the allow list stops holding `host`.
	async fn revoked(&self, host: &str, port: u16) {
		let mut policy = self.policy.clone();
		loop {
			if !policy.borrow_and_update().allows(host, port) {
				return;
			}
			if policy.changed().await.is_err() {
				std::future::pending::<()>().await;
			}
		}
	}
}

type Error = Box<dyn std::error::Error + Send + Sync>;
type Answer = Response<BoxBody<Bytes, Error>>;

fn answer(status: StatusCode, text: &'static str) -> Answer {
	let mut response = Response::new(if text.is_empty() {
		Empty::new().map_err(|e| match e {}).boxed()
	} else {
		Full::from(text).map_err(|e| match e {}).boxed()
	});
	*response.status_mut() = status;
	response
}

fn forbidden() -> Answer {
	answer(
		StatusCode::FORBIDDEN,
		"podkit: this sandbox may not reach that\n",
	)
}

fn unreached(proxy: &Proxy, host: &str, port: u16, why: &Unreached) -> Answer {
	match why {
		Unreached::Refused(why) => {
			proxy.block(host, port, why);
			forbidden()
		}
		Unreached::Failed => answer(StatusCode::BAD_GATEWAY, "podkit: the host did not answer\n"),
	}
}

/// Takes away what belongs to one connection and not to the request or answer. The body's
/// length is written anew from the body itself, so two framings can never disagree.
fn strip_connection_headers(headers: &mut HeaderMap) {
	let named: Vec<HeaderName> = headers
		.get_all(hyper::header::CONNECTION)
		.iter()
		.filter_map(|v| v.to_str().ok())
		.flat_map(|v| v.split(','))
		.filter_map(|n| HeaderName::from_bytes(n.trim().as_bytes()).ok())
		.collect();
	for name in named {
		headers.remove(name);
	}
	for name in [
		"connection",
		"proxy-connection",
		"proxy-authorization",
		"proxy-authenticate",
		"keep-alive",
		"te",
		"trailer",
		"transfer-encoding",
		"upgrade",
	] {
		headers.remove(name);
	}
}

fn carries(headers: &HeaderMap, placeholder: &str) -> bool {
	headers.values().any(|v| {
		contains(v.as_bytes(), placeholder.as_bytes())
			|| basic(v).is_some_and(|d| contains(&d, placeholder.as_bytes()))
	})
}

fn contains(all: &[u8], part: &[u8]) -> bool {
	!part.is_empty() && all.windows(part.len()).any(|w| w == part)
}

/// The decoded credentials of a `Basic` header value, as git sends a token.
fn basic(value: &HeaderValue) -> Option<Vec<u8>> {
	let (scheme, encoded) = value.to_str().ok()?.split_once(' ')?;
	if !scheme.eq_ignore_ascii_case("basic") {
		return None;
	}
	STANDARD.decode(encoded.trim()).ok()
}

/// Each value to mask, and what takes its place.
type Needles = Vec<(Vec<u8>, Vec<u8>)>;

/// Puts each value where its header holds the placeholder and returns what must be masked in the
/// answer. A value that cannot be a header value is an error that does not quote it.
fn fill(headers: &mut HeaderMap, intercept: &Intercept) -> Result<Needles, ()> {
	let mut needles = Vec::new();
	for Credential {
		header: name,
		placeholder,
		value,
		masks,
	} in &intercept.headers
	{
		for secret in std::iter::once(value).chain(masks) {
			needles.push((
				secret.clone().into_bytes(),
				placeholder.clone().into_bytes(),
			));
			let escaped = serde_json::to_string(secret).map_err(|_| ())?;
			let escaped = &escaped[1..escaped.len() - 1];
			if escaped != secret {
				needles.push((escaped.into(), placeholder.clone().into_bytes()));
			}
		}
		let filled: Vec<HeaderValue> = headers
			.get_all(name)
			.iter()
			.map(|held| {
				let replaced = if let Some(decoded) = basic(held) {
					let text = String::from_utf8_lossy(&decoded);
					if !text.contains(placeholder.as_str()) {
						return Ok(held.clone());
					}
					let encoded = STANDARD.encode(text.replace(placeholder.as_str(), value));
					needles.push((encoded.clone().into_bytes(), b"***".to_vec()));
					format!("Basic {encoded}").into_bytes()
				} else if contains(held.as_bytes(), placeholder.as_bytes()) {
					let mut scrub = Scrubber::new([(
						placeholder.clone().into_bytes(),
						value.clone().into_bytes(),
					)]);
					let mut out = scrub.push(held.as_bytes());
					out.extend(scrub.finish());
					out
				} else {
					return Ok(held.clone());
				};
				let mut replaced = HeaderValue::from_bytes(&replaced).map_err(|_| ())?;
				replaced.set_sensitive(true);
				Ok(replaced)
			})
			.collect::<Result<_, ()>>()?;
		if !filled.is_empty() {
			headers.remove(name);
			for held in filled {
				headers.append(name, held);
			}
		}
	}
	Ok(needles)
}

/// An answer's body with the credentials masked.
struct Masked {
	inner: Incoming,
	scrubber: Scrubber,
	done: bool,
}

impl Body for Masked {
	type Data = Bytes;
	type Error = Error;

	fn poll_frame(
		self: Pin<&mut Self>,
		cx: &mut Context<'_>,
	) -> Poll<Option<Result<Frame<Bytes>, Error>>> {
		let this = self.get_mut();
		loop {
			if this.done {
				return Poll::Ready(None);
			}
			let out = match std::task::ready!(Pin::new(&mut this.inner).poll_frame(cx)) {
				// Trailers are dropped: they could carry a value too.
				Some(Ok(frame)) => frame
					.into_data()
					.map(|d| this.scrubber.push(&d))
					.unwrap_or_default(),
				Some(Err(e)) => return Poll::Ready(Some(Err(e.into()))),
				None => {
					this.done = true;
					this.scrubber.finish()
				}
			};
			if !out.is_empty() {
				return Poll::Ready(Some(Ok(Frame::data(out.into()))));
			}
		}
	}
}

type Sender = hyper::client::conn::http1::SendRequest<Incoming>;

async fn handshake<S>(stream: S) -> Result<Sender, Error>
where
	S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
	let (sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
	tokio::spawn(connection);
	Ok(sender)
}

/// The host and port of the plain exchange a connection carries, for [`serve_one`] to end.
type Target = watch::Sender<Option<(String, u16)>>;

/// A request without TLS: `GET http://host/path`.
async fn plain(proxy: Arc<Proxy>, target: &Target, mut request: Request<Incoming>) -> Answer {
	let uri = request.uri().clone();
	let asked = uri.authority().map_or("", |a| a.as_str());
	let port = uri.port_u16().unwrap_or(80);
	let name = uri
		.host()
		.filter(|_| uri.scheme_str() == Some("http") && !asked.contains('@'))
		.and_then(allow::host);
	let Some(host) = name else {
		if uri.authority().is_none() {
			return answer(StatusCode::BAD_REQUEST, "podkit: this is a proxy\n");
		}
		proxy.block(asked, port, "not a host name in an http:// address");
		return forbidden();
	};
	let policy = proxy.policy();
	if !policy.allows(&host, port) {
		proxy.block(&host, port, "not on the allow list");
		return forbidden();
	}
	target.send_replace(Some((host.clone(), port)));
	// A credential goes over TLS to its own host, never here.
	if policy
		.placeholders
		.iter()
		.any(|p| carries(request.headers(), p))
	{
		proxy.block(&host, port, "a credential placeholder was sent without TLS");
		return forbidden();
	}
	let stream = match proxy.connect(&policy, &host, port).await {
		Ok(stream) => stream,
		Err(why) => return unreached(&proxy, &host, port, &why),
	};
	let authority = if port == 80 {
		host.clone()
	} else {
		format!("{host}:{port}")
	};
	let path = uri.path_and_query().map_or("/", |p| p.as_str());
	let (Ok(path), Ok(authority)) = (path.parse::<Uri>(), HeaderValue::from_str(&authority)) else {
		return answer(
			StatusCode::BAD_REQUEST,
			"podkit: that address cannot be read\n",
		);
	};
	*request.uri_mut() = path;
	strip_connection_headers(request.headers_mut());
	request.headers_mut().remove(hyper::header::CONTENT_LENGTH);
	request.headers_mut().insert(hyper::header::HOST, authority);
	let answered = async {
		let mut sender = handshake(stream).await?;
		Ok::<_, Error>(sender.send_request(request).await?)
	};
	match tokio::time::timeout(IDLE, answered).await {
		Ok(Ok(mut response)) if response.status() != StatusCode::SWITCHING_PROTOCOLS => {
			strip_connection_headers(response.headers_mut());
			response.map(|b| b.map_err(Into::into).boxed())
		}
		_ => answer(StatusCode::BAD_GATEWAY, "podkit: the host did not answer\n"),
	}
}

/// The connection an intercepted client's requests go out on, kept between them.
struct Upstream {
	host: String,
	port: u16,
	intercept: Arc<Intercept>,
	sender: tokio::sync::Mutex<Option<Sender>>,
}

impl Upstream {
	async fn open(&self, proxy: &Proxy) -> Result<Sender, Box<Answer>> {
		let policy = proxy.policy();
		let stream = proxy
			.connect(&policy, &self.host, self.port)
			.await
			.map_err(|why| Box::new(unreached(proxy, &self.host, self.port, &why)))?;
		let failed = || {
			Box::new(answer(
				StatusCode::BAD_GATEWAY,
				"podkit: TLS to the host failed\n",
			))
		};
		let name = ServerName::try_from(self.host.clone()).map_err(|_| failed())?;
		let stream = tokio::time::timeout(CONNECT_TIMEOUT, proxy.upstream.connect(name, stream))
			.await
			.map_err(|_| failed())?
			.map_err(|_| failed())?;
		handshake(stream).await.map_err(|_| failed())
	}

	/// One request of an intercepted connection.
	async fn send(&self, proxy: Arc<Proxy>, mut request: Request<Incoming>) -> Answer {
		let (host, port) = (self.host.as_str(), self.port);
		let policy = proxy.policy();
		if !policy.allows(host, port) {
			proxy.block(host, port, "not on the allow list");
			return forbidden();
		}
		// An absolute address or a CONNECT here would name a host the hello did not.
		if request.method() == Method::CONNECT
			|| request.uri().authority().is_some()
			|| !request.uri().path().starts_with('/')
		{
			return answer(StatusCode::BAD_REQUEST, "podkit: send a path\n");
		}
		let foreign = policy
			.placeholders
			.iter()
			.filter(|p| !self.intercept.headers.iter().any(|c| c.placeholder == **p));
		if foreign.into_iter().any(|p| carries(request.headers(), p)) {
			proxy.block(
				host,
				port,
				"a credential placeholder of another host was sent",
			);
			return forbidden();
		}
		let authority = if port == 443 {
			host.to_owned()
		} else {
			format!("{host}:{port}")
		};
		let Ok(authority) = HeaderValue::from_str(&authority) else {
			return forbidden();
		};
		let bodyless = request.method() == Method::HEAD;
		let headers = request.headers_mut();
		strip_connection_headers(headers);
		headers.remove(hyper::header::CONTENT_LENGTH);
		// A compressed or partial answer could not be searched for the value.
		headers.remove(hyper::header::RANGE);
		headers.remove(hyper::header::IF_RANGE);
		headers.insert(
			hyper::header::ACCEPT_ENCODING,
			HeaderValue::from_static("identity"),
		);
		headers.insert(hyper::header::HOST, authority);
		let Ok(needles) = fill(headers, &self.intercept) else {
			return answer(
				StatusCode::BAD_GATEWAY,
				"podkit: the credential cannot be a header value\n",
			);
		};
		let mut held = self.sender.lock().await;
		let kept = match held.take() {
			Some(mut kept) => kept.ready().await.is_ok().then_some(kept),
			None => None,
		};
		let mut sender = match kept {
			Some(sender) => sender,
			None => match self.open(&proxy).await {
				Ok(sender) => sender,
				Err(refused) => return *refused,
			},
		};
		let Ok(Ok(response)) = tokio::time::timeout(IDLE, sender.send_request(request)).await
		else {
			return answer(StatusCode::BAD_GATEWAY, "podkit: the host did not answer\n");
		};
		*held = Some(sender);
		drop(held);
		masked(response, needles, bodyless)
	}
}

/// The answer as the client gets it: searched for the credential, or refused when it cannot be.
fn masked(mut response: Response<Incoming>, needles: Needles, bodyless: bool) -> Answer {
	// Chunks are taken apart by hyper; any other coding would leave the value unreadable.
	let coded = |name, plain: &[u8]| {
		response
			.headers()
			.get_all(name)
			.iter()
			.any(|v| !v.as_bytes().eq_ignore_ascii_case(plain))
	};
	let encoded = coded(hyper::header::CONTENT_ENCODING, b"identity")
		|| coded(hyper::header::TRANSFER_ENCODING, b"chunked");
	if encoded || response.status() == StatusCode::SWITCHING_PROTOCOLS {
		return answer(
			StatusCode::BAD_GATEWAY,
			"podkit: the host answered in a form that cannot be checked\n",
		);
	}
	strip_connection_headers(response.headers_mut());
	// An unusual reason phrase would be written back as it came.
	response.extensions_mut().clear();
	for value in response.headers_mut().values_mut() {
		let mut scrub = Scrubber::new(needles.iter().cloned());
		let mut masked = scrub.push(value.as_bytes());
		masked.extend(scrub.finish());
		if masked != value.as_bytes() {
			*value = HeaderValue::from_bytes(&masked)
				.unwrap_or_else(|_| HeaderValue::from_static("***"));
		}
	}
	if !bodyless {
		response.headers_mut().remove(hyper::header::CONTENT_LENGTH);
	}
	response.map(|inner| {
		Masked {
			inner,
			scrubber: Scrubber::new(needles),
			done: false,
		}
		.boxed()
	})
}

fn server() -> hyper::server::conn::http1::Builder {
	let mut http = hyper::server::conn::http1::Builder::new();
	http.timer(TokioTimer::new())
		.header_read_timeout(HEAD_TIMEOUT)
		.max_buf_size(MAX_HEAD);
	http
}

/// Completes once `last` is `idle` in the past.
async fn quiet(last: &Mutex<Instant>, idle: Duration) {
	loop {
		let since = last
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.elapsed();
		let Some(left) = idle.checked_sub(since).filter(|l| !l.is_zero()) else {
			return;
		};
		tokio::time::sleep(left).await;
	}
}

/// The client's socket, noting when something last moved on it.
struct Noted {
	stream: TcpStream,
	last: Arc<Mutex<Instant>>,
}

impl Noted {
	fn note(&self) {
		*self.last.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
	}
}

impl AsyncRead for Noted {
	fn poll_read(
		mut self: Pin<&mut Self>,
		cx: &mut Context<'_>,
		buf: &mut ReadBuf<'_>,
	) -> Poll<std::io::Result<()>> {
		let before = buf.filled().len();
		let read = Pin::new(&mut self.stream).poll_read(cx, buf);
		if buf.filled().len() > before {
			self.note();
		}
		read
	}
}

impl AsyncWrite for Noted {
	fn poll_write(
		mut self: Pin<&mut Self>,
		cx: &mut Context<'_>,
		buf: &[u8],
	) -> Poll<std::io::Result<usize>> {
		let written = Pin::new(&mut self.stream).poll_write(cx, buf);
		if matches!(written, Poll::Ready(Ok(n)) if n > 0) {
			self.note();
		}
		written
	}

	fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
		Pin::new(&mut self.stream).poll_flush(cx)
	}

	fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
		Pin::new(&mut self.stream).poll_shutdown(cx)
	}
}

/// Copies both ways until both ends close, or nothing has moved for `idle`.
async fn pipe<A, B>(client: A, upstream: B, idle: Duration)
where
	A: AsyncRead + AsyncWrite,
	B: AsyncRead + AsyncWrite,
{
	async fn one(from: impl AsyncRead + Unpin, to: impl AsyncWrite + Unpin, last: &Mutex<Instant>) {
		let (mut from, mut to) = (from, to);
		let mut buffer = vec![0; 16 << 10];
		loop {
			match from.read(&mut buffer).await {
				Ok(0) | Err(_) => break,
				Ok(n) => {
					if to.write_all(&buffer[..n]).await.is_err() || to.flush().await.is_err() {
						break;
					}
					*last.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
				}
			}
		}
		let _ = to.shutdown().await;
	}
	let (client_read, client_write) = tokio::io::split(client);
	let (up_read, up_write) = tokio::io::split(upstream);
	let last = Mutex::new(Instant::now());
	tokio::select! {
		_ = async { tokio::join!(one(client_read, up_write, &last), one(up_read, client_write, &last)) } => {}
		() = quiet(&last, idle) => {}
	}
}

/// Passes a tunnel on once its hello names the host that was asked for.
async fn tunnel<S>(proxy: &Proxy, mut client: S, mut upstream: TcpStream, host: &str, port: u16)
where
	S: AsyncRead + AsyncWrite + Unpin,
{
	let mut seen = Vec::new();
	let checked = tokio::time::timeout(HEAD_TIMEOUT, async {
		let mut buffer = [0_u8; 4096];
		loop {
			match hello::server_name(&seen) {
				hello::Hello::More => {}
				hello::Hello::Name(name) => {
					return if allow::host(&name).as_deref() == Some(host) {
						Ok(())
					} else {
						Err("the TLS server name is another host's")
					};
				}
				hello::Hello::Refused(why) => return Err(why),
			}
			match client.read(&mut buffer).await {
				Ok(n) if n > 0 && seen.len() <= hello::MAX => seen.extend_from_slice(&buffer[..n]),
				_ => return Err("the tunnel closed before a TLS hello"),
			}
		}
	})
	.await;
	match checked {
		Ok(Ok(())) => {}
		Ok(Err(why)) => return proxy.block(host, port, why),
		Err(_) => return proxy.block(host, port, "no TLS hello came"),
	}
	if upstream.write_all(&seen).await.is_ok() {
		pipe(client, upstream, IDLE).await;
	}
}

/// Ends the client's TLS with the host's certificate and answers its requests.
async fn intercept<S>(proxy: Arc<Proxy>, client: S, upstream: Upstream)
where
	S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
	let start = tokio::time::timeout(
		HEAD_TIMEOUT,
		LazyConfigAcceptor::new(rustls::server::Acceptor::default(), client),
	)
	.await;
	let Ok(Ok(start)) = start else {
		return proxy.block(&upstream.host, upstream.port, "no TLS hello came");
	};
	if start
		.client_hello()
		.server_name()
		.and_then(allow::host)
		.as_deref()
		!= Some(upstream.host.as_str())
	{
		return proxy.block(
			&upstream.host,
			upstream.port,
			"the TLS server name is another host's",
		);
	}
	let accept = start.into_stream(upstream.intercept.tls.clone());
	let Ok(Ok(stream)) = tokio::time::timeout(HEAD_TIMEOUT, accept).await else {
		return;
	};
	let upstream = Arc::new(upstream);
	let service = service_fn(move |request| {
		let (proxy, upstream) = (proxy.clone(), upstream.clone());
		async move { Ok::<_, std::convert::Infallible>(upstream.send(proxy, request).await) }
	});
	let _ = server()
		.serve_connection(TokioIo::new(stream), service)
		.await;
}

/// `CONNECT host:port`. The tunnel holds the connection's `slot` as long as it lives.
async fn connect(
	proxy: Arc<Proxy>,
	slot: Arc<OwnedSemaphorePermit>,
	mut request: Request<Incoming>,
) -> Answer {
	let asked = request.uri().authority().map_or("", |a| a.as_str());
	let Some((host, port)) = allow::authority(asked) else {
		proxy.block(asked, 0, "not a host name and port");
		return forbidden();
	};
	let policy = proxy.policy();
	if !policy.allows(&host, port) {
		proxy.block(&host, port, "not on the allow list");
		return forbidden();
	}
	let credentials = policy.intercept.get(&(host.clone(), port)).cloned();
	let stream = match &credentials {
		Some(_) => None,
		None => match proxy.connect(&policy, &host, port).await {
			Ok(stream) => Some(stream),
			Err(why) => return unreached(&proxy, &host, port, &why),
		},
	};
	let upgrade = hyper::upgrade::on(&mut request);
	tokio::spawn(async move {
		let _slot = slot;
		let Ok(upgraded) = upgrade.await else { return };
		let client = TokioIo::new(upgraded);
		let carry = async {
			match (credentials, stream) {
				(Some(found), _) => {
					let upstream = Upstream {
						host: host.clone(),
						port,
						intercept: found,
						sender: tokio::sync::Mutex::new(None),
					};
					intercept(proxy.clone(), client, upstream).await;
				}
				(None, Some(stream)) => tunnel(&proxy, client, stream, &host, port).await,
				(None, None) => {}
			}
		};
		tokio::select! {
			() = carry => {}
			() = proxy.revoked(&host, port) => {}
		}
	});
	answer(StatusCode::OK, "")
}

/// Serves a client's connection. One that carries a plain HTTP exchange ends when its host
/// leaves the list, or nothing has moved on it for the idle limit: the request's and the
/// answer's bodies end with it.
async fn serve_one(proxy: Arc<Proxy>, stream: TcpStream, slot: Arc<OwnedSemaphorePermit>) {
	let last = Arc::new(Mutex::new(Instant::now()));
	let (target, mut watched) = watch::channel(None);
	let target = Arc::new(target);
	let serving = proxy.clone();
	let service = service_fn(move |request: Request<Incoming>| {
		let (proxy, slot, target) = (serving.clone(), slot.clone(), target.clone());
		async move {
			Ok::<_, std::convert::Infallible>(if request.method() == Method::CONNECT {
				target.send_replace(None);
				connect(proxy, slot, request).await
			} else {
				plain(proxy, &target, request).await
			})
		}
	});
	let stream = Noted {
		stream,
		last: last.clone(),
	};
	let served = server()
		.serve_connection(TokioIo::new(stream), service)
		.with_upgrades();
	let cut = async {
		loop {
			let exchange = watched.borrow_and_update().clone();
			let changed = match exchange {
				None => watched.changed().await,
				Some((host, port)) => tokio::select! {
					() = proxy.revoked(&host, port) => return,
					() = quiet(&last, proxy.idle) => return,
					changed = watched.changed() => changed,
				},
			};
			// The connection is ending by itself.
			if changed.is_err() {
				std::future::pending::<()>().await;
			}
		}
	};
	tokio::select! {
		_ = served => {}
		() = cut => {}
	}
}

/// Accepts the sandbox's connections for ever.
async fn accept(proxy: Arc<Proxy>, listener: TcpListener) {
	let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
	loop {
		let Ok((stream, peer)) = listener.accept().await else {
			tokio::time::sleep(Duration::from_millis(100)).await;
			continue;
		};
		let (network, mask) = proxy.policy().client_net;
		let IpAddr::V4(peer) = peer.ip() else {
			continue;
		};
		if u32::from(peer) & mask != network {
			continue;
		}
		let Ok(slot) = slots.clone().try_acquire_owned() else {
			continue;
		};
		tokio::spawn(serve_one(proxy.clone(), stream, Arc::new(slot)));
	}
}

fn roots(extra: Option<Vec<u8>>) -> Result<ClientConfig, String> {
	let mut store = RootCertStore {
		roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
	};
	if let Some(pem) = extra {
		for cert in CertificateDer::pem_slice_iter(&pem) {
			store
				.add(cert.map_err(|e| format!("{ROOTS}: {e}"))?)
				.map_err(|e| format!("{ROOTS}: {e}"))?;
		}
	}
	let provider = provider();
	let mut config = ClientConfig::builder_with_provider(provider)
		.with_safe_default_protocol_versions()
		.map_err(|e| e.to_string())?
		.with_root_certificates(store)
		.with_no_client_auth();
	config.alpn_protocols = vec![b"http/1.1".to_vec()];
	Ok(config)
}

async fn read_config(path: &Path) -> Result<(Vec<u8>, Config), String> {
	let bytes = tokio::fs::read(path)
		.await
		.map_err(|e| format!("reading the configuration: {e}"))?;
	// Not the error: it could quote a value.
	let config = serde_json::from_slice(&bytes)
		.map_err(|_| "the configuration cannot be read".to_owned())?;
	Ok((bytes, config))
}

/// Runs the proxy of the configuration in `dir` on `listen` until its sandbox's lifetime ends.
/// A changed file takes effect within a second.
///
/// # Errors
/// The configuration or the address cannot be used.
pub async fn run(dir: PathBuf, listen: String) -> Result<(), String> {
	let path = dir.join(CONFIG);
	let (mut bytes, config) = read_config(&path).await?;
	let expires = UNIX_EPOCH + Duration::from_secs(config.expires_at);
	let (publish, policy) = watch::channel(Arc::new(Policy::new(&config)?));
	let upstream = roots(tokio::fs::read(dir.join(ROOTS)).await.ok())?;
	let proxy = Arc::new(Proxy {
		policy,
		stats: Mutex::default(),
		upstream: TlsConnector::from(Arc::new(upstream)),
		#[cfg(test)]
		loopback: false,
		idle: IDLE,
	});
	let listener = TcpListener::bind(&listen)
		.await
		.map_err(|e| format!("listening on {listen}: {e}"))?;
	tokio::spawn(accept(proxy.clone(), listener));
	let mut reload = tokio::time::interval(RELOAD_EVERY);
	let mut report = tokio::time::interval(REPORT_EVERY);
	loop {
		tokio::select! {
			_ = reload.tick() => {
				if SystemTime::now() >= expires {
					return Ok(());
				}
				let Ok((new, config)) = read_config(&path).await else { continue };
				if new == bytes {
					continue;
				}
				match Policy::new(&config) {
					Ok(policy) => {
						publish.send_replace(Arc::new(policy));
						bytes = new;
					}
					Err(e) => eprintln!("the new configuration is refused: {e}"),
				}
			}
			_ = report.tick() => {
				if let Some(blocks) = proxy.report()
					&& let Ok(line) = serde_json::to_string(&blocks)
				{
					println!("{line}");
				}
			}
		}
	}
}
