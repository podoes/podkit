//! An application whose container runs on server B, served through server A's Traefik (#247),
//! with two real agents, each on a private Podman store of its own.
//!
//! B publishes a private entrypoint on the machine's own address; A, the edge, gets the routes by
//! `PUT /v1/ingress/remote-routes` and reaches B on that address. Each store's networking is
//! pasta with the host's addresses not copied into the namespace: by default a container could
//! not reach an address of its own host, which here is the other store's published port.
//!
//! TLS and ACME cannot be exercised on a machine: A's ACME directory is a closed port, so its
//! HTTPS routers answer with Traefik's default certificate, which is what the requests accept.
//!
//! Run explicitly: `cargo test -p agent --test remote_routes -- --ignored --test-threads=1`.

use std::future::Future;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use agent::podman::Podman;
use proto::{
	AccessRules, DeploySpec, Event, Ingress, PathRoute, PrivateEntry, Proxy, RemoteRoute,
	RemoteRoutes, Routing, Source, Strategy,
};

const A_WEB: u16 = 28580;
const A_TLS: u16 = 28581;
const B_WEB: u16 = 28590;
const B_TLS: u16 = 28591;
const B_PRIVATE: u16 = 28592;
const WHOAMI: &str = "docker.io/traefik/whoami:latest";
const TRAEFIK: &str = agent::ingress::TRAEFIK_CONTAINER_NAME;
const HASH_LABEL: &str = "podkit.config-hash";
/// bcrypt of `hunter2`.
const HUNTER2: &str = "$2b$05$W.w34vrxTaQg9NH8RdDk5.fnP4W7gppwjkNuuVGKF/eIbgk2razzW";
/// Containers that only make Traefik's provider inspect for a while.
const DECOYS: u32 = 160;
const HEALTH_INTERVAL: Duration = Duration::from_secs(5);

const HOSTS: [&str; 5] = [
	"local.edge.test",
	"app7.edge.test",
	"sub.wild7.edge.test",
	"app8.edge.test",
	"app9.edge.test",
];

/// Pasta with an address of its own: the namespace does not own the host's, so connecting to it
/// goes out to the host, where the other store's forward listens.
const CONTAINERS_CONF: &str = "[network]\npasta_options = [\"--address\", \"10.77.0.2\", \
	\"--netmask\", \"24\", \"--gateway\", \"10.77.0.1\", \"--no-copy-addrs\", \"--no-copy-routes\"]\n";

/// A Podman service on a store of its own, torn down with everything in it.
struct Store {
	dir: PathBuf,
	service: std::process::Child,
}

impl Store {
	fn start(name: &str) -> Self {
		let dir = std::env::temp_dir().join(format!("podkit-rr-{}-{name}", std::process::id()));
		let _ = Command::new("podman")
			.args(["unshare", "rm", "-rf"])
			.arg(&dir)
			.status();
		std::fs::create_dir_all(dir.join("root")).unwrap();
		std::fs::create_dir_all(dir.join("run")).unwrap();
		std::fs::write(dir.join("containers.conf"), CONTAINERS_CONF).unwrap();
		let service = Command::new("podman")
			.env("CONTAINERS_CONF", dir.join("containers.conf"))
			.args(["--root", dir.join("root").to_str().unwrap()])
			.args(["--runroot", dir.join("run").to_str().unwrap()])
			.args(["system", "service", "--time", "0"])
			.arg(format!("unix://{}", dir.join("podman.sock").display()))
			.stdout(Stdio::null())
			.stderr(std::fs::File::create(dir.join("service.log")).unwrap())
			.spawn()
			.expect("start podman service");
		let store = Self { dir, service };
		for _ in 0..100 {
			if store.dir.join("podman.sock").exists() {
				return store;
			}
			std::thread::sleep(Duration::from_millis(100));
		}
		panic!("podman service of {name} never came up");
	}

	fn socket(&self) -> String {
		self.dir.join("podman.sock").display().to_string()
	}

	fn podman(&self) -> Podman {
		Podman::connect(&self.socket()).expect("connect to the private podman")
	}

