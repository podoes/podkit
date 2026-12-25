//! Allowlist sandboxes and their proxy against a real rootless Podman.
//!
//! The test runs its own Podman (`--root`, `--runroot`, `--tmpdir`, its own API socket, so its
//! own network namespace) and touches nothing else on the machine. It needs `podman` with netavark,
//! aardvark-dns and pasta, `nft` (`PODKIT_NFT`), and the network for three small images.
//!
//! The upstreams are local servers that show what they received. They sit on a network whose
//! addresses count as public (`11.123.45.0/24`), which the proxy is also attached to.
//!
//! Run with `cargo test -p agent --test sandbox_proxy -- --ignored --nocapture`.

use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use agent::egress::{self, Tools};
use agent::podman::Podman;
use agent::sandbox;
use agent::sandbox_proxy::certs::Authority;
use proto::sandbox::{
	SandboxExec, SandboxExecResult, SandboxInjection, SandboxNetwork, SandboxProxy, SandboxSpec,
};
use time::OffsetDateTime;

const SERVER_IMAGE: &str = "docker.io/library/python:3.13-slim";
const SANDBOX_IMAGE: &str = "docker.io/curlimages/curl:8.11.1";
const SECRET: &str = "sk-live-7f3b9c1d5e2a4f60";
const PLACEHOLDER: &str = "podkit-secret-0123456789abcdef";

