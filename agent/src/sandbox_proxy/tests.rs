//! The proxy against upstreams on loopback, which only its tests may reach.

use std::fmt::Write as _;
use std::io;

use time::OffsetDateTime;

use super::*;
use crate::sandbox_proxy::certs::Authority;

const SECRET: &str = "sk-live-0123456789";
const PLACEHOLDER: &str = "podkit-secret-abcdef";

fn authority() -> Authority {
	let now = OffsetDateTime::now_utc();
	Authority::new(
		"test",
		now - time::Duration::hours(1),
		now + time::Duration::hours(1),
	)
	.unwrap()
}

fn binding(ca: &Authority, port: u16) -> Binding {
	let (cert, key) = ca.server("localhost").unwrap();
	Binding {
		host: "localhost".to_owned(),
		port,
		header: "authorization".to_owned(),
		placeholder: PLACEHOLDER.to_owned(),
		value: SECRET.to_owned(),
		masks: Vec::new(),
		cert: STANDARD.encode(cert),
		key: STANDARD.encode(key),
	}
}

fn config(allow: &[String]) -> Config {
	Config {
		client_net: "127.0.0.0/8".to_owned(),
		expires_at: u64::MAX,
		allow: allow.to_vec(),
		refused: Vec::new(),
		inject: Vec::new(),
	}
}

struct Running {
	address: SocketAddr,
	proxy: Arc<Proxy>,
	publish: watch::Sender<Arc<Policy>>,
}

/// A proxy on loopback whose upstreams are trusted when `roots` signed them.
async fn proxy(config: &Config, roots_pem: Option<&str>, loopback: bool) -> Running {
	idling(config, roots_pem, loopback, IDLE).await
}

async fn idling(
	config: &Config,
	roots_pem: Option<&str>,
	loopback: bool,
	idle: Duration,
) -> Running {
	let (publish, policy) = watch::channel(Arc::new(Policy::new(config).unwrap()));
	let upstream = roots(roots_pem.map(|p| p.as_bytes().to_vec())).unwrap();
	let proxy = Arc::new(Proxy {
		policy,
		stats: Mutex::default(),
		upstream: TlsConnector::from(Arc::new(upstream)),
		loopback,
		idle,
	});
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let address = listener.local_addr().unwrap();
	tokio::spawn(accept(proxy.clone(), listener));
	Running {
		address,
		proxy,
		publish,
	}
}

/// Answers every request with its head as text, over TLS with a certificate of `ca` when given.
async fn upstream(ca: Option<&Authority>) -> u16 {
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let port = listener.local_addr().unwrap().port();
	let tls = ca.map(|ca| {
		let mut tls = binding(ca, port);
		tls.value = String::new();
		tokio_rustls::TlsAcceptor::from(server_tls(&tls).unwrap())
	});
	let echo = |request: Request<Incoming>| async move {
		let mut head = format!("{} {}\n", request.method(), request.uri());
		for (name, value) in request.headers() {
			let _ = writeln!(head, "{name}: {}", value.to_str().unwrap_or("?"));
		}
		let location = request
			.headers()
			.get("authorization")
			.cloned()
			.unwrap_or_else(|| HeaderValue::from_static("none"));
		let body = request.into_body().collect().await?.to_bytes();
		let _ = writeln!(head, "body: {}", String::from_utf8_lossy(&body));
		let mut response = Response::new(Full::new(Bytes::from(head)));
		response.headers_mut().insert("x-echo", location);
		Ok::<_, hyper::Error>(response)
	};
	tokio::spawn(async move {
		while let Ok((stream, _)) = listener.accept().await {
			let tls = tls.clone();
			tokio::spawn(async move {
				let http = hyper::server::conn::http1::Builder::new();
				match tls {
					Some(tls) => {
						let Ok(stream) = tls.accept(stream).await else {
							return;
						};
						let _ = http
							.serve_connection(TokioIo::new(stream), service_fn(echo))
							.await;
					}
					None => {
						let _ = http
							.serve_connection(TokioIo::new(stream), service_fn(echo))
							.await;
					}
				}
			});
		}
	});
	port
}