	fn cli(&self, args: &[&str]) -> std::process::Output {
		Command::new("podman")
			.env("CONTAINERS_CONF", self.dir.join("containers.conf"))
			.args(["--root", self.dir.join("root").to_str().unwrap()])
			.args(["--runroot", self.dir.join("run").to_str().unwrap()])
			.args(args)
			.output()
			.expect("run podman")
	}

	/// Copies `image` from the user's store, or pulls it when it is not there.
	fn load(&self, image: &str) {
		let here = Command::new("podman")
			.args(["image", "exists", image])
			.status()
			.unwrap()
			.success();
		if here {
			let copied = Command::new("sh")
				.arg("-c")
				.arg("podman save \"$1\" | podman --root \"$2\" --runroot \"$3\" load -q")
				.arg("sh")
				.arg(image)
				.arg(self.dir.join("root"))
				.arg(self.dir.join("run"))
				.output()
				.unwrap();
			assert!(copied.status.success(), "copying {image}");
		} else {
			let pulled = self.cli(&["pull", "-q", image]);
			assert!(pulled.status.success(), "pulling {image}");
		}
	}

	fn logs(&self, container: &str) -> String {
		let out = self.cli(&["logs", container]);
		format!(
			"{}{}",
			String::from_utf8_lossy(&out.stdout),
			String::from_utf8_lossy(&out.stderr)
		)
	}
}

impl Drop for Store {
	fn drop(&mut self) {
		let _ = self.cli(&["rm", "-fa", "-t", "0"]);
		let _ = self.service.kill();
		let _ = self.service.wait();
		let _ = Command::new("podman")
			.args(["unshare", "rm", "-rf"])
			.arg(&self.dir)
			.status();
		let _ = std::fs::remove_dir_all(&self.dir);
	}
}

/// The real `podkit-agent` binary on a data directory of its own, spoken to over its socket.
struct Agent {
	child: tokio::process::Child,
	data: PathBuf,
	podman_socket: String,
	http: reqwest::Client,
}

impl Agent {
	async fn start(data: &Path, podman_socket: &str) -> Self {
		std::fs::create_dir_all(data).unwrap();
		let log = std::fs::OpenOptions::new()
			.create(true)
			.append(true)
			.open(data.join("agent.log"))
			.unwrap();
		let child = tokio::process::Command::new(env!("CARGO_BIN_EXE_podkit-agent"))
			.args(["--data-dir", data.to_str().unwrap()])
			.args(["--podman-socket", podman_socket])
			.stdout(Stdio::null())
			.stderr(log)
			.kill_on_drop(true)
			.spawn()
			.expect("start the agent");
		let http = reqwest::Client::builder()
			.unix_socket(data.join("agent.sock"))
			.build()
			.unwrap();
		let agent = Self {
			child,
			data: data.to_path_buf(),
			podman_socket: podman_socket.to_string(),
			http,
		};
		eventually("the agent answers", Duration::from_secs(30), || async {
			let r = agent.http.get("http://agent/v1/health").send().await.ok()?;
			r.status().is_success().then_some(())
		})
		.await;
		agent
	}

	async fn restart(&mut self) {
		self.child.kill().await.unwrap();
		let _ = std::fs::remove_file(self.data.join("agent.sock"));
		*self = Self::start(&self.data.clone(), &self.podman_socket.clone()).await;
	}

	async fn send(&self, method: reqwest::Method, path: &str, body: Vec<u8>) -> (u16, String) {
		let r = self
			.http
			.request(method, format!("http://agent{path}"))
			.header("content-type", "application/json")
			.body(body)
			.send()
			.await
			.expect("agent request");
		(r.status().as_u16(), r.text().await.unwrap())
	}

	async fn post(&self, path: &str, body: &impl serde::Serialize) -> (u16, String) {
		self.send(
			reqwest::Method::POST,
			path,
			serde_json::to_vec(body).unwrap(),
		)
		.await
	}

	async fn put(&self, path: &str, body: &impl serde::Serialize) -> (u16, String) {
		self.send(
			reqwest::Method::PUT,
			path,
			serde_json::to_vec(body).unwrap(),
		)
		.await
	}

