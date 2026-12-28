#![allow(dead_code)]

pub mod real_agent;

use std::path::{Path, PathBuf};

use agent::podman::Podman;
use futures_util::StreamExt;

/// Writes a tar holding just `Dockerfile` to `<dir>/context.tar`.
pub fn dockerfile_tar(dir: &Path, dockerfile: &[u8]) -> PathBuf {
	let out = dir.join("context.tar");
	let mut tar = tar::Builder::new(std::fs::File::create(&out).unwrap());
	let mut header = tar::Header::new_gnu();
	header.set_path("Dockerfile").unwrap();
	header.set_size(dockerfile.len() as u64);
	header.set_mode(0o644);
	header.set_cksum();
	tar.append(&header, dockerfile).unwrap();
	tar.finish().unwrap();
	out
}

/// Tars the whole of `src` to `out`.
pub fn directory_tar(src: &Path, out: &Path) {
	let mut tar = tar::Builder::new(std::fs::File::create(out).unwrap());
	tar.append_dir_all(".", src).unwrap();
	tar.finish().unwrap();
}

/// Builds `tag` and drains the output, panicking on a build error.
pub async fn build(podman: &Podman, tag: &str, dockerfile: &str, context_tar: &Path) {
	let output = podman
		.build_image(
			tag,
			dockerfile,
			context_tar,
			&proto::BuildOptions::default(),
		)
		.await
		.expect("open build context");
	let mut output = std::pin::pin!(output);
	while let Some(chunk) = output.next().await {
		chunk.expect("build output");
	}
}

/// Builds `tag`: a busybox that serves `marker` on port 8080.
pub async fn build_busybox_app(podman: &Podman, tag: &str, marker: &str) {
	build_busybox_app_at(podman, tag, marker, "").await;
}

/// Like [`build_busybox_app`], and `marker` is also the content of `<sub>/probe.txt`, where
/// `sub` is `""` or a path such as `/raw`.
pub async fn build_busybox_app_at(podman: &Podman, tag: &str, marker: &str, sub: &str) {
	let dir = tempfile::tempdir().unwrap();
	let dockerfile = format!(
		"FROM docker.io/library/busybox:1.36\n\
		RUN mkdir -p /www{sub} && echo {marker} > /www/index.html && echo {marker} > /www{sub}/probe.txt\n\
		CMD [\"httpd\", \"-f\", \"-p\", \"8080\", \"-h\", \"/www\"]\n"
	);
	let context = dockerfile_tar(dir.path(), dockerfile.as_bytes());
	build(podman, tag, "Dockerfile", &context).await;
}

/// Builds `tag`: a busybox that serves `marker` on port 8080 and, at `/cgi-bin/env`, the
/// environment of the request, where `HTTP_X_FOO` is the request header `X-Foo`.
pub async fn build_busybox_env_app(podman: &Podman, tag: &str, marker: &str) {
	let dir = tempfile::tempdir().unwrap();
	let dockerfile = format!(
		"FROM docker.io/library/busybox:1.36\n\
		RUN mkdir -p /www/cgi-bin && echo {marker} > /www/index.html \\\n\
		 && printf '#!/bin/sh\\necho \"Content-type: text/plain\"\\necho\\nenv\\n' > /www/cgi-bin/env \\\n\
		 && chmod +x /www/cgi-bin/env\n\
		CMD [\"httpd\", \"-f\", \"-p\", \"8080\", \"-h\", \"/www\"]\n"
	);
	let context = dockerfile_tar(dir.path(), dockerfile.as_bytes());
	build(podman, tag, "Dockerfile", &context).await;
}

/// Waits until Traefik accepts connections on `port`, then a moment more for its Docker provider
/// to be listening for containers: one started in between has been seen to go unrouted for good.
pub async fn wait_for_traefik(port: u16) {
	for _ in 0..150 {
		if tokio::net::TcpStream::connect(("127.0.0.1", port))
			.await
			.is_ok()
		{
			break;
		}
		tokio::time::sleep(std::time::Duration::from_millis(200)).await;
	}
	tokio::time::sleep(std::time::Duration::from_secs(3)).await;
}

pub const PEBBLE: &str = "podkit-test-pebble-dns";
pub const PEBBLE_IMAGE: &str = "ghcr.io/letsencrypt/pebble:latest";
pub const KNOT: &str = "podkit-test-knot";
pub const KNOT_IMAGE: &str = "docker.io/cznic/knot:latest";
/// base64 of "podkit-tsig-secret-for-the-test", the TSIG key `acme.` of the Knot zone.
pub const TSIG: &str = "cG9ka2l0LXRzaWctc2VjcmV0LWZvci10aGUtdGVzdA==";

