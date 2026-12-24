//! An allowlist sandbox on a rootless server, with a credential it cannot read
//! (`docs/sandboxes.md`). The upstream runs on the rootful node, at an address the lab routes
//! there and the proxy counts as public; `nip.io` gives it two names.

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use super::common::{Deployed, create_app, local_server};
use super::containers::{exec, podman};
use crate::ctx::{Ctx, until};

const SERVER: &str = "server";
const UPSTREAM: &str = "rootful";
const ADDRESS: &str = "11.123.45.10";
const PORT: u16 = 8443;
const API: &str = "11.123.45.10.nip.io";
const OTHER: &str = "b.11.123.45.10.nip.io";
const PYTHON: &str = "docker.io/library/python:3.13-slim";
const CURL: &str = "docker.io/curlimages/curl:8.11.1";
const BAO: &str = "docker.io/openbao/openbao:2.4.1";
const ROOT: &str = "e2e-root-token";
const SECRET: &str = "e2e-injected-credential-5b7d21";
const FOLDER: &str = "/tmp/e2e-sandbox-upstream";
/// Where the agent looks for authorities of upstreams beside the public ones.
const ROOTS: &str = "/home/podkit/.podkit/sandbox-proxy";

/// An authority and a certificate for both names, made with the image's `openssl`.
const CERTS: &str = r#"set -e
cd /tls
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -days 2 -nodes -keyout ca.key -out ca.pem -subj /CN=e2e-upstream -addext basicConstraints=critical,CA:TRUE -addext keyUsage=critical,keyCertSign
openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -keyout key.pem -out csr -subj /CN=e2e
printf 'subjectAltName=DNS:API,DNS:OTHER\nbasicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=serverAuth\nauthorityKeyIdentifier=keyid\n' >ext
openssl x509 -req -in csr -CA ca.pem -CAkey ca.key -CAcreateserial -days 2 -extfile ext -out cert.pem
"#;