/// The head of the proxy's answer to what was written.
async fn head(stream: &mut TcpStream, request: &str) -> String {
	stream.write_all(request.as_bytes()).await.unwrap();
	let mut got = Vec::new();
	let mut byte = [0];
	while !got.ends_with(b"\r\n\r\n") && stream.read(&mut byte).await.unwrap_or(0) == 1 {
		got.push(byte[0]);
	}
	String::from_utf8_lossy(&got)
		.lines()
		.next()
		.unwrap_or_default()
		.to_owned()
}

async fn open(running: &Running, authority: &str) -> (TcpStream, String) {
	let mut stream = TcpStream::connect(running.address).await.unwrap();
	let status = head(
		&mut stream,
		&format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n"),
	)
	.await;
	(stream, status)
}

/// TLS through an open tunnel, naming `sni`, trusting `ca`.
async fn tls(
	stream: TcpStream,
	ca: &Authority,
	sni: &str,
) -> io::Result<tokio_rustls::client::TlsStream<TcpStream>> {
	let connector = TlsConnector::from(Arc::new(roots(Some(ca.pem.clone().into_bytes())).unwrap()));
	let name = ServerName::try_from(sni.to_owned()).unwrap();
	connector.connect(name, stream).await
}

/// Writes `request` and reads until the answer's end.
async fn ask(stream: &mut (impl AsyncRead + AsyncWrite + Unpin), request: &str) -> String {
	stream.write_all(request.as_bytes()).await.unwrap();
	let mut got = Vec::new();
	let _ = tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut got)).await;
	String::from_utf8_lossy(&got).into_owned()
}

fn reasons(running: &Running) -> Vec<(String, u16, String)> {
	let blocks = running.proxy.report().unwrap_or_default();
	blocks
		.recent
		.into_iter()
		.map(|b| (b.host, b.port, b.reason))
		.collect()
}

#[tokio::test]
async fn only_listed_names_that_resolve_to_public_addresses_are_reached() {
	let port = upstream(None).await;
	let running = proxy(&config(&[format!("localhost:{port}")]), None, false).await;
	let refused = "HTTP/1.1 403 Forbidden";
	// Listed, and it resolves to loopback: refused at connect time.
	let (_, status) = open(&running, &format!("localhost:{port}")).await;
	assert_eq!(status, refused);
	// Not listed, another port, an address in any notation, userinfo.
	for authority in [
		"other.example:443",
		"localhost:1",
		"127.0.0.1:443",
		"2130706433:443",
		"[::1]:443",
		"a@localhost:443",
	] {
		let (_, status) = open(&running, authority).await;
		assert_eq!(status, refused, "{authority}");
	}
	let mut stream = TcpStream::connect(running.address).await.unwrap();
	for request in [
		format!("GET http://localhost:{port}/ HTTP/1.1\r\nHost: x\r\n\r\n"),
		"GET http://user@localhost/ HTTP/1.1\r\nHost: x\r\n\r\n".to_owned(),
		"GET http://169.254.169.254/latest HTTP/1.1\r\nHost: x\r\n\r\n".to_owned(),
	] {
		assert_eq!(head(&mut stream, &request).await, refused, "{request}");
		stream = TcpStream::connect(running.address).await.unwrap();
	}
	let blocks = running.proxy.report().unwrap();
	assert_eq!(blocks.blocked, 10);
	assert!(blocks.recent.iter().any(|b| b.host == "localhost"
		&& b.reason == "the name resolves to a private or refused address"));
}

#[tokio::test]
async fn addresses_named_as_refused_are_not_reached() {
	let mut given = config(&[]);
	given.refused = vec!["93.184.216.34".parse().unwrap()];
	let running = proxy(&given, None, false).await;
	let policy = running.proxy.policy();
	let public = |a: &str| running.proxy.public(&policy, a.parse().unwrap());
	assert!(public("1.1.1.1"));
	for address in [
		"93.184.216.34",
		"10.0.0.1",
		"100.64.0.1",
		"172.16.0.1",
		"192.168.1.1",
		"169.254.169.254",
		"127.0.0.1",
		"0.0.0.0",
		"198.18.0.1",
		"224.0.0.1",
		"::1",
		"::ffff:10.0.0.1",
	] {
		assert!(!public(address), "{address}");
	}
}

