#![allow(dead_code)]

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
	#[allow(deprecated)]
	let _ = rustls::crypto::ring::default_provider().install_default();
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
			}],
			www: vec![],
			https_port: Some(secure_port),
			edge_hosts: Vec::new(),
			tunnel_hosts: Vec::new(),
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