/// Answers with the request it received as JSON, and prints it too. `/redirect?to=` sends the
/// caller on.
const SERVER: &str = r#"
import http.server, json, ssl, sys, urllib.parse
class Echo(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def do_GET(self):
        url = urllib.parse.urlparse(self.path)
        seen = {"host": self.headers.get("host"), "path": self.path,
                "authorization": self.headers.get("authorization")}
        print(json.dumps(seen), flush=True)
        if url.path == "/redirect":
            self.send_response(302)
            self.send_header("location", urllib.parse.parse_qs(url.query)["to"][0])
            self.send_header("content-length", "0")
            self.end_headers()
            return
        body = json.dumps(seen).encode()
        self.send_response(200)
        self.send_header("x-echo", str(seen["authorization"]))
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def log_message(self, *args):
        pass
server = http.server.ThreadingHTTPServer(("0.0.0.0", 443), Echo)
context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
context.load_cert_chain("/tls/cert.pem", "/tls/key.pem")
server.socket = context.wrap_socket(server.socket, server_side=True)
server.serve_forever()
"#;

struct Private {
	dir: PathBuf,
	service: Child,
}

impl Private {
	fn args(dir: &std::path::Path) -> Vec<String> {
		let mut args = vec!["podman".to_owned()];
		for (flag, name) in [
			("--root", "root"),
			("--runroot", "run"),
			("--tmpdir", "tmp"),
		] {
			args.push(flag.to_owned());
			args.push(dir.join(name).display().to_string());
		}
		args
	}

	fn command(dir: &std::path::Path) -> Command {
		let args = Self::args(dir);
		let mut command = Command::new(&args[0]);
		command.args(&args[1..]);
		command
	}

	fn must(&self, args: &[&str]) -> String {
		let out = Self::command(&self.dir).args(args).output().unwrap();
		assert!(
			out.status.success(),
			"podman {args:?}: {}",
			String::from_utf8_lossy(&out.stderr)
		);
		String::from_utf8_lossy(&out.stdout).trim().to_owned()
	}

	fn start() -> Self {
		// Short: Podman puts sockets under it.
		let dir = std::env::temp_dir().join(format!("pksp{}", std::process::id()));
		for name in ["run", "tmp"] {
			std::fs::create_dir_all(dir.join(name)).unwrap();
		}
		// The egress limits run `podman unshare` on the same storage.
		let wrapper = dir.join("podman.sh");
		let args = Self::args(&dir).join(" ");
		std::fs::write(&wrapper, format!("#!/bin/sh\nexec {args} \"$@\"\n")).unwrap();
		std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
		let service = Self::command(&dir)
			.args(["system", "service", "--time=0"])
			.arg(format!("unix://{}", dir.join("api.sock").display()))
			.stdout(Stdio::null())
			.stderr(std::fs::File::create(dir.join("service.log")).unwrap())
			.spawn()
			.unwrap();
		let began = Instant::now();
		while !dir.join("api.sock").exists() {
			assert!(began.elapsed() < Duration::from_secs(30), "no API socket");
			std::thread::sleep(Duration::from_millis(100));
		}
		Self { dir, service }
	}
}

impl Drop for Private {
	fn drop(&mut self) {
		// Only what is in this storage.
		let _ = Self::command(&self.dir).args(["rm", "-af"]).output();
		let _ = self.service.kill();
		let _ = self.service.wait();
		let _ = Self::command(&self.dir)
			.args(["unshare", "rm", "-rf"])
			.arg(&self.dir)
			.output();
		let _ = std::fs::remove_dir_all(&self.dir);
	}
}

/// An upstream called `name` on `network`, with a certificate of `ca`.
fn server(private: &Private, ca: &Authority, name: &str, network: &str) {
	let folder = private.dir.join(name);
	std::fs::create_dir_all(&folder).unwrap();
	let (cert, key) = ca.server(name).unwrap();
	let pem = |label: &str, der: &[u8]| {
		use base64::Engine as _;
		let text = base64::engine::general_purpose::STANDARD.encode(der);
		format!("-----BEGIN {label}-----\n{text}\n-----END {label}-----\n")
	};
	std::fs::write(folder.join("cert.pem"), pem("CERTIFICATE", &cert)).unwrap();
	std::fs::write(folder.join("key.pem"), pem("PRIVATE KEY", &key)).unwrap();
	std::fs::write(folder.join("server.py"), SERVER).unwrap();
	let mount = format!("{}:/tls:ro", folder.display());
	let container = name.replace('.', "-");
	let net = format!("{network}:alias={name}");
	private.must(&[
		"run",
		"-d",
		"--name",
		&container,
		"--network",
		&net,
		"-v",
		&mount,
		SERVER_IMAGE,
		"python3",
		"-u",
		"/tls/server.py",
	]);
}

async fn sh(podman: &Podman, name: &str, cmd: &str) -> SandboxExecResult {
	sandbox::exec(
		podman,
		name,
		&SandboxExec {
			cmd: cmd.to_owned(),
			cwd: None,
			env: Vec::new(),
			timeout_s: 60,
		},
	)
	.await
	.unwrap()
}

#[tokio::test]
#[ignore = "needs a rootless Podman, nft and the internet"]
#[allow(
	clippy::too_many_lines,
	reason = "one sandbox, checked from every side"
)]
async fn sandbox_live_allowlist_reaches_listed_hosts_through_the_proxy_only() {
	outbound::install_ring_provider();
	let private = Private::start();
	let data = private.dir.join("agent");
	std::fs::create_dir_all(&data).unwrap();
	let socket = format!("unix://{}", private.dir.join("api.sock").display());
	let podman = Podman::connect(&socket).unwrap();
	let mut tools = Tools::detect();
	tools.podman = vec![private.dir.join("podman.sh").display().to_string()];
	egress::install(&data, Some(true), tools).await;
	agent::sandbox_proxy::deploy::use_binary(env!("CARGO_BIN_EXE_podkit-agent").into());

	private.must(&["pull", "-q", SERVER_IMAGE]);
	private.must(&["network", "create", "--subnet", "11.123.45.0/24", "outside"]);
	private.must(&["network", "create", "--subnet", "10.99.99.0/24", "inside"]);
	let now = OffsetDateTime::now_utc();
	let upstream_ca = Authority::new(
		"upstream",
		now - time::Duration::hours(1),
		now + time::Duration::hours(1),
	)
	.unwrap();
	server(&private, &upstream_ca, "api.sbxtest.example", "outside");
	server(&private, &upstream_ca, "other.sbxtest.example", "outside");
	server(&private, &upstream_ca, "inner.sbxtest.example", "inside");

	let name = format!("podkit-sbx-{}", std::process::id());
	// The proxy trusts the upstreams' authority.
	let settings = data.join("sandbox-proxy").join(&name);
	std::fs::create_dir_all(data.join("sandbox-proxy")).unwrap();
	std::fs::write(
		data.join("sandbox-proxy").join("roots.pem"),
		&upstream_ca.pem,
	)
	.unwrap();
	let spec = SandboxSpec {
		owner: "live-test".to_owned(),
		builtin: false,
		name: name.clone(),
		image: SANDBOX_IMAGE.to_owned(),
		runtime: "crun".to_owned(),
		env: vec![("TOKEN".to_owned(), PLACEHOLDER.to_owned())],
		memory_bytes: 128 << 20,
		cpu_cores: 0.5,
		pids_limit: 64,
		lifetime_s: 900,
		network: SandboxNetwork::Allowlist,
		egress: None,
		workspace: None,
		proxy: Some(SandboxProxy {
			allow: vec![
				"api.sbxtest.example".to_owned(),
				"other.sbxtest.example".to_owned(),
				"inner.sbxtest.example".to_owned(),
			],
			refused: Vec::new(),
			inject: vec![SandboxInjection {
				masks: Vec::new(),
				host: "api.sbxtest.example".to_owned(),
				port: 443,
				header: "Authorization".to_owned(),
				placeholder: PLACEHOLDER.to_owned(),
				value: SECRET.to_owned(),
			}],
		}),
	};
	sandbox::create(&podman, &data, &spec).await.unwrap();
	let proxy = format!("{name}-proxy");
	private.must(&["network", "connect", "outside", &proxy]);
	private.must(&["network", "connect", "inside", &proxy]);
	tokio::time::sleep(Duration::from_secs(1)).await;

	// No way out but the proxy: no name server, no route, variables or not.
	let out = sh(
		&podman,
		&name,
		"unset HTTP_PROXY HTTPS_PROXY http_proxy https_proxy; \
		nslookup api.sbxtest.example >/dev/null 2>&1; echo dns $?; \
		curl -skm5 https://11.123.45.2/ >/dev/null; echo direct $?; \
		curl -sm5 https://1.1.1.1/ >/dev/null; echo internet $?; \
		ip route; ip -6 addr | grep -c inet6",
	)
	.await;
	let lines: Vec<&str> = out.stdout.lines().collect();
	assert!(
		lines[0].starts_with("dns ") && lines[0] != "dns 0",
		"{out:?}"
	);
	assert_eq!(lines[1], "direct 7", "{out:?}");
	assert_eq!(lines[2], "internet 7", "{out:?}");
	assert_eq!(lines.len(), 5, "only the sandbox's own subnet: {out:?}");
	assert!(!lines[3].starts_with("default"), "{out:?}");
	assert_eq!(lines[4], "0", "{out:?}");

	// The bound host gets the value, the sandbox never does.
	let out = sh(
		&podman,
		&name,
		"env | grep -c sk-live; curl -sS -D- -H \"Authorization: Bearer $TOKEN\" https://api.sbxtest.example/v1",
	)
	.await;
	assert!(out.stdout.starts_with("0\n"), "{out:?}");
	assert!(out.stdout.contains("HTTP/1.1 200 OK"), "{out:?}");
	assert!(
		out.stdout
			.contains(&format!("x-echo: Bearer {PLACEHOLDER}")),
		"{out:?}"
	);
	assert!(!out.stdout.contains("sk-live"), "{out:?}");
	let received = private.must(&["logs", "api-sbxtest-example"]);
	assert!(
		received.contains(&format!("\"authorization\": \"Bearer {SECRET}\"")),
		"{received}"
	);

	// Another host gets the placeholder, whether asked directly or sent there.
	let out = sh(
		&podman,
		&name,
		"curl -sSk -H \"Authorization: Bearer $TOKEN\" https://other.sbxtest.example/direct; echo; \
		curl -sSkL --location-trusted -H \"Authorization: Bearer $TOKEN\" 'https://api.sbxtest.example/redirect?to=https://other.sbxtest.example/sent'",
	)
	.await;
	assert!(!out.stdout.contains("sk-live"), "{out:?}");
	let received = private.must(&["logs", "other-sbxtest-example"]);
	assert!(!received.contains("sk-live"), "{received}");
	assert!(
		received.contains("/direct") && received.contains("/sent"),
		"{received}"
	);
	assert!(received.contains(PLACEHOLDER), "{received}");

	// The proxy ends TLS for the bound host only: the other's certificate is its own.
	let out = sh(
		&podman,
		&name,
		"curl -svk https://other.sbxtest.example/ -o /dev/null 2>&1 | grep -i 'issuer:'; \
		curl -sv https://api.sbxtest.example/ -o /dev/null 2>&1 | grep -i 'issuer:'",
	)
	.await;
	let issuers: Vec<&str> = out.stdout.lines().collect();
	assert!(issuers[0].contains("CA upstream"), "{out:?}");
	assert!(issuers[1].contains(&format!("CA {name}")), "{out:?}");

	// Not listed, private, and a hello for another name.
	let out = sh(
		&podman,
		&name,
		"curl -sm10 https://example.org/ >/dev/null; echo unlisted $?; \
		curl -skm10 https://inner.sbxtest.example/ >/dev/null; echo private $?; \
		curl -skm10 --resolve x:443:127.0.0.1 --connect-to api.sbxtest.example:443:other.sbxtest.example:443 https://api.sbxtest.example/ >/dev/null; echo fronted $?; \
		curl -so /dev/null -w '%{http_code}\\n' http://169.254.169.254/latest",
	)
	.await;
	assert_eq!(
		out.stdout, "unlisted 56\nprivate 56\nfronted 35\n403\n",
		"{out:?}"
	);
	assert!(
		!private
			.must(&["logs", "inner-sbxtest-example"])
			.contains("GET")
	);

	// The refusals are counted, and the list is edited without a restart.
	tokio::time::sleep(Duration::from_secs(3)).await;
	let blocks = sandbox::blocks(&podman, &name).await.unwrap();
	assert!(blocks.blocked >= 4, "{blocks:?}");
	assert!(
		blocks.recent.iter().any(|b| b.host == "example.org"
			&& b.port == 443
			&& b.reason == "not on the allow list"),
		"{blocks:?}"
	);
	sandbox::set_allow(&data, &name, &["other.sbxtest.example".to_owned()])
		.await
		.unwrap();
	tokio::time::sleep(Duration::from_secs(2)).await;
	let out = sh(
		&podman,
		&name,
		"curl -skm10 https://api.sbxtest.example/ >/dev/null; echo api $?; \
		curl -skm10 https://other.sbxtest.example/ >/dev/null; echo other $?",
	)
	.await;
	assert_eq!(out.stdout, "api 56\nother 0\n", "{out:?}");

	// A streamed command: its output as it comes, and killed when the reader leaves.
	let (sink, mut output) = tokio::sync::mpsc::channel(4);
	let request = SandboxExec {
		cmd: "echo out; echo err >&2; sleep 60".to_owned(),
		cwd: None,
		env: Vec::new(),
		timeout_s: 30,
	};
	let started = Instant::now();
	let running = sandbox::exec_stream(&podman, &name, &request, &sink);
	let reader = async move {
		let mut seen = [Vec::new(), Vec::new()];
		while seen.iter().any(Vec::is_empty) {
			let chunk = output.recv().await.expect("output before the end");
			seen[usize::from(chunk.stderr)].extend(chunk.bytes);
		}
		seen
	};
	let (result, seen) = tokio::join!(running, reader);
	assert_eq!(seen, [b"out\n".to_vec(), b"err\n".to_vec()]);
	assert_eq!(result.unwrap().exit_code, 137);
	assert!(started.elapsed() < Duration::from_secs(20), "{started:?}");
	let out = sh(&podman, &name, "ps -o args | grep -c '[s]leep 60' || true").await;
	assert_eq!(out.stdout.trim(), "0", "{out:?}");

	// The value is in nothing Podman or the proxy shows.
	for shown in [
		private.must(&["inspect", &name]),
		private.must(&["inspect", &proxy]),
		private.must(&["logs", &proxy]),
	] {
		assert!(!shown.contains("sk-live"));
	}

	// Without its proxy nothing runs in it, but its files can still be fetched and written.
	private.must(&["stop", "-t0", &proxy]);
	sandbox::write_file(&podman, &name, "/tmp/kept", b"kept")
		.await
		.unwrap();
	assert_eq!(
		sandbox::read_file(&podman, &name, "/tmp/kept")
			.await
			.unwrap(),
		b"kept"
	);
	assert!(sandbox::exec(&podman, &name, &request).await.is_err());

	sandbox::delete(&podman, &data, &name).await.unwrap();
	assert!(!settings.exists());
	let left = private.must(&["ps", "-a", "--format", "{{.Names}}"]);
	assert!(!left.contains(&name), "{left}");
	let networks = private.must(&["network", "ls", "--format", "{{.Name}}"]);
	assert!(!networks.contains(&name), "{networks}");
}