/// Runs `podman <args>` and returns its stdout, panicking when it fails.
pub fn podman_cli(args: &[&str]) -> String {
	let out = std::process::Command::new("podman")
		.args(args)
		.output()
		.expect("run podman");
	assert!(
		out.status.success(),
		"podman {args:?}: {}",
		String::from_utf8_lossy(&out.stderr)
	);
	String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Everything a container wrote, stdout and stderr (Traefik and podgate log to stderr).
pub fn container_logs(name: &str) -> String {
	let out = std::process::Command::new("podman")
		.args(["logs", name])
		.output()
		.expect("run podman");
	format!(
		"{}{}",
		String::from_utf8_lossy(&out.stdout),
		String::from_utf8_lossy(&out.stderr)
	)
}

/// Starts pebble on `network` as `pebble`, validating DNS-01 against `dns_server`, and returns
/// the path of its root CA file under `dir`.
pub fn start_pebble(dir: &Path, network: &str, dns_server: &str) -> PathBuf {
	start_pebble_with(dir, network, dns_server, &[])
}

/// [`start_pebble`] with `env` (`KEY=value`) given to pebble. `PEBBLE_VA_ALWAYS_VALID=1` skips
/// the validation of every challenge, for a test of what is served and not of how a certificate
/// is proven.
pub fn start_pebble_with(dir: &Path, network: &str, dns_server: &str, env: &[&str]) -> PathBuf {
	podman_cli(&["pull", "-q", PEBBLE_IMAGE]);
	let ca = dir.join("pebble-ca.pem");
	let holder = podman_cli(&["create", PEBBLE_IMAGE]);
	podman_cli(&[
		"cp",
		&format!("{holder}:/test/certs/pebble.minica.pem"),
		ca.to_str().unwrap(),
	]);
	podman_cli(&["rm", &holder]);
	let mut args = vec![
		"run",
		"-d",
		"--name",
		PEBBLE,
		"--network",
		network,
		"--network-alias",
		"pebble",
		"-e",
		"PEBBLE_VA_NOSLEEP=1",
	];
	for e in env {
		args.extend(["-e", e]);
	}
	args.extend([PEBBLE_IMAGE, "-dnsserver", dns_server]);
	podman_cli(&args);
	ca
}

/// [`start_pebble`] validating HTTP-01 for real, on port 80 of the name it resolves through
/// `dns_server` (pebble asks for port 5002 by default, which no proxy listens on).
pub fn start_pebble_http01(dir: &Path, network: &str, dns_server: &str) -> PathBuf {
	podman_cli(&["pull", "-q", PEBBLE_IMAGE]);
	let ca = dir.join("pebble-ca.pem");
	let config = dir.join("pebble-http80.json");
	let holder = podman_cli(&["create", PEBBLE_IMAGE]);
	podman_cli(&[
		"cp",
		&format!("{holder}:/test/certs/pebble.minica.pem"),
		ca.to_str().unwrap(),
	]);
	podman_cli(&[
		"cp",
		&format!("{holder}:/test/config/pebble-config.json"),
		config.to_str().unwrap(),
	]);
	podman_cli(&["rm", &holder]);
	let text = std::fs::read_to_string(&config)
		.unwrap()
		.replace("\"httpPort\": 5002", "\"httpPort\": 80");
	assert!(text.contains("\"httpPort\": 80"), "pebble config: {text}");
	std::fs::write(&config, text).unwrap();
	podman_cli(&[
		"create",
		"--name",
		PEBBLE,
		"--network",
		network,
		"--network-alias",
		"pebble",
		"-e",
		"PEBBLE_VA_NOSLEEP=1",
		PEBBLE_IMAGE,
		"-config",
		"/test/config/pebble-http80.json",
		"-dnsserver",
		dns_server,
	]);
	podman_cli(&[
		"cp",
		config.to_str().unwrap(),
		&format!("{PEBBLE}:/test/config/pebble-http80.json"),
	]);
	podman_cli(&["start", PEBBLE]);
	ca
}

/// Starts a Knot name server on `network` as `knot` for the zone `wild.test`, which takes
/// dynamic updates signed with the TSIG key `acme.` (`hmac-sha256`, secret [`TSIG`]) and
/// nothing else.
pub fn start_knot(dir: &Path, network: &str) {
	start_knot_with(dir, &["--network", network, "--network-alias", "knot"]);
}

/// [`start_knot`] with its port 53 (TCP and UDP) published on `127.0.0.1:port`, for a test that
/// talks to it from the host.
pub fn start_knot_published(dir: &Path, port: u16) {
	let publish = format!("127.0.0.1:{port}:53");
	start_knot_with(
		dir,
		&[
			"-p",
			&format!("{publish}/tcp"),
			"-p",
			&format!("{publish}/udp"),
		],
	);
}

fn start_knot_with(dir: &Path, place: &[&str]) {
	podman_cli(&["pull", "-q", KNOT_IMAGE]);
	let conf = dir.join("knot.conf");
	std::fs::write(
		&conf,
		format!(
			"server:\n    listen: 0.0.0.0@53\n\
			key:\n  - id: acme.\n    algorithm: hmac-sha256\n    secret: {TSIG}\n\
			acl:\n  - id: acme_update\n    key: acme.\n    action: update\n\
			zone:\n  - domain: wild.test\n    storage: /storage\n    file: wild.test.zone\n    acl: acme_update\n"
		),
	)
	.unwrap();
	let zone = dir.join("wild.test.zone");
	std::fs::write(
		&zone,
		"$ORIGIN wild.test.\n$TTL 60\n\
		@ SOA ns.wild.test. admin.wild.test. 1 3600 600 86400 60\n\
		@ NS ns.wild.test.\nns A 127.0.0.1\n",
	)
	.unwrap();
	let mut create = vec!["create", "--name", KNOT];
	create.extend_from_slice(place);
	create.extend_from_slice(&[KNOT_IMAGE, "knotd", "-c", "/config/knot.conf"]);
	podman_cli(&create);
	podman_cli(&[
		"cp",
		conf.to_str().unwrap(),
		&format!("{KNOT}:/config/knot.conf"),
	]);
	podman_cli(&[
		"cp",
		zone.to_str().unwrap(),
		&format!("{KNOT}:/storage/wild.test.zone"),
	]);
	podman_cli(&["start", KNOT]);
}

pub const PASSWORD: &str = "hunter2-webhook-password";
pub const CHALLTESTSRV: &str = "podkit-test-challtestsrv";
const CHALLTESTSRV_IMAGE: &str = "ghcr.io/letsencrypt/pebble-challtestsrv:latest";
pub const HOOK: &str = "podkit-test-dnshook";

/// Starts challtestsrv on `network` as `challtestsrv`: a DNS server (port 8053) whose records a
/// management API (port 8055) sets, which is what pebble validates DNS-01 against.
pub fn start_challtestsrv(network: &str) {
	podman_cli(&["pull", "-q", CHALLTESTSRV_IMAGE]);
	podman_cli(&[
		"run",
		"-d",
		"--name",
		CHALLTESTSRV,
		"--network",
		network,
		"--network-alias",
		"challtestsrv",
		CHALLTESTSRV_IMAGE,
		"-http01",
		"",
		"-https01",
		"",
		"-tlsalpn01",
		"",
		"-doh",
		"",
		"-defaultIPv6",
		"",
	]);
}

/// How the webhook of [`build_hook`] checks who calls it.
#[derive(Clone, Copy)]
pub enum HookAuth {
	/// HTTP basic auth, user `podkit`, as lego's `httpreq` sends it.
	Basic,
	/// `Authorization: Bearer <PASSWORD>`, as podgate sends it.
	Bearer,
}

/// Builds the webhook of the DNS-01 tests, standing in for a DNS provider's API: busybox `httpd`
/// in front of a CGI script that publishes the record in challtestsrv and logs each call to
/// `/tmp/calls`. A call without the credential ([`PASSWORD`]) in the form `auth` says is refused
/// and logged as `denied`. Run `podkit-dns-hook:latest` as `dnshook` to use it.
pub async fn build_hook(podman: &Podman, dir: &Path, auth: HookAuth) {
	let check = match auth {
		HookAuth::Basic => String::new(),
		HookAuth::Bearer => format!(
			"if [ \"$HTTP_AUTHORIZATION\" != \"Bearer {PASSWORD}\" ]; then\n\
			echo denied >> /tmp/calls\n\
			printf 'Status: 401 Unauthorized\\r\\n\\r\\n'\n\
			exit 0\n\
			fi\n"
		),
	};
	let script = format!(
		"#!/bin/sh\n\
		{check}\
		action=\"${{SCRIPT_NAME##*/}}\"\n\
		body=$(head -c \"$CONTENT_LENGTH\")\n\
		fqdn=$(echo \"$body\" | sed 's/.*\"fqdn\":\"\\([^\"]*\\)\".*/\\1/')\n\
		value=$(echo \"$body\" | sed 's/.*\"value\":\"\\([^\"]*\\)\".*/\\1/')\n\
		echo \"$action $fqdn\" >> /tmp/calls\n\
		json='Content-Type: application/json'\n\
		if [ \"$action\" = present ]; then\n\
		wget -q -O- --header \"$json\" --post-data \"{{\\\"host\\\":\\\"$fqdn\\\",\\\"value\\\":\\\"$value\\\"}}\" http://challtestsrv:8055/set-txt\n\
		else\n\
		wget -q -O- --header \"$json\" --post-data \"{{\\\"host\\\":\\\"$fqdn\\\"}}\" http://challtestsrv:8055/clear-txt\n\
		fi\n\
		printf 'Content-Type: text/plain\\r\\n\\r\\nok\\n'\n"
	);
	let src = dir.join("hook");
	std::fs::create_dir_all(&src).unwrap();
	std::fs::write(src.join("present"), script).unwrap();
	let (conf, httpd) = match auth {
		HookAuth::Basic => (
			format!("/:podkit:{PASSWORD}\n"),
			"CMD [\"httpd\", \"-f\", \"-p\", \"80\", \"-h\", \"/www\", \"-c\", \"/etc/httpd.conf\"]\n",
		),
		HookAuth::Bearer => (
			String::new(),
			"CMD [\"httpd\", \"-f\", \"-p\", \"80\", \"-h\", \"/www\"]\n",
		),
	};
	std::fs::write(src.join("httpd.conf"), conf).unwrap();
	std::fs::write(
		src.join("Dockerfile"),
		format!(
			"FROM docker.io/library/busybox:1.36\n\
			RUN mkdir -p /www/cgi-bin\n\
			COPY present /www/cgi-bin/present\n\
			COPY httpd.conf /etc/httpd.conf\n\
			RUN chmod 755 /www/cgi-bin/present && cp /www/cgi-bin/present /www/cgi-bin/cleanup\n\
			{httpd}"
		),
	)
	.unwrap();
	let tar = dir.join("hook.tar");
	directory_tar(&src, &tar);
	build(podman, "podkit-dns-hook:latest", "Dockerfile", &tar).await;
}

/// Two applications each own one path of `shared.example.test` (and nothing else of it), both
/// with HTTP sent to HTTPS, so their redirect routers would be the same rule if they were not per
/// path. Deployed through the agent to the real `proxy` and a pebble that accepts every challenge: the proxy
/// must take both (podgate refuses two identical path-less redirect routers with `host_conflict`),
/// redirect `/a` and `/b` to HTTPS keeping path and query, and serve each path from its own
/// application.
#[allow(clippy::too_many_lines, reason = "one scenario, read top to bottom")]
pub async fn two_apps_share_a_host_by_path(proxy: proto::Proxy, plain_port: u16, secure_port: u16) {
	use std::sync::Arc;

	use agent::supervisor::Supervisor;
	use agent::{Ctx, routes};
	use proto::{AccessRules, DeploySpec, Event, PathRoute, Routing, Source, Strategy};

	const HOST: &str = "shared.example.test";
	let apps = ["podkit-app-81-1", "podkit-app-82-1"];
	let clean = || {
		for name in apps.into_iter().chain([
			PEBBLE,
			agent::ingress::TRAEFIK_CONTAINER_NAME,
			agent::podgate::PODGATE_CONTAINER_NAME,
			agent::podgate::PROVIDER_CONTAINER_NAME,
		]) {
			let _ = std::process::Command::new("podman")
				.args(["rm", "-f", "-t", "0", name])
				.output();
		}
	};
	outbound::install_ring_provider();
	let podman = Podman::connect(&agent::podman::local_socket_path()).expect("connect to podman");
	let data = tempfile::tempdir().unwrap();
	clean();
	podman
		.ensure_network(agent::ingress::NETWORK)
		.await
		.unwrap();
	let ca = start_pebble_with(
		data.path(),
		agent::ingress::NETWORK,
		"127.0.0.1:53",
		&["PEBBLE_VA_ALWAYS_VALID=1"],
	);
	build_busybox_app(&podman, "podkit-shared-a:latest", "app-a").await;
	build_busybox_app(&podman, "podkit-shared-b:latest", "app-b").await;

	let ingress = proto::Ingress {
		http_port: plain_port,
		https_port: secure_port,
		acme_email: Some("test@podkit.dev".to_string()),
		proxy,
		acme_directory: Some("https://pebble:14000/dir".to_string()),
		acme_ca_file: Some(ca.to_str().unwrap().to_string()),
		dns: Vec::new(),
		private: None,
	};
	let spec = |id: u8, image: &str, root: bool, prefix: &str| DeploySpec {
		service: format!("app-{id}"),
		instance_id: 1,
		source: Source::Image {
			reference: image.to_string(),
			pull: false,
			auth: None,
		},
		env: vec![],
		command: None,
		container_port: Some(8080),
		routing: Some(Routing {
			http_hosts: vec![],
			https_hosts: if root { vec![HOST.to_string()] } else { vec![] },
			dns_hosts: vec![],
			paths: vec![PathRoute {
				host: HOST.to_string(),
				prefix: prefix.to_string(),
				strip: true,
				provider: None,
				upstream_host: None,
			}],
			www: vec![],
			https_port: Some(secure_port),
			edge_hosts: Vec::new(),
			tunnel_hosts: Vec::new(),
			request_log: false,
			access: Some(AccessRules {
				redirect_https: true,
				redirect_permanent: true,
				..Default::default()
			}),
		}),
		network_aliases: vec![],
		volumes: vec![],
		published_ports: vec![],
		memory_bytes: None,
		cpu_cores: None,
		strategy: Strategy::Recreate,
		ingress: ingress.clone(),
		gpus: None,
		entrypoint: None,
		shm_bytes: None,
		stop_timeout_s: None,
		networks: Vec::new(),
		options: proto::ContainerOptions::default(),
		attach: Vec::new(),
		health: None,
		replicas: None,
		auto_update: false,
		sleep: None,
		canary: None,
		predeploy: None,
		ready: None,
		egress: None,
	};

	let supervisor = Supervisor::start(podman.clone(), data.path()).await;
	let ctx = Arc::new(Ctx {
		docker: podman.docker().clone(),
		data_dir: data.path().to_path_buf(),
		podman_socket: agent::podman::local_socket_path(),
		supervisor,
		http: reqwest::Client::new(),
	});
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let addr = listener.local_addr().unwrap();
	tokio::spawn(async move { axum::serve(listener, routes::router(ctx)).await });
	for spec in [
		spec(81, "podkit-shared-a:latest", false, "/a"),
		spec(82, "podkit-shared-b:latest", false, "/b"),
	] {
		let body = reqwest::Client::new()
			.post(format!("http://{addr}/v1/deploy"))
			.header("content-type", "application/json")
			.body(serde_json::to_vec(&spec).unwrap())
			.send()
			.await
			.expect("post /v1/deploy")
			.text()
			.await
			.unwrap();
		let last: Event = serde_json::from_str(body.lines().last().expect("an event")).unwrap();
		assert!(matches!(last, Event::Deployed { .. }), "{body}");
	}

	let at = |port: u16| std::net::SocketAddr::from(([127, 0, 0, 1], port));
	let plain = reqwest::Client::builder()
		.redirect(reqwest::redirect::Policy::none())
		.resolve(HOST, at(plain_port))
		.build()
		.unwrap();
	for path in ["/a", "/b", "/a/deep?x=1", "/b/deep?x=1"] {
		let mut seen = None;
		for _ in 0..60 {
			tokio::time::sleep(std::time::Duration::from_millis(500)).await;
			if let Ok(r) = plain
				.get(format!("http://{HOST}:{plain_port}{path}"))
				.send()
				.await
				&& r.status().as_u16() != 404
			{
				seen = Some(r);
				break;
			}
		}
		let seen = seen.unwrap_or_else(|| panic!("no redirect for {path}\n{}", proxy_logs()));
		assert_eq!(seen.status().as_u16(), 301, "{path}");
		assert_eq!(
			seen.headers()["location"],
			format!("https://{HOST}:{secure_port}{path}"),
			"{path}"
		);
	}

	let tls = reqwest::Client::builder()
		.danger_accept_invalid_certs(true)
		.resolve(HOST, at(secure_port))
		.build()
		.unwrap();
	for (path, marker) in [("/a", "app-a"), ("/b", "app-b")] {
		let mut body = String::new();
		for _ in 0..90 {
			tokio::time::sleep(std::time::Duration::from_secs(1)).await;
			if let Ok(r) = tls
				.get(format!("https://{HOST}:{secure_port}{path}"))
				.send()
				.await
				&& r.status().is_success()
			{
				body = r.text().await.unwrap();
				break;
			}
		}
		assert!(
			body.contains(marker),
			"https {path}: {body:?}\n{}",
			proxy_logs()
		);
	}
	let logs = proxy_logs();
	assert!(
		!logs.contains("host_conflict") && !logs.contains("quarantined"),
		"{logs}"
	);
	clean();
}

fn proxy_logs() -> String {
	[
		agent::ingress::TRAEFIK_CONTAINER_NAME,
		agent::podgate::PODGATE_CONTAINER_NAME,
		agent::podgate::PROVIDER_CONTAINER_NAME,
	]
	.into_iter()
	.map(container_logs)
	.collect()
}

/// Connections held open through the proxy per host, as in the measurements of #324.
pub const HELD: usize = 5;

/// What came back on a connection that was sent a request.
#[derive(Debug, PartialEq, Eq, Clone)]
pub enum Answer {
	/// The status line of a complete answer.
	Status(String),
	/// The peer closed the connection (FIN) before answering.
	Closed,
	/// The connection was reset, or could not be written to.
	Reset,
	/// Nothing for 5 s.
	Silent,
}

impl Answer {
	/// A status line is an answer, whatever the status: a 404 or 503 for a gone app is one.
	pub fn is_answer(&self) -> bool {
		matches!(self, Self::Status(line) if line.starts_with("HTTP/1.1 "))
	}
}

/// Sends one HTTP/1.1 request on `stream` and reads the whole answer (headers and a
/// `Content-Length` or chunked body), so the next request on the connection starts clean.
pub async fn probe(stream: &mut tokio::net::TcpStream, host: &str) -> Answer {
	use tokio::io::{AsyncReadExt, AsyncWriteExt};
	let request = format!("GET / HTTP/1.1\r\nHost: {host}\r\n\r\n");
	if stream.write_all(request.as_bytes()).await.is_err() {
		return Answer::Reset;
	}
	let read = async {
		let mut buf = Vec::new();
		let mut chunk = [0u8; 1024];
		let mut more = async |buf: &mut Vec<u8>| match stream.read(&mut chunk).await {
			Ok(0) => Err(Answer::Closed),
			Ok(n) => {
				buf.extend_from_slice(&chunk[..n]);
				Ok(())
			}
			Err(_) => Err(Answer::Reset),
		};
		let head_end = loop {
			if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
				break i + 4;
			}
			if let Err(gone) = more(&mut buf).await {
				return gone;
			}
		};
		let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
		let header = |name: &str| {
			head.lines().find_map(|l| {
				let (k, v) = l.split_once(':')?;
				k.trim()
					.eq_ignore_ascii_case(name)
					.then(|| v.trim().to_ascii_lowercase())
			})
		};
		if let Some(len) = header("content-length").and_then(|v| v.parse::<usize>().ok()) {
			while buf.len() < head_end + len {
				if more(&mut buf).await.is_err() {
					break;
				}
			}
		} else if header("transfer-encoding").is_some_and(|v| v.contains("chunked")) {
			while !buf.ends_with(b"0\r\n\r\n") {
				if more(&mut buf).await.is_err() {
					break;
				}
			}
		}
		Answer::Status(head.lines().next().unwrap_or_default().to_owned())
	};
	tokio::time::timeout(std::time::Duration::from_secs(5), read)
		.await
		.unwrap_or(Answer::Silent)
}