#[tokio::test]
async fn a_tunnel_carries_nothing_until_its_hello_names_the_host() {
	let ca = authority();
	let port = upstream(Some(&ca)).await;
	let running = proxy(&config(&[format!("localhost:{port}")]), None, true).await;
	let request = "GET /a HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";

	let (stream, status) = open(&running, &format!("localhost:{port}")).await;
	assert_eq!(status, "HTTP/1.1 200 OK");
	let mut stream = tls(stream, &ca, "localhost").await.unwrap();
	assert!(ask(&mut stream, request).await.contains("GET /a\n"));

	// Domain fronting: the tunnel to one name, the hello for another.
	let (stream, _) = open(&running, &format!("localhost:{port}")).await;
	assert!(tls(stream, &ca, "fronted.example").await.is_err());
	assert_eq!(
		reasons(&running),
		[(
			"localhost".to_owned(),
			port,
			"the TLS server name is another host's".to_owned()
		)]
	);

	// Not TLS at all.
	let (mut stream, _) = open(&running, &format!("localhost:{port}")).await;
	assert_eq!(ask(&mut stream, "GET / HTTP/1.1\r\n\r\n").await, "");
}

#[tokio::test]
async fn a_credential_reaches_its_host_in_its_header_and_never_comes_back() {
	let inject_ca = authority();
	let upstream_ca = authority();
	let port = upstream(Some(&upstream_ca)).await;
	let mut given = config(&[format!("localhost:{port}")]);
	given.inject = vec![binding(&inject_ca, port)];
	let running = proxy(&given, Some(&upstream_ca.pem), true).await;

	let (stream, status) = open(&running, &format!("localhost:{port}")).await;
	assert_eq!(status, "HTTP/1.1 200 OK");
	let mut stream = tls(stream, &inject_ca, "localhost").await.unwrap();
	let got = ask(
		&mut stream,
		&format!(
			"POST /v1?key={PLACEHOLDER} HTTP/1.1\r\nHost: evil.example\r\nAuthorization: Bearer {PLACEHOLDER}\r\nX-Other: {PLACEHOLDER}\r\nRange: bytes=0-3\r\nAccept-Encoding: gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{PLACEHOLDER}",
			PLACEHOLDER.len()
		),
	)
	.await;
	assert!(!got.contains(SECRET), "{got}");
	assert!(!got.contains("sk-live"), "{got}");
	// The upstream echoed what it got: the header with the value, which is masked on the way
	// back; the other header, the address and the body with the placeholder they had.
	assert!(
		got.contains(&format!("x-echo: Bearer {PLACEHOLDER}\r\n")),
		"{got}"
	);
	assert!(
		got.contains(&format!("authorization: Bearer {PLACEHOLDER}\n")),
		"{got}"
	);
	assert!(got.contains(&format!("x-other: {PLACEHOLDER}\n")), "{got}");
	assert!(
		got.contains(&format!("POST /v1?key={PLACEHOLDER}\n")),
		"{got}"
	);
	assert!(got.contains(&format!("body: {PLACEHOLDER}\n")), "{got}");
	assert!(got.contains(&format!("host: localhost:{port}\n")), "{got}");
	assert!(got.contains("accept-encoding: identity\n"), "{got}");
	assert!(!got.contains("range:"), "{got}");
}

#[tokio::test]
async fn a_basic_credential_is_filled_and_masked() {
	let inject_ca = authority();
	let mut given = config(&[]);
	given.inject = vec![binding(&inject_ca, 443)];
	let policy = Policy::new(&given).unwrap();
	let intercept = &policy.intercept[&("localhost".to_owned(), 443)];
	let mut headers = HeaderMap::new();
	let sent = format!("Basic {}", STANDARD.encode(format!("git:{PLACEHOLDER}")));
	headers.insert("authorization", sent.parse().unwrap());
	let needles = fill(&mut headers, intercept).unwrap();
	let filled = STANDARD.encode(format!("git:{SECRET}"));
	assert_eq!(headers["authorization"], format!("Basic {filled}"));
	assert!(needles.iter().any(|(n, _)| n == filled.as_bytes()));
}