	async fn deploy(&self, spec: &DeploySpec) {
		let (status, body) = self.post("/v1/deploy", spec).await;
		let last: Event = serde_json::from_str(body.lines().last().expect("an event")).unwrap();
		assert!(
			status == 200 && matches!(last, Event::Deployed { .. }),
			"deploy {}: {body}",
			spec.service
		);
	}
}

async fn eventually<T, F, Fut>(what: &str, timeout: Duration, mut attempt: F) -> T
where
	F: FnMut() -> Fut,
	Fut: Future<Output = Option<T>>,
{
	let start = Instant::now();
	loop {
		if let Some(found) = attempt().await {
			return found;
		}
		assert!(start.elapsed() < timeout, "gave up waiting: {what}");
		tokio::time::sleep(Duration::from_millis(300)).await;
	}
}

struct Reply {
	status: u16,
	headers: reqwest::header::HeaderMap,
	body: String,
}

impl Reply {
	fn header(&self, name: &str) -> &str {
		self.headers.get(name).map_or("", |v| v.to_str().unwrap())
	}
}

async fn reply(r: reqwest::Result<reqwest::Response>) -> Option<Reply> {
	let r = r.ok()?;
	Some(Reply {
		status: r.status().as_u16(),
		headers: r.headers().clone(),
		body: r.text().await.ok()?,
	})
}

/// HTTPS on A's port for `host`, which resolves to loopback; the certificate is Traefik's own.
fn edge_client() -> reqwest::Client {
	let mut builder = reqwest::Client::builder()
		.redirect(reqwest::redirect::Policy::none())
		.timeout(Duration::from_secs(8))
		.danger_accept_invalid_certs(true);
	for host in HOSTS {
		builder = builder.resolve(host, SocketAddr::from(([127, 0, 0, 1], A_TLS)));
	}
	builder.build().unwrap()
}

async fn https(client: &reqwest::Client, host: &str, path: &str) -> Option<Reply> {
	reply(
		client
			.get(format!("https://{host}:{A_TLS}{path}"))
			.send()
			.await,
	)
	.await
}

async fn http_on(addr: SocketAddr, host: &str, path: &str) -> Option<Reply> {
	let client = reqwest::Client::builder()
		.redirect(reqwest::redirect::Policy::none())
		.timeout(Duration::from_secs(5))
		.build()
		.unwrap();
	reply(
		client
			.get(format!("http://{addr}{path}"))
			.header("Host", host)
			.send()
			.await,
	)
	.await
}

/// The machine's own address on its default route: the "private address" of B.
fn private_ip() -> IpAddr {
	let socket = UdpSocket::bind("0.0.0.0:0").unwrap();
	socket
		.connect("192.0.2.1:9")
		.expect("this test needs a non-loopback address and a default route");
	socket.local_addr().unwrap().ip()
}

fn b_ingress(ip: IpAddr) -> Ingress {
	Ingress {
		http_port: B_WEB,
		https_port: B_TLS,
		acme_email: None,
		proxy: Proxy::Traefik,
		acme_directory: None,
		acme_ca_file: None,
		dns: Vec::new(),
		private: Some(PrivateEntry {
			host_ip: ip.to_string(),
			port: B_PRIVATE,
		}),
	}
}

fn a_ingress() -> Ingress {
	Ingress {
		http_port: A_WEB,
		https_port: A_TLS,
		acme_email: Some("test@podkit.dev".to_string()),
		proxy: Proxy::Traefik,
		acme_directory: Some("https://127.0.0.1:9/directory".to_string()),
		acme_ca_file: None,
		dns: Vec::new(),
		private: None,
	}
}

fn app_on_b(service: &str, edge_hosts: &[&str], ip: IpAddr) -> DeploySpec {
	DeploySpec {
		service: service.to_string(),
		instance_id: 1,
		source: Source::Image {
			reference: WHOAMI.to_string(),
			pull: false,
			auth: None,
		},
		env: vec![],
		command: None,
		container_port: Some(80),
		routing: Some(Routing {
			http_hosts: vec![],
			https_hosts: vec![],
			dns_hosts: vec![],
			paths: vec![],
			www: vec![],
			https_port: None,
			access: None,
			edge_hosts: edge_hosts.iter().map(ToString::to_string).collect(),
			tunnel_hosts: vec![],
		}),
		network_aliases: vec![],
		volumes: vec![],
		published_ports: vec![],
		memory_bytes: None,
		cpu_cores: None,
		strategy: Strategy::Recreate,
		ingress: b_ingress(ip),
		gpus: None,
		entrypoint: None,
		shm_bytes: None,
		stop_timeout_s: Some(1),
		networks: Vec::new(),
		options: proto::ContainerOptions::default(),
		attach: Vec::new(),
		health: None,
		replicas: None,
		auto_update: false,
		sleep: None,
		canary: None,
		egress: None,
	}
}