/// [`probe`]'s status line; `None` when there was no answer.
pub async fn status_line(stream: &mut tokio::net::TcpStream, host: &str) -> Option<String> {
	match probe(stream, host).await {
		Answer::Status(line) => Some(line),
		_ => None,
	}
}

/// [`HELD`] keep-alive connections to the proxy on `port`, each of which answered once for `host`.
pub async fn hold_open(port: u16, host: &str) -> Vec<tokio::net::TcpStream> {
	let mut streams = Vec::new();
	for _ in 0..HELD {
		let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
			.await
			.expect("connect to the proxy");
		let line = status_line(&mut s, host).await;
		assert_eq!(
			line.as_deref(),
			Some("HTTP/1.1 200 OK"),
			"a held connection to {host} answers before the test cuts anything"
		);
		streams.push(s);
	}
	streams
}

/// What each of `streams` gets for `host`.
pub async fn answers(streams: &mut [tokio::net::TcpStream], host: &str) -> Vec<Answer> {
	futures_util::future::join_all(streams.iter_mut().map(|s| probe(s, host))).await
}

/// How many of `streams` get no answer for `host` any more (closed, reset or silent for 5 s). A
/// 404 or 503 is an answer.
pub async fn unanswered(streams: &mut [tokio::net::TcpStream], host: &str) -> usize {
	answers(streams, host)
		.await
		.iter()
		.filter(|a| !a.is_answer())
		.count()
}