#[tokio::test]
async fn a_request_framed_twice_is_sent_on_once() {
	let port = upstream(None).await;
	let running = proxy(&config(&[format!("localhost:{port}")]), None, true).await;
	let mut stream = TcpStream::connect(running.address).await.unwrap();
	let got = ask(
		&mut stream,
		&format!(
			"POST http://localhost:{port}/a HTTP/1.1\r\nHost: x\r\nContent-Length: 4\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n3\r\nabc\r\n0\r\n\r\nGET http://localhost:{port}/smuggled HTTP/1.1\r\n\r\n"
		),
	)
	.await;
	assert!(!got.contains("/smuggled"), "{got}");
	assert!(!got.contains("content-length: 4"), "{got}");
}

#[tokio::test]
async fn a_placeholder_leaves_only_for_its_host() {
	let ca = authority();
	let port = upstream(None).await;
	let mut given = config(&[format!("localhost:{port}")]);
	given.inject = vec![binding(&ca, 443)];
	let running = proxy(&given, None, true).await;
	let mut stream = TcpStream::connect(running.address).await.unwrap();
	let request = format!(
		"GET http://localhost:{port}/ HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {PLACEHOLDER}\r\n\r\n"
	);
	assert_eq!(head(&mut stream, &request).await, "HTTP/1.1 403 Forbidden");
}

#[tokio::test]
async fn taking_a_host_off_the_list_closes_its_tunnels() {
	let ca = authority();
	let port = upstream(Some(&ca)).await;
	let allow = [format!("localhost:{port}")];
	let running = proxy(&config(&allow), None, true).await;
	let (stream, _) = open(&running, &format!("localhost:{port}")).await;
	let mut stream = tls(stream, &ca, "localhost").await.unwrap();
	running
		.publish
		.send_replace(Arc::new(Policy::new(&config(&[])).unwrap()));
	let mut got = [0; 1];
	let closed = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut got)).await;
	assert!(matches!(closed, Ok(Ok(0) | Err(_))), "{closed:?}");
	let (_, status) = open(&running, &format!("localhost:{port}")).await;
	assert_eq!(status, "HTTP/1.1 403 Forbidden");
}

/// Answers every TLS request with `answer` as written.
async fn raw_upstream(ca: &Authority, answer: String) -> u16 {
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let port = listener.local_addr().unwrap().port();
	let tls = tokio_rustls::TlsAcceptor::from(server_tls(&binding(ca, port)).unwrap());
	tokio::spawn(async move {
		while let Ok((stream, _)) = listener.accept().await {
			let Ok(mut stream) = tls.accept(stream).await else {
				continue;
			};
			let mut request = [0; 4096];
			let _ = stream.read(&mut request).await;
			let _ = stream.write_all(answer.as_bytes()).await;
			let _ = stream.shutdown().await;
		}
	});
	port
}

#[tokio::test]
async fn an_answer_that_cannot_be_searched_for_the_value_is_not_passed_on() {
	for head in [
		"content-encoding: gzip\r\ncontent-length: 18",
		"transfer-encoding: gzip, chunked",
	] {
		let inject_ca = authority();
		let upstream_ca = authority();
		let port = raw_upstream(
			&upstream_ca,
			format!("HTTP/1.1 200 OK\r\n{head}\r\n\r\n12\r\n{SECRET}\r\n0\r\n\r\n"),
		)
		.await;
		let mut given = config(&[format!("localhost:{port}")]);
		given.inject = vec![binding(&inject_ca, port)];
		let running = proxy(&given, Some(&upstream_ca.pem), true).await;
		let (stream, _) = open(&running, &format!("localhost:{port}")).await;
		let mut stream = tls(stream, &inject_ca, "localhost").await.unwrap();
		let got = ask(
			&mut stream,
			"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
		)
		.await;
		assert!(got.starts_with("HTTP/1.1 502"), "{head}: {got}");
		assert!(!got.contains(SECRET), "{got}");
	}
}