/// Prints the host and `Authorization` of every request and answers with them.
const ECHO: &str = r#"
import http.server, ssl
class Echo(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def do_GET(self):
        seen = "host=%s authorization=%s" % (self.headers.get("host"), self.headers.get("authorization"))
        print(seen, flush=True)
        body = seen.encode()
        self.send_response(200)
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def log_message(self, *args):
        pass
server = http.server.ThreadingHTTPServer(("0.0.0.0", 8443), Echo)
context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
context.load_cert_chain("/tls/cert.pem", "/tls/key.pem")
server.socket = context.wrap_socket(server.socket, server_side=True)
server.serve_forever()
"#;

/// Writes `text` to `path` on `node`; `text` holds no line `EOF`.
async fn put_file(ctx: &Ctx, node: &str, path: &str, text: &str) -> Result<()> {
	ctx.nodes
		.ssh(node, &format!("cat >{path} <<'EOF'\n{text}\nEOF"))
		.await
		.map(drop)
}

async fn start_upstream(ctx: &Ctx, echo: &str) -> Result<()> {
	ctx.nodes
		.ssh(UPSTREAM, &format!("mkdir -p {FOLDER}"))
		.await?;
	let certs = CERTS.replace("API", API).replace("OTHER", OTHER);
	put_file(ctx, UPSTREAM, &format!("{FOLDER}/certs.sh"), &certs).await?;
	put_file(ctx, UPSTREAM, &format!("{FOLDER}/echo.py"), ECHO).await?;
	podman(
		ctx,
		UPSTREAM,
		&format!("run --rm -v {FOLDER}:/tls {PYTHON} sh /tls/certs.sh"),
	)
	.await
	.context("make the upstream's certificates")?;
	podman(
		ctx,
		UPSTREAM,
		&format!(
			"run -d --name {echo} --network host -v {FOLDER}:/tls:ro {PYTHON} python3 -u /tls/echo.py"
		),
	)
	.await
	.context("start the upstream")?;
	ctx.nodes
		.ssh(
			UPSTREAM,
			&format!(
				"ip addr add {ADDRESS}/32 dev lo && iptables -I INPUT -p tcp --dport {PORT} -j ACCEPT"
			),
		)
		.await?;
	let via = ctx.nodes.ip(UPSTREAM)?;
	ctx.nodes
		.ssh(SERVER, &format!("ip route add {ADDRESS}/32 via {via}"))
		.await?;
	let authority = ctx
		.nodes
		.ssh(UPSTREAM, &format!("cat {FOLDER}/ca.pem"))
		.await?;
	ctx.nodes.ssh(SERVER, &format!("mkdir -p {ROOTS}")).await?;
	put_file(ctx, SERVER, &format!("{ROOTS}/roots.pem"), authority.trim()).await?;
	ctx.nodes
		.ssh(SERVER, &format!("chown -R podkit:users {ROOTS}"))
		.await
		.map(drop)
}

async fn stop_upstream(ctx: &Ctx, echo: &str) -> Result<()> {
	// Each step on its own: what was never made must not keep the rest.
	let container = podman(ctx, UPSTREAM, &format!("rm -f --ignore {echo}")).await;
	let upstream = ctx
		.nodes
		.ssh(
			UPSTREAM,
			&format!("ip addr del {ADDRESS}/32 dev lo; iptables -D INPUT -p tcp --dport {PORT} -j ACCEPT; rm -rf {FOLDER}; true"),
		)
		.await;
	let server = ctx
		.nodes
		.ssh(
			SERVER,
			&format!("ip route del {ADDRESS}/32; rm -f {ROOTS}/roots.pem; true"),
		)
		.await;
	container.and(upstream).and(server).map(drop)
}

async fn run(ctx: &Ctx, id: &str, cmd: &str) -> Result<String> {
	let out = ctx
		.post(
			&ctx.team_path(&format!("/sandboxes/{id}/exec")),
			&json!({ "cmd": cmd, "timeout": 120 }),
		)
		.await?;
	ensure!(out["exit_code"] == 0, "{cmd}: {out}");
	Ok(out["stdout"].as_str().unwrap_or_default().to_owned())
}

async fn check(ctx: &Ctx, id: &str, echo: &str) -> Result<()> {
	// No name server and no route: not with the proxy variables, not without.
	let got = run(
		ctx,
		id,
		&format!(
			"unset HTTP_PROXY HTTPS_PROXY http_proxy https_proxy; \
			nslookup {API} >/dev/null 2>&1 || echo no-dns; \
			curl -skm5 https://{ADDRESS}:{PORT}/ >/dev/null || echo no-direct"
		),
	)
	.await?;
	ensure!(got == "no-dns\nno-direct\n", "without the proxy: {got:?}");

	// The bound host gets the value; the sandbox reads and is told only the placeholder.
	let got = run(
		ctx,
		id,
		&format!(
			"echo \"held=$TOKEN\"; curl -sS -H \"Authorization: Bearer $TOKEN\" https://{API}:{PORT}/"
		),
	)
	.await?;
	ensure!(
		got.starts_with("held=podkit-secret-") && !got.contains(SECRET),
		"the sandbox saw the credential: {got:?}"
	);
	let got = run(
		ctx,
		id,
		&format!("curl -sSk -H \"Authorization: Bearer $TOKEN\" https://{OTHER}:{PORT}/"),
	)
	.await?;
	ensure!(
		got.contains("authorization=Bearer podkit-secret-"),
		"another host was given something else: {got:?}"
	);
	let received = podman(ctx, UPSTREAM, &format!("logs {echo}")).await?;
	ensure!(
		received.contains(&format!("host={API}:{PORT} authorization=Bearer {SECRET}")),
		"the bound host did not get the credential: {received:?}"
	);
	ensure!(
		!received
			.lines()
			.any(|l| l.contains(OTHER) && l.contains(SECRET)),
		"another host got the credential"
	);

	// Listed but private, and not listed.
	let private = ctx.nodes.ip("forgejo")?;
	let got = run(
		ctx,
		id,
		&format!(
			"curl -skm20 https://{private}.nip.io:3000/ >/dev/null || echo private-refused; \
			curl -sm20 https://example.org/ >/dev/null || echo unlisted-refused"
		),
	)
	.await?;
	ensure!(
		got == "private-refused\nunlisted-refused\n",
		"the proxy let through: {got:?}"
	);
	until("the refusals are counted", 30, || async {
		let seen = ctx
			.get(&ctx.team_path(&format!("/sandboxes/{id}/network")))
			.await?;
		Ok((seen["blocked"].as_u64() >= Some(2)).then_some(()))
	})
	.await
}

async fn prove(ctx: &Ctx, app: &Deployed, bao: &str, echo: &str) -> Result<()> {
	let server = local_server(ctx, 180).await?["id"].clone();
	let project: i64 = app.project.parse().context("the project id")?;
	let environment = ctx
		.get(&ctx.team_path(&format!("/projects/{project}/environments")))
		.await?[0]["id"]
		.clone();
	until("OpenBao takes the secret", 120, || async {
		let put = exec(
			ctx,
			SERVER,
			bao,
			&format!(
				"BAO_ADDR=http://127.0.0.1:8200 BAO_TOKEN={ROOT} bao kv put secret/e2e key={SECRET}"
			),
		)
		.await;
		Ok(put.ok().map(drop))
	})
	.await?;
	let provider = ctx
		.post(
			&ctx.team_path("/secret-providers"),
			&json!({
				"name": bao, "kind": "openbao", "credential": ROOT,
				"url": format!("http://{}:8200", ctx.nodes.ip(SERVER)?),
				"assignments": [{"project_id": project}],
			}),
		)
		.await?;
	let private = format!("{}.nip.io:3000", ctx.nodes.ip("forgejo")?);
	let made: Result<Value> = ctx
		.post(
			&ctx.team_path("/sandboxes"),
			&json!({
				"image": CURL, "server_id": server, "network": "allowlist",
				"allow": [format!("{API}:{PORT}"), format!("{OTHER}:{PORT}"), private],
				"name": format!("e2e-{}-allow", ctx.run_id), "lifetime_s": 900,
				"env": [{ "key": "TOKEN", "value": format!("${{{{secret.{bao}.e2e:key}}}}"),
					"inject": { "host": format!("{API}:{PORT}") } }],
				"secrets_environment_id": environment,
			}),
		)
		.await
		.context("create the allowlist sandbox");
	let proven = match made {
		Ok(sandbox) => {
			let id = sandbox["id"].to_string();
			let checked = check(ctx, &id, echo).await;
			let removed = ctx
				.delete(&ctx.team_path(&format!("/sandboxes/{id}")))
				.await
				.map(drop)
				.context("delete the sandbox");
			checked.and(removed)
		}
		Err(e) => Err(e),
	};
	let gone = ctx
		.delete(&ctx.team_path(&format!("/secret-providers/{}", provider["id"])))
		.await
		.map(drop);
	proven.and(gone)
}

pub async fn live(ctx: &Ctx) -> Result<()> {
	let server = local_server(ctx, 180).await?["id"].clone();
	let bao = format!("e2e-{}-sbx-bao", ctx.run_id);
	let echo = format!("e2e-{}-sbx-echo", ctx.run_id);
	let holder = create_app(ctx, "sbx-allow", &server).await?;
	let ran = async {
		start_upstream(ctx, &echo).await?;
		podman(
			ctx,
			SERVER,
			&format!(
				"run -d --name {bao} -p 8200:8200 -e BAO_DEV_ROOT_TOKEN_ID={ROOT} \
				 -e BAO_DEV_LISTEN_ADDRESS=0.0.0.0:8200 {BAO} server -dev"
			),
		)
		.await
		.context("start OpenBao")?;
		prove(ctx, &holder, &bao, &echo).await
	}
	.await;
	let bao_gone = podman(ctx, SERVER, &format!("rm -f --ignore {bao}"))
		.await
		.map(drop);
	let upstream_gone = stop_upstream(ctx, &echo).await;
	let project_gone = holder.delete(ctx).await;
	ran.and(bao_gone).and(upstream_gone).and(project_gone)
}