fn custom(hosts: &[&str]) -> Routing {
	Routing {
		http_hosts: vec![],
		https_hosts: hosts.iter().map(ToString::to_string).collect(),
		dns_hosts: vec![],
		paths: vec![],
		www: vec![],
		https_port: Some(A_TLS),
		access: None,
		edge_hosts: vec![],
		tunnel_hosts: vec![],
	}
}

/// The header lines `whoami` echoes for `name`.
fn echoed<'a>(reply: &'a Reply, name: &str) -> Vec<&'a str> {
	let prefix = format!("{name}: ");
	reply
		.body
		.lines()
		.filter_map(|l| l.strip_prefix(&prefix))
		.collect()
}

/// A whoami on A itself, so what it echoes is the request as A's Traefik forwards it.
fn local_app_on_a(ip: IpAddr) -> DeploySpec {
	let mut spec = app_on_b("app-3", &[], ip);
	spec.ingress = a_ingress();
	spec.routing = Some(custom(&["local.edge.test"]));
	spec
}

fn route(service: &str, routing: Routing, ip: IpAddr) -> RemoteRoute {
	RemoteRoute {
		service: service.to_string(),
		routing,
		backend: format!("{ip}:{B_PRIVATE}"),
		health_path: "/health".to_string(),
	}
}

/// app-7: two hosts, one of them under B's wildcard, a path with its prefix stripped, a response
/// header and HTTP to HTTPS. app-8 asks for a password; app-9 admits one documentation range.
fn table(ip: IpAddr, with_nine: bool) -> RemoteRoutes {
	let mut seven = custom(&["app7.edge.test", "sub.wild7.edge.test"]);
	seven.paths = vec![PathRoute {
		host: "app7.edge.test".to_string(),
		prefix: "/api".to_string(),
		strip: true,
		provider: None,
	}];
	seven.access = Some(AccessRules {
		redirect_https: true,
		redirect_permanent: true,
		response_headers: [("X-Edge".to_string(), "a".to_string())].into(),
		..AccessRules::default()
	});
	let mut eight = custom(&["app8.edge.test"]);
	eight.access = Some(AccessRules {
		basic_auth: vec![format!("ann:{HUNTER2}")],
		..AccessRules::default()
	});
	let mut routes = vec![route("app-7", seven, ip), route("app-8", eight, ip)];
	if with_nine {
		let mut nine = custom(&["app9.edge.test"]);
		nine.access = Some(AccessRules {
			allow: vec!["203.0.113.0/24".to_string()],
			..AccessRules::default()
		});
		routes.push(route("app-9", nine, ip));
	}
	RemoteRoutes {
		ingress: a_ingress(),
		routes,
	}
}

async fn traefik_of(store: &Store) -> (String, String) {
	let info = store
		.podman()
		.inspect(TRAEFIK)
		.await
		.unwrap()
		.expect("Traefik exists");
	let hash = info
		.config
		.unwrap()
		.labels
		.unwrap()
		.remove(HASH_LABEL)
		.unwrap();
	(info.id.unwrap(), hash)
}

/// Errors Traefik logged, other than the ACME orders that cannot succeed here.
fn config_errors(logs: &str) -> Vec<&str> {
	logs.lines()
		.filter(|l| l.contains(" ERR ") || l.contains(" FTL "))
		.filter(|l| !l.contains("Unable to obtain ACME certificate"))
		.collect()
}