#[tokio::test]
async fn a_secret_inside_a_composite_value_is_masked_alone() {
	const RAW: &str = "tok-0123456789";
	let inject_ca = authority();
	let upstream_ca = authority();
	// The host echoes only the token, not the header it got.
	let answer = format!(
		"HTTP/1.1 200 OK\r\nx-echo: {RAW}\r\ncontent-length: {}\r\n\r\n{RAW}",
		RAW.len()
	);
	let port = raw_upstream(&upstream_ca, answer).await;
	let mut given = config(&[format!("localhost:{port}")]);
	let mut composite = binding(&inject_ca, port);
	composite.value = format!("Bearer {RAW}");
	composite.masks = vec![RAW.to_owned()];
	given.inject = vec![composite];
	let running = proxy(&given, Some(&upstream_ca.pem), true).await;
	let (stream, _) = open(&running, &format!("localhost:{port}")).await;
	let mut stream = tls(stream, &inject_ca, "localhost").await.unwrap();
	let got = ask(
		&mut stream,
		&format!(
			"GET / HTTP/1.1\r\nHost: localhost\r\nAuthorization: {PLACEHOLDER}\r\nConnection: close\r\n\r\n"
		),
	)
	.await;
	assert!(got.starts_with("HTTP/1.1 200"), "{got}");
	assert!(!got.contains(RAW), "{got}");
	assert!(got.contains(&format!("x-echo: {PLACEHOLDER}")), "{got}");
}

#[tokio::test]
async fn open_tunnels_count_against_the_connection_limit() {
	let port = upstream(None).await;
	let authority = format!("localhost:{port}");
	let running = proxy(&config(std::slice::from_ref(&authority)), None, true).await;
	let mut tunnels = Vec::new();
	for _ in 0..MAX_CONNECTIONS {
		let (stream, status) = open(&running, &authority).await;
		assert_eq!(status, "HTTP/1.1 200 OK");
		tunnels.push(stream);
	}
	let (_, status) = open(&running, &authority).await;
	assert_eq!(status, "", "one more than the limit is dropped");
}

/// Answers each request with the start of a body that never ends, then says nothing.
async fn stalling_upstream() -> u16 {
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let port = listener.local_addr().unwrap().port();
	tokio::spawn(async move {
		let mut held = Vec::new();
		while let Ok((mut stream, _)) = listener.accept().await {
			let mut request = [0; 4096];
			let _ = stream.read(&mut request).await;
			let _ = stream
				.write_all(b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n2\r\nhi\r\n")
				.await;
			held.push(stream);
		}
	});
	port
}

/// A plain download through `running` that has begun and is still going.
async fn downloading(running: &Running, port: u16) -> TcpStream {
	let mut stream = TcpStream::connect(running.address).await.unwrap();
	let status = head(
		&mut stream,
		&format!("GET http://localhost:{port}/ HTTP/1.1\r\nHost: localhost\r\n\r\n"),
	)
	.await;
	assert_eq!(status, "HTTP/1.1 200 OK");
	stream
}

/// Whether the connection ends soon, without the answer having been finished.
async fn cut(stream: &mut TcpStream) -> bool {
	let mut got = Vec::new();
	let ended = tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut got)).await;
	ended.is_ok() && !got.ends_with(b"0\r\n\r\n")
}

#[tokio::test]
async fn taking_a_host_off_the_list_ends_its_plain_exchanges() {
	let port = stalling_upstream().await;
	let running = proxy(&config(&[format!("localhost:{port}")]), None, true).await;
	let mut stream = downloading(&running, port).await;
	let policy = Policy::new(&config(&[])).unwrap();
	running.publish.send_replace(Arc::new(policy));
	assert!(cut(&mut stream).await);
}

#[tokio::test]
async fn a_plain_exchange_that_stalls_is_ended() {
	let port = stalling_upstream().await;
	let listed = config(&[format!("localhost:{port}")]);
	let running = idling(&listed, None, true, Duration::from_millis(200)).await;
	let mut stream = downloading(&running, port).await;
	assert!(cut(&mut stream).await);
}

#[tokio::test]
async fn only_the_sandboxs_own_network_is_served() {
	let mut given = config(&[]);
	given.client_net = "10.9.8.0/24".to_owned();
	let running = proxy(&given, None, false).await;
	let mut stream = TcpStream::connect(running.address).await.unwrap();
	let got = ask(
		&mut stream,
		"GET http://example.com/ HTTP/1.1\r\nHost: x\r\n\r\n",
	)
	.await;
	assert_eq!(got, "");
}