/// The first `200` for `host` on a fresh connection to `port`, polled every 100 ms for up to
/// `within`; the time it took, or `None`.
pub async fn first_200(
	port: u16,
	host: &str,
	within: std::time::Duration,
) -> Option<std::time::Duration> {
	let start = std::time::Instant::now();
	while start.elapsed() < within {
		if let Ok(mut s) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await
			&& status_line(&mut s, host).await.as_deref() == Some("HTTP/1.1 200 OK")
		{
			return Some(start.elapsed());
		}
		tokio::time::sleep(std::time::Duration::from_millis(100)).await;
	}
	None
}

/// The Podman socket the network tests talk to: `PODKIT_TEST_PODMAN_SOCKET` (the runner script
/// points it at a private store), else the user's own.
pub fn podman_socket() -> String {
	std::env::var("PODKIT_TEST_PODMAN_SOCKET")
		.unwrap_or_else(|_| agent::podman::local_socket_path())
}

/// The container name of the proxy `proxy` runs as.
fn proxy_container(proxy: proto::Proxy) -> &'static str {
	match proxy {
		proto::Proxy::Traefik => agent::ingress::TRAEFIK_CONTAINER_NAME,
		proto::Proxy::Podgate => agent::podgate::PODGATE_CONTAINER_NAME,
	}
}