#[allow(clippy::too_many_lines, reason = "one scenario, read top to bottom")]
#[tokio::test]
#[ignore = "requires podman, two private stores and local test ports"]
async fn an_app_on_server_b_is_served_through_the_traefik_of_server_a() {
	#[allow(deprecated)]
	let _ = rustls::crypto::ring::default_provider().install_default();
	let ip = private_ip();
	let (store_a, store_b) = (Store::start("a"), Store::start("b"));
	for store in [&store_a, &store_b] {
		store.load(agent::ingress::TRAEFIK_IMAGE);
	}
	store_b.load(WHOAMI);
	let data_a = store_a.dir.join("agent");
	let mut agent_a = Agent::start(&data_a, &store_a.socket()).await;
	let agent_b = Agent::start(&store_b.dir.join("agent"), &store_b.socket()).await;

	agent_b
		.deploy(&app_on_b(
			"app-7",
			&["app7.edge.test", "*.wild7.edge.test"],
			ip,
		))
		.await;
	agent_b
		.deploy(&app_on_b("app-8", &["app8.edge.test"], ip))
		.await;
	agent_b
		.deploy(&app_on_b("app-9", &["app9.edge.test"], ip))
		.await;

	let (status, body) = agent_a.post("/v1/ingress/ensure", &a_ingress()).await;
	assert_eq!(status, 204, "{body}");
	let (plain_id, plain_hash) = traefik_of(&store_a).await;

	let refused = |what: &str, body: String, (status, message): (u16, String)| {
		assert_eq!(status, 400, "{what}: {message}");
		assert!(message.contains(&body), "{what}: {message}");
	};
	let mut with_http = table(ip, true);
	with_http.routes[0].routing.http_hosts = vec!["app7.edge.test".to_string()];
	refused(
		"http hosts",
		"http_hosts".to_string(),
		agent_a.put("/v1/ingress/remote-routes", &with_http).await,
	);
	let mut podgate = table(ip, true);
	podgate.ingress.proxy = Proxy::Podgate;
	refused(
		"podgate",
		"remote routes need Traefik".to_string(),
		agent_a.put("/v1/ingress/remote-routes", &podgate).await,
	);
	assert_eq!(
		traefik_of(&store_a).await.0,
		plain_id,
		"a refused table leaves Traefik alone"
	);
	assert!(
		!agent::remote_routes::present(&data_a).await.unwrap(),
		"and writes nothing"
	);

	let (status, body) = agent_a
		.put("/v1/ingress/remote-routes", &table(ip, true))
		.await;
	assert_eq!(status, 204, "{body}");
	let (file_id, file_hash) = traefik_of(&store_a).await;
	assert_ne!(file_id, plain_id, "the first push replaces Traefik once");
	assert_ne!(file_hash, plain_hash);
	let cmd = store_a
		.podman()
		.inspect(TRAEFIK)
		.await
		.unwrap()
		.unwrap()
		.config
		.unwrap()
		.cmd
		.unwrap();
	assert!(cmd.contains(&"--providers.file.directory=/dynamic".to_string()));
	let (_, b_hash) = traefik_of(&store_b).await;
	let b_traefik = store_b.podman().inspect(TRAEFIK).await.unwrap().unwrap();
	let bindings = b_traefik.host_config.unwrap().port_bindings.unwrap();
	let private = bindings[&format!("{B_PRIVATE}/tcp")].as_ref().unwrap();
	assert_eq!(
		private.len(),
		1,
		"the private entrypoint is published once: {private:?}"
	);
	assert_eq!(private[0].host_ip.as_deref(), Some(ip.to_string().as_str()));
	assert!(!b_hash.is_empty());

	let client = edge_client();
	let up = |host: &'static str, path: &'static str| {
		let client = client.clone();
		async move {
			eventually(host, Duration::from_secs(40), || async {
				https(&client, host, path)
					.await
					.filter(|r| r.status == 200 || r.status == 401 || r.status == 403)
			})
			.await
		}
	};

	// (a) the app answers through A
	let seven = up("app7.edge.test", "/").await;
	assert_eq!(seven.status, 200, "{}", seven.body);
	assert!(
		seven.body.contains("Host: app7.edge.test"),
		"{}",
		seven.body
	);
	assert_eq!(
		seven.header("x-edge"),
		"a",
		"the response header of the rules"
	);
	let wild = up("sub.wild7.edge.test", "/").await;
	assert_eq!(wild.status, 200, "served by the wildcard router of B");
	assert!(wild.body.contains("Host: sub.wild7.edge.test"));

	// (f) a path router strips its prefix, HTTP is redirected, a password and an address list hold
	let api = https(&client, "app7.edge.test", "/api/deep/x?y=1")
		.await
		.unwrap();
	assert_eq!(api.status, 200);
	assert!(api.body.contains("GET /deep/x?y=1 "), "{}", api.body);
	assert_eq!(api.header("x-edge"), "a");
	let moved = http_on(([127, 0, 0, 1], A_WEB).into(), "app7.edge.test", "/x?y=1")
		.await
		.unwrap();
	assert_eq!(moved.status, 301);
	assert_eq!(
		moved.header("location"),
		format!("https://app7.edge.test:{A_TLS}/x?y=1")
	);
	let eight = up("app8.edge.test", "/").await;
	assert_eq!(eight.status, 401, "{}", eight.body);
	let signed_in = client
		.get(format!("https://app8.edge.test:{A_TLS}/"))
		.basic_auth("ann", Some("hunter2"))
		.send()
		.await
		.unwrap();
	assert_eq!(signed_in.status().as_u16(), 200);
	let wrong = client
		.get(format!("https://app8.edge.test:{A_TLS}/"))
		.basic_auth("ann", Some("nope"))
		.send()
		.await
		.unwrap();
	assert_eq!(wrong.status().as_u16(), 401);
	let nine = up("app9.edge.test", "/").await;
	assert_eq!(nine.status, 403, "{}", nine.body);

	// (b) B answers nothing public for those hosts, and its private port is on one address
	let b_public = http_on(([127, 0, 0, 1], B_WEB).into(), "app7.edge.test", "/")
		.await
		.unwrap();
	assert_eq!(b_public.status, 404, "no router for the host on B's :80");
	assert_eq!(
		http_on((ip, B_WEB).into(), "app7.edge.test", "/")
			.await
			.unwrap()
			.status,
		404
	);
	let loopback = tokio::net::TcpStream::connect((IpAddr::from([127, 0, 0, 1]), B_PRIVATE)).await;
	assert_eq!(
		loopback.unwrap_err().kind(),
		std::io::ErrorKind::ConnectionRefused,
		"the private port is not on loopback"
	);
	let direct = http_on((ip, B_PRIVATE).into(), "app7.edge.test", "/health")
		.await
		.expect("the private port answers on its address");
	assert_eq!(direct.status, 200);
	assert_eq!(
		http_on((ip, B_PRIVATE).into(), "unknown.edge.test", "/health")
			.await
			.unwrap()
			.status,
		404
	);

	// (h) B's private entrypoint trusts what the edge forwards. A rootless store's port forward
	// hides the real source: A's Traefik sees its own bridge as the client. So "the client" is
	// the address A's Traefik reports, read off an app served by A itself, and the app behind B
	// must see exactly that, over `https`, once.
	store_a.load(WHOAMI);
	agent_a.deploy(&local_app_on_a(ip)).await;
	let on_a = up("local.edge.test", "/").await;
	let [client_seen_by_a] = echoed(&on_a, "X-Forwarded-For")[..] else {
		panic!("one client address: {}", on_a.body);
	};
	assert_eq!(
		echoed(&on_a, "X-Forwarded-Proto"),
		["https"],
		"{}",
		on_a.body
	);
	for host in ["app7.edge.test", "sub.wild7.edge.test"] {
		let reply = https(&client, host, "/").await.unwrap();
		assert_eq!(reply.status, 200, "{host}: {}", reply.body);
		assert_eq!(
			echoed(&reply, "X-Forwarded-Proto"),
			["https"],
			"{host}: {}",
			reply.body
		);
		assert_eq!(
			echoed(&reply, "X-Forwarded-For"),
			[client_seen_by_a],
			"{host}: the client A saw, with no edge hop appended: {}",
			reply.body
		);
	}

	// a route left out of the table is removed, with no new Traefik
	let (status, body) = agent_a
		.put("/v1/ingress/remote-routes", &table(ip, false))
		.await;
	assert_eq!(status, 204, "{body}");
	assert_eq!(
		traefik_of(&store_a).await.0,
		file_id,
		"a changed table is read by the running Traefik"
	);
	eventually("app-9 is gone", Duration::from_secs(15), || async {
		(https(&client, "app9.edge.test", "/").await?.status == 404).then_some(())
	})
	.await;
	assert_eq!(
		https(&client, "app7.edge.test", "/").await.unwrap().status,
		200
	);

	// (c) B's container stops: A answers 503 within a health-check interval, (d) and back
	let stop = agent_b
		.post("/v1/containers/podkit-app-7-1/stop", &())
		.await;
	assert_eq!(stop.0, 204, "{}", stop.1);
	let stopped = Instant::now();
	eventually("A answers 503", Duration::from_secs(30), || async {
		(https(&client, "app7.edge.test", "/").await?.status == 503).then_some(())
	})
	.await;
	let took = stopped.elapsed();
	assert!(
		took < HEALTH_INTERVAL + Duration::from_secs(3) + Duration::from_secs(4),
		"503 after {took:?}"
	);
	assert_eq!(
		https(&client, "app8.edge.test", "/").await.unwrap().status,
		401,
		"the other apps are untouched"
	);
	let start = agent_b
		.post("/v1/containers/podkit-app-7-1/start", &())
		.await;
	assert_eq!(start.0, 204, "{}", start.1);
	let started = Instant::now();
	eventually("A serves it again", Duration::from_secs(30), || async {
		(https(&client, "app7.edge.test", "/").await?.status == 200).then_some(())
	})
	.await;
	assert!(
		started.elapsed() < HEALTH_INTERVAL + Duration::from_secs(3) + Duration::from_secs(4),
		"back after {:?}",
		started.elapsed()
	);

	// (e) A's agent restarts and the same table is pushed again
	agent_a.restart().await;
	let (status, body) = agent_a
		.put("/v1/ingress/remote-routes", &table(ip, false))
		.await;
	assert_eq!(status, 204, "{body}");
	assert_eq!(
		traefik_of(&store_a).await,
		(file_id.clone(), file_hash.clone()),
		"an identical push does not restart Traefik"
	);
	assert_eq!(
		https(&client, "app7.edge.test", "/").await.unwrap().status,
		200
	);
	// and a Traefik that was lost meanwhile comes back with the same configuration and routes
	agent_a.child.kill().await.unwrap();
	let removed = store_a.cli(&["rm", "-f", "-t", "0", TRAEFIK]);
	assert!(removed.status.success());
	agent_a.restart().await;
	let (status, body) = agent_a
		.put("/v1/ingress/remote-routes", &table(ip, false))
		.await;
	assert_eq!(status, 204, "{body}");
	let (new_id, new_hash) = traefik_of(&store_a).await;
	assert_ne!(new_id, file_id, "a new container");
	assert_eq!(new_hash, file_hash, "from the same configuration");
	eventually(
		"A serves it after the loss",
		Duration::from_secs(40),
		|| async { (https(&client, "app7.edge.test", "/").await?.status == 200).then_some(()) },
	)
	.await;
	let (status, body) = agent_a
		.put("/v1/ingress/remote-routes", &table(ip, false))
		.await;
	assert_eq!(status, 204, "{body}");
	assert_eq!(traefik_of(&store_a).await.0, new_id);

	// an empty table is valid and serves nothing
	let (status, body) = agent_a
		.put(
			"/v1/ingress/remote-routes",
			&RemoteRoutes {
				ingress: a_ingress(),
				routes: Vec::new(),
			},
		)
		.await;
	assert_eq!(status, 204, "{body}");
	assert_eq!(traefik_of(&store_a).await.0, new_id);
	eventually("every route is gone", Duration::from_secs(15), || async {
		let gone = https(&client, "app7.edge.test", "/").await?.status == 404
			&& https(&client, "app8.edge.test", "/").await?.status == 404;
		gone.then_some(())
	})
	.await;
	// a deploy on A in the meantime would keep the same Traefik: its hash includes the file
	let (status, body) = agent_a.post("/v1/ingress/ensure", &a_ingress()).await;
	assert_eq!(status, 204, "{body}");
	assert_eq!(traefik_of(&store_a).await.0, new_id);

	// (g) Traefik logged no error but the ACME orders
	for (name, store) in [("A", &store_a), ("B", &store_b)] {
		let logs = store.logs(TRAEFIK);
		let errors = config_errors(&logs);
		assert!(
			errors.is_empty(),
			"Traefik of {name} logged:\n{}",
			errors.join("\n")
		);
	}
}