/// Removes both proxies, the apps `apps` and the networks `networks`, in an order that lets
/// Podman remove the networks.
pub async fn clean_proxy_networks(podman: &Podman, apps: &[&str], networks: &[&str]) {
	for name in [
		agent::ingress::TRAEFIK_CONTAINER_NAME,
		agent::podgate::PODGATE_CONTAINER_NAME,
		agent::podgate::PROVIDER_CONTAINER_NAME,
		agent::ingress::REFRESH_CONTAINER_NAME,
	]
	.into_iter()
	.chain(apps.iter().copied())
	{
		podman.remove(name).await.unwrap();
	}
	for network in networks {
		let _ = podman.remove_network(network).await;
	}
}

/// How the connections that got no answer ended: `closed` (FIN), `reset` (RST), `silent` (5 s of
/// nothing) or `mixed`; `answered` when every one got a status line (a 404 or 503 counts).
pub fn gone_kind(answers: &[Answer]) -> &'static str {
	if answers.iter().all(Answer::is_answer) {
		return "answered";
	}
	let answers: Vec<&Answer> = answers.iter().filter(|a| !a.is_answer()).collect();
	let kind = |a: &&Answer| match a {
		Answer::Status(_) => "answered",
		Answer::Closed => "closed",
		Answer::Reset => "reset",
		Answer::Silent => "silent",
	};
	let first = kind(&answers[0]);
	if answers.iter().all(|a| kind(a) == first) {
		first
	} else {
		"mixed"
	}
}

pub fn cut_count(answers: &[Answer]) -> usize {
	answers.iter().filter(|a| !a.is_answer()).count()
}

/// What a run measured, printed as the one line the runner script collects.
pub struct NetworkRow {
	pub proxy: proto::Proxy,
	pub via: &'static str,
	pub podman: String,
	pub rootless: bool,
	pub last_app_delete: (usize, usize),
	pub gone_app: (usize, usize, &'static str),
	pub release: (usize, usize, &'static str),
	pub control: (usize, usize, &'static str),
	pub network_removed: bool,
	pub join_to_200_ms: u128,
}

impl NetworkRow {
	pub fn print(&self) {
		eprintln!(
			"LIVE-PROXY-NETWORKS proxy={} podman={} rootless={} last_app_delete={}/{} gone_app={}/{}:{} release={}/{}:{} control={}/{}:{} network_removed={} join_to_200_ms={} via={}",
			self.proxy.as_str(),
			self.podman,
			self.rootless,
			self.last_app_delete.0,
			self.last_app_delete.1,
			self.gone_app.0,
			self.gone_app.1,
			self.gone_app.2,
			self.release.0,
			self.release.1,
			self.release.2,
			self.control.0,
			self.control.1,
			self.control.2,
			self.network_removed,
			self.join_to_200_ms,
			self.via,
		);
	}
}

/// The same app on two environment networks `net_a` and `net_b` behind `proxy` on `port`
/// (and `port + 1`), the app on `net_a` is deleted while connections are open through the proxy,
/// then its network is removed (#326). Pass: deleting the last app of `net_a` cuts no open
/// connection to the other app (and Traefik still answers on a connection to the deleted one;
/// podgate closes those, which is recorded), the network goes away, the proxy keeps routing the app on `net_b`, and releasing
/// a network that still holds an app changes nothing. The reset of releasing `net_a`, and of a
/// plain disconnect (the control), is counted and printed, not asserted: the control tells
/// whether the others could have failed here at all.
#[allow(clippy::too_many_lines, reason = "one scenario, read top to bottom")]
pub async fn network_handling(proxy: proto::Proxy, port: u16, net_a: &str, net_b: &str) {
	use agent::podman::ContainerSpec;
	use agent::{ingress, podgate};

	const APP_A: &str = "podkit-netmatrix-a";
	const APP_B: &str = "podkit-netmatrix-b";
	const HOST_A: &str = "net-a.127-0-0-1.sslip.io";
	const HOST_B: &str = "net-b.127-0-0-1.sslip.io";
	let proxy_name = proxy_container(proxy);

	outbound::install_ring_provider();
	let socket = podman_socket();
	let podman = Podman::connect(&socket).expect("connect to podman.sock");
	let data = tempfile::tempdir().unwrap();
	clean_proxy_networks(&podman, &[APP_A, APP_B], &[net_a, net_b]).await;

	let config = proto::Ingress {
		http_port: port,
		https_port: port + 1,
		acme_email: None,
		proxy,
		acme_directory: None,
		acme_ca_file: None,
		dns: Vec::new(),
		private: None,
	};
	match proxy {
		proto::Proxy::Traefik => {
			Box::pin(ingress::ensure_traefik(
				&podman,
				&config,
				&socket,
				data.path(),
			))
			.await
			.expect("ensure_traefik");
		}
		proto::Proxy::Podgate => {
			Box::pin(podgate::ensure(&podman, &config, &socket, data.path()))
				.await
				.expect("ensure podgate");
		}
	}

	wait_for_traefik(port).await;
	build_busybox_app(&podman, "podkit-netmatrix:latest", "netmatrix").await;
	let start_app = |name: &'static str, service: &'static str, host: &'static str, net: String| {
		let podman = podman.clone();
		async move {
			let mut labels = routed_labels(service, &[host.to_string()], 8080);
			labels.push((ingress::NETWORK_LABEL.to_string(), net.clone()));
			podman.create_network(&net, false).await.unwrap();
			podman
				.create_container(ContainerSpec {
					name: name.to_string(),
					image: "podkit-netmatrix:latest".to_string(),
					network: net,
					labels,
					..Default::default()
				})
				.await
				.expect("create app container");
			podman.start(name).await.expect("start app container");
		}
	};
	start_app(APP_A, "netmatrix-a", HOST_A, net_a.to_string()).await;
	start_app(APP_B, "netmatrix-b", HOST_B, net_b.to_string()).await;
	ingress::sync_networks(&podman).await.expect("sync");
	// Traefik never hears of a join: the agent nudges it after one, and so does the test.
	ingress::refresh(&podman).await.expect("refresh");
	let joined = std::time::Instant::now();
	let waited = std::time::Duration::from_secs(60);
	first_200(port, HOST_A, waited)
		.await
		.expect("the proxy never routed to app A");
	let join_to_200 = joined.elapsed();
	first_200(port, HOST_B, waited)
		.await
		.expect("the proxy never routed to app B");

	let mut held_a = hold_open(port, HOST_A).await;
	let mut held_b = hold_open(port, HOST_B).await;

	podman.remove(APP_A).await.unwrap();
	ingress::sync_networks(&podman).await.expect("sync");
	let gone = answers(&mut held_a, HOST_A).await;
	let cut_a = cut_count(&gone);
	let cut_b = unanswered(&mut held_b, HOST_B).await;
	assert_eq!(
		cut_b, 0,
		"deleting the last app of {net_a} cut {cut_b} of {HELD} open connections to the other app"
	);
	if proxy == proto::Proxy::Traefik {
		assert_eq!(
			cut_a, 0,
			"Traefik answers on a connection to the app that is gone: {gone:?}"
		);
	}
	assert!(
		first_200(port, HOST_B, std::time::Duration::from_secs(10))
			.await
			.is_some(),
		"the app on {net_b} answers a fresh connection after the delete"
	);

	let mut held = hold_open(port, HOST_B).await;
	ingress::release_network(&podman, net_a)
		.await
		.expect("release");
	podman
		.remove_network(net_a)
		.await
		.expect("the network can be removed once the proxy let go of it");
	let released = answers(&mut held, HOST_B).await;
	let network_removed = podman.inspect_network(net_a).await.unwrap().is_none();
	assert!(network_removed, "{net_a} is gone");
	let on_b = podman.inspect_network(net_b).await.unwrap().expect("net_b");
	assert!(
		on_b.containers.iter().any(|c| c == proxy_name),
		"the proxy is still on {net_b}: {:?}",
		on_b.containers
	);
	let state = podman
		.inspect(proxy_name)
		.await
		.unwrap()
		.and_then(|i| i.state);
	assert_eq!(state.and_then(|s| s.running), Some(true), "the proxy runs");
	assert!(
		first_200(port, HOST_B, std::time::Duration::from_secs(10))
			.await
			.is_some(),
		"the app on {net_b} answers within 10 s of {net_a} being removed"
	);

	ingress::release_network(&podman, net_b)
		.await
		.expect("release of a network with an app on it");
	let on_b = podman.inspect_network(net_b).await.unwrap().expect("net_b");
	assert!(
		on_b.containers.iter().any(|c| c == proxy_name),
		"releasing a network that holds an app leaves the proxy on it: {:?}",
		on_b.containers
	);
	assert!(
		first_200(port, HOST_B, std::time::Duration::from_secs(10))
			.await
			.is_some(),
		"the app on {net_b} still answers after a release that must do nothing"
	);
	assert!(
		podman.remove_network(net_b).await.is_err(),
		"Podman refuses to remove a network that holds the app"
	);

	let mut held = hold_open(port, HOST_B).await;
	podman.disconnect_network(net_b, proxy_name).await.unwrap();
	let control = answers(&mut held, HOST_B).await;
	podman
		.connect_network(net_b, proxy_name, &[])
		.await
		.unwrap();

	let row = NetworkRow {
		proxy,
		via: "library",
		podman: podman.version().await.unwrap(),
		rootless: podman.rootless().await.unwrap(),
		last_app_delete: (cut_b, HELD),
		gone_app: (cut_a, HELD, gone_kind(&gone)),
		release: (cut_count(&released), HELD, gone_kind(&released)),
		control: (cut_count(&control), HELD, gone_kind(&control)),
		network_removed,
		join_to_200_ms: join_to_200.as_millis(),
	};
	row.print();
	clean_proxy_networks(&podman, &[APP_A, APP_B], &[net_a, net_b]).await;
}

/// The labels a routed application container carries: the proxy watches only podkit's.
pub fn routed_labels(service: &str, hosts: &[String], port: u16) -> Vec<(String, String)> {
	let mut labels = agent::ingress::routing_labels(service, hosts, port);
	labels.push(("podkit.service".to_string(), service.to_string()));
	labels
}