/// app-7 on B: with no private entrypoint it is served on B's HTTP port; with one, to the proxies
/// of other servers, for `app7.edge.test`. A new `instance_id` is a new container.
fn b_app(
	instance_id: i64,
	private_port: Option<u16>,
	strategy: Strategy,
	ip: IpAddr,
) -> DeploySpec {
	let mut spec = app_on_b("app-7", &["app7.edge.test"], ip);
	spec.instance_id = instance_id;
	spec.strategy = strategy;
	spec.ingress.private = private_port.map(|port| PrivateEntry {
		host_ip: ip.to_string(),
		port,
	});
	if private_port.is_none() {
		let routing = spec.routing.as_mut().unwrap();
		routing.edge_hosts = vec![];
		routing.http_hosts = vec!["app7.edge.test".to_string()];
	}
	spec
}

/// Turning an edge on redeploys the app with a private entrypoint, which replaces B's Traefik,
/// and the container of the new revision starts right after it. Traefik's Docker provider lists
/// the containers, inspects each one, and only then opens its event stream, so a container that
/// is created after the list and starts before the stream opens is never routed (404 until some
/// other container starts or dies). The deploy waits for the new Traefik to route the new
/// container, so the first request after it returns is served.
///
/// To land in that window every time, not now and then: many containers on the server make
/// the inspecting last for seconds, and a previous container that ignores SIGTERM (`sleep` as
/// PID 1 does under `trap`) is retired for a second before the new one is created.
#[tokio::test]
#[ignore = "requires podman and local test ports"]
async fn the_app_is_routed_when_a_deploy_that_replaces_traefik_returns() {
	#[allow(deprecated)]
	let _ = rustls::crypto::ring::default_provider().install_default();
	let ip = private_ip();
	let store = Store::start("race");
	store.load(agent::ingress::TRAEFIK_IMAGE);
	store.load(WHOAMI);
	let agent = Agent::start(&store.dir.join("agent"), &store.socket()).await;

	// The app is serving, without an edge: the first deploy of the sequence.
	agent.deploy(&b_app(1, None, Strategy::Recreate, ip)).await;
	let served = http_on(([127, 0, 0, 1], B_WEB).into(), "app7.edge.test", "/")
		.await
		.unwrap();
	assert_eq!(served.status, 200, "{}", served.body);
	for n in 0..DECOYS {
		let name = format!("decoy-{n}");
		let out = store.cli(&["create", "--name", name.as_str(), WHOAMI]);
		assert!(out.status.success(), "{out:?}");
	}

	let mut port = B_PRIVATE;
	for round in 2..=6 {
		let slow = format!("podkit-app-7-slow-{round}");
		let out = store.cli(&[
			"run",
			"-d",
			"--name",
			slow.as_str(),
			"--label",
			"podkit.service=app-7",
			"--stop-timeout",
			"1",
			agent::ingress::TRAEFIK_IMAGE,
			"sh",
			"-c",
			"trap '' TERM; while true; do sleep 1; done",
		]);
		assert!(out.status.success(), "{out:?}");
		let before = traefik_of(&store).await.0;
		agent
			.deploy(&b_app(round, Some(port), Strategy::Recreate, ip))
			.await;
		assert_ne!(
			traefik_of(&store).await.0,
			before,
			"round {round} replaces Traefik"
		);
		let first = http_on((ip, port).into(), "app7.edge.test", "/")
			.await
			.expect("the private port answers");
		assert_eq!(first.status, 200, "round {round}: {}", first.body);
		port = if port == B_PRIVATE {
			B_PRIVATE + 1
		} else {
			B_PRIVATE
		};
	}
}
