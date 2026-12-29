//! The visitor's address behind the ingress of a rootless server (`docs/trusted-proxies.md`).

use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use super::common::{Deployed, Session, create_app, local_server, server_active};

use super::servers::enroll;
use crate::ctx::{Ctx, until};
use crate::remote::AS_PODKIT;

const NODE: &str = "rootless";
const CALLER: &str = "server";
const CONF_DIR: &str = "/home/podkit/.config/containers";
const RUN: &str = "/run/user/1000/containers/networks";
const HELPERS: &str = "pasta|aardvark-dns|rootlessport";
const PROBE: &str = "docker.io/traefik/whoami:v1.10";

/// An application on a rootless server is called from another node. Podman's default port
/// forwarder hands the ingress a container address, and the server's page says so and names the
/// setting that keeps the caller's address. With that setting in place, and every container made
/// again, the application is told the caller's address. The server goes back to the default
/// forwarder on every path out.
pub async fn rootless_client_address(ctx: &Ctx) -> Result<()> {
	let id = enroll(ctx, NODE, "podkit", "/run/user/1000/podman/podman.sock").await?;
	server_active(ctx, NODE, 300).await?;
	let proven = prove(ctx, &id).await;
	let restored = forwarder(ctx, &id, false).await;
	if let (Err(_), Err(e)) = (&proven, &restored) {
		eprintln!("putting the default forwarder back also failed: {e:#}");
	}
	proven.and(restored)
}

async fn prove(ctx: &Ctx, id: &Value) -> Result<()> {
	let session = Session::open(ctx).await?;
	let page = format!("/teams/{}/servers/{id}", ctx.team);
	until("the server's page says it is rootless", 120, || async {
		let html = session.get(&page).await?;
		Ok(
			(html.contains("Rootless Podman.") && html.contains("rootless_port_forwarder"))
				.then_some(()),
		)
	})
	.await?;

	let caller = ctx.nodes.ip(CALLER)?;
	let before = seen(ctx, id, "rootless-before").await?;
	ensure!(
		before != caller,
		"with the default forwarder the application was told the caller's address {caller}; docs/trusted-proxies.md says it is not"
	);

	forwarder(ctx, id, true).await?;
	let after = seen(ctx, id, "rootless-after").await?;
	if after != caller {
		let procs = ctx
			.nodes
			.ssh(NODE, "pgrep -a -u podkit 'pasta|pesto|rootlessport'; true")
			.await
			.unwrap_or_default();
		bail!(
			"with rootless_port_forwarder = \"pasta\" the application was told {after}, not {caller}\n{procs}"
		);
	}
	Ok(())
}

/// Deploy an application on the server, call it from `CALLER`, delete it, and return the
/// `X-Forwarded-For` the application received.
async fn seen(ctx: &Ctx, id: &Value, label: &str) -> Result<String> {
	let app = create_app(ctx, label, id).await?;
	let cmd = format!(
		"curl -fsS --max-time 10 -H 'Host: {}' http://{}/",
		app.host(),
		ctx.nodes.ip(NODE)?
	);
	let got = async {
		deploy(ctx, &app).await?;
		until("the application answers the caller", 120, || async {
			let body = ctx.nodes.ssh(CALLER, &cmd).await?;
			ensure!(body.contains("Hostname:"), "not the application: {body}");
			let line = body
				.lines()
				.find_map(|l| l.strip_prefix("X-Forwarded-For:"))
				.with_context(|| format!("the application got no X-Forwarded-For: {body}"))?;
			Ok(Some(line.trim().to_owned()))
		})
		.await
	}
	.await;
	let deleted = app.delete(ctx).await;
	let got = got?;
	deleted?;
	Ok(got)
}

/// Turn `rootless_port_forwarder = "pasta"` on or off for the `podkit` user of the node. Podman
/// reads it when the rootless network namespace is made, so the agent stops, every container is
/// removed (the ingress is made again by the next deploy), the namespace is made new, and the
/// agent starts again.
async fn forwarder(ctx: &Ctx, id: &Value, on: bool) -> Result<()> {
	let ssh = |cmd: String| async move { ctx.nodes.ssh(NODE, &cmd).await };
	agent_down(ctx).await?;
	ssh(format!("{AS_PODKIT} podman rm -af -t 2"))
		.await
		.context("remove the containers")?;
	let left = netns_state(ctx).await;
	eprintln!("rootless networking with no container left (forwarder {on}):\n{left}");
	let conf = if on {
		format!(
			"mkdir -p {CONF_DIR} && printf '[network]\\nrootless_port_forwarder = \"pasta\"\\n' > {CONF_DIR}/containers.conf && chown -R podkit {CONF_DIR}"
		)
	} else {
		format!("rm -f {CONF_DIR}/containers.conf")
	};
	let mut failure = None;
	for attempt in 1..=3 {
		match reset_netns(ctx, &conf).await {
			Ok(()) => {
				failure = None;
				break;
			}
			Err(e) => {
				failure = Some(format!(
					"attempt {attempt}: {e:#}\n{}",
					netns_state(ctx).await
				));
			}
		}
		tokio::time::sleep(Duration::from_secs(5)).await;
	}
	if let Some(failure) = failure {
		bail!("the rootless network does not come back\n{failure}\nbefore the reset:\n{left}");
	}
	agent_up(ctx, id).await
}

/// Stop the agent and the Podman API service. The socket too: a client of the API service would
/// start it again, with the old file.
async fn agent_down(ctx: &Ctx) -> Result<()> {
	ctx.nodes
		.ssh(
			NODE,
			&format!(
				"{AS_PODKIT} systemctl --user stop podkit-agent.service && {AS_PODKIT} systemctl --user stop podman.socket podman.service"
			),
		)
		.await
		.context("stop the agent and the Podman API service")?;
	Ok(())
}

/// Start the Podman socket and the agent, and wait until the control plane sees the server active.
async fn agent_up(ctx: &Ctx, id: &Value) -> Result<()> {
	ctx.nodes
		.ssh(
			NODE,
			&format!("{AS_PODKIT} systemctl --user start podman.socket && {AS_PODKIT} systemctl --user start podkit-agent.service"),
		)
		.await
		.context("start the Podman socket and the agent")?;
	until("the server answers again", 300, || async {
		let list = ctx.get(&ctx.team_path("/servers")).await?;
		let active = list
			.as_array()
			.and_then(|l| l.iter().find(|s| s["id"] == *id))
			.is_some_and(|s| s["status"] == "active");
		Ok(active.then_some(()))
	})
	.await
}

/// The files of `deploy/forwarder`, as docs/trusted-proxies.md has them installed.
const FORWARDER_FILES: [(&str, &str); 3] = [
	(
		"/etc/podkit-forwarder/haproxy.cfg",
		include_str!("../../../deploy/forwarder/haproxy.cfg"),
	),
	(
		"/etc/podkit-forwarder/redirect.nft",
		include_str!("../../../deploy/forwarder/redirect.nft"),
	),
	(
		"/etc/systemd/system/podkit-forwarder.service",
		include_str!("../../../deploy/forwarder/podkit-forwarder.service"),
	),
];
const SOCKETS: &str = "/home/podkit/.podkit/forwarder";
/// An address the visitor claims and does not have.
const CLAIMED: &str = "203.0.113.7";

/// The forwarder of docs/trusted-proxies.md on Debian 13, whose Podman 5 has no setting that keeps
/// the visitor's address. Without it the application is told an address of the proxy's own; with
/// it, the address of the runner, which calls from outside the machine. When `HAProxy` stops, the
/// application still answers.
pub async fn forwarder_on_podman_5(ctx: &Ctx) -> Result<()> {
	let version = ctx
		.nodes
		.ssh(CALLER, &format!("{AS_PODKIT} podman --version"))
		.await?;
	ensure!(
		version.contains(" 5."),
		"the server has {}, not Podman 5",
		version.trim()
	);
	let server = local_server(ctx, 180).await?;
	let app = create_app(ctx, "forwarder", &server["id"]).await?;
	let proven = prove_forwarder(ctx, &app).await;
	let removed = ctx
		.nodes
		.ssh(
			CALLER,
			&format!("systemctl disable --now podkit-forwarder; rm -rf {SOCKETS}"),
		)
		.await;
	let deleted = app.delete(ctx).await;
	proven?;
	removed?;
	deleted
}

async fn prove_forwarder(ctx: &Ctx, app: &Deployed) -> Result<()> {
	let ssh = |cmd: String| async move { ctx.nodes.ssh(CALLER, &cmd).await };
	// The address sshd sees is the one a visitor from here has.
	let visitor = ssh("echo ${SSH_CONNECTION%% *}".to_owned()).await?;
	let visitor = visitor.trim();

	app.deploy(ctx).await?;
	let before = told(ctx, app, |_| true).await?;
	ensure!(
		before != visitor,
		"without the forwarder the application was told the visitor's address {visitor}; docs/trusted-proxies.md says it is not"
	);

	ssh(format!("{AS_PODKIT} mkdir -m 700 {SOCKETS}")).await?;
	app.deploy(ctx).await?;
	until("the forwarder's sockets are there", 120, || async {
		ssh(format!(
			"test -S {SOCKETS}/http.sock && test -S {SOCKETS}/https.sock"
		))
		.await
		.map(Some)
	})
	.await?;
	ssh(
		"iptables -A INPUT -p tcp -m multiport --dports 18080,18443 -j ACCEPT && \
		 ip6tables -A INPUT -p tcp -m multiport --dports 18080,18443 -j ACCEPT"
			.to_owned(),
	)
	.await?;
	ssh(
		"DEBIAN_FRONTEND=noninteractive apt-get install -y haproxy nftables && \
		 systemctl disable --now haproxy && mkdir -p /etc/podkit-forwarder"
			.to_owned(),
	)
	.await?;
	for (path, text) in FORWARDER_FILES {
		ssh(format!("cat > {path} <<'PODKIT_EOF'\n{text}PODKIT_EOF\n")).await?;
	}
	ssh("systemctl daemon-reload && systemctl enable --now podkit-forwarder".to_owned()).await?;

	if let Err(e) = told(ctx, app, |ip| ip == visitor).await {
		let state = ssh(
			"systemctl status --no-pager podkit-forwarder; nft list table inet podkit_forwarder; \
			 journalctl --no-pager -u podkit-forwarder -n 20; true"
				.to_owned(),
		)
		.await
		.unwrap_or_default();
		bail!("with the forwarder the application is not told {visitor}: {e:#}\n{state}");
	}

	ssh("systemctl stop podkit-forwarder".to_owned()).await?;
	told(ctx, app, |ip| ip != visitor)
		.await
		.context("after HAProxy stopped, the application answers through the published port")?;
	Ok(())
}

/// Calls the application from the runner, which claims to be [`CLAIMED`], until the
/// `X-Forwarded-For` it receives is `expected`, and returns that.
async fn told(ctx: &Ctx, app: &Deployed, expected: impl Fn(&str) -> bool) -> Result<String> {
	let url = format!("{}/", ctx.nodes.url(CALLER, 80)?);
	until(
		"the application is told the expected address",
		60,
		|| async {
			let body = cli::client()
				.get(&url)
				.header("host", app.host())
				.header("x-forwarded-for", CLAIMED)
				// A connection that is open keeps the way it came in.
				.header("connection", "close")
				.timeout(Duration::from_secs(10))
				.send()
				.await?
				.error_for_status()?
				.text()
				.await?;
			let ip = body
				.lines()
				.find_map(|l| l.strip_prefix("X-Forwarded-For:"))
				.with_context(|| format!("the application got no X-Forwarded-For: {body}"))?
				.trim();
			ensure!(expected(ip), "the application was told {ip}");
			Ok(Some(ip.to_owned()))
		},
	)
	.await
}

/// The file aardvark-dns would keep for a network that is gone.
const STALE: &str = "podkit-e2e-dead";

/// A rootless server recovers from the state netavark leaves after several containers of one
/// network were removed at once (podkit#520): a file of aardvark-dns for a network that no longer
/// exists, and no container left. The agent clears it before it creates the first container, and
/// an application on a network with DNS is deployed and answers a request.
///
/// The file is planted by hand, with the agent running and nothing else on the host, because the
/// lost update that makes netavark leave it cannot be made to happen on demand. The scenario
/// prints the directory before the deploy, and fails unless the file is there until the agent
/// creates a container and gone after, so the log shows what the agent was given and what it did.
pub async fn rootless_dns_recovery(ctx: &Ctx) -> Result<()> {
	let id = enroll(ctx, NODE, "podkit", "/run/user/1000/podman/podman.sock").await?;
	server_active(ctx, NODE, 300).await?;
	let ssh = |cmd: String| async move { ctx.nodes.ssh(NODE, &cmd).await };

	agent_down(ctx).await?;
	ssh(format!("{AS_PODKIT} podman rm -af -t 2"))
		.await
		.context("remove the containers")?;
	agent_up(ctx, &id).await?;
	// The agent tries the host's runtime classes in containers of its own when it starts, and
	// creating one clears the file. It logs when it is done.
	until("the host is empty and the agent has probed it", 90, || async {
		let probed = ssh(format!(
			"journalctl -b -o cat _PID=$({AS_PODKIT} systemctl --user show -P MainPID podkit-agent.service) | grep -c 'runtime classes probed'; true"
		))
		.await?;
		let left = ssh(format!("{AS_PODKIT} podman ps -aq | wc -l")).await?;
		Ok((probed.trim() == "1" && left.trim() == "0").then_some(()))
	})
	.await?;

	let dir = format!("{RUN}/aardvark-dns");
	ssh(format!(
		"mkdir -p {dir} && printf '10.89.250.1\\n{} 10.89.250.2  {STALE}\\n' > {dir}/{STALE} && chown -R podkit {dir}",
		"0".repeat(64)
	))
	.await
	.context("plant the stale file")?;
	let planted = netns_state(ctx).await;
	eprintln!("a stale aardvark-dns file, no container left, before the deploy:\n{planted}");
	ensure!(
		ssh(format!("test -s {dir}/{STALE} && echo yes"))
			.await?
			.trim()
			== "yes",
		"the stale file is not there before the deploy:\n{planted}"
	);

	let app = create_app(ctx, "rootless-dns", &id).await?;
	let answered = async {
		deploy(ctx, &app).await?;
		let cmd = format!(
			"curl -fsS --max-time 10 -H 'Host: {}' http://{}/",
			app.host(),
			ctx.nodes.ip(NODE)?
		);
		until("the application answers the caller", 120, || async {
			let body = ctx.nodes.ssh(CALLER, &cmd).await?;
			ensure!(body.contains("Hostname:"), "not the application: {body}");
			Ok(Some(()))
		})
		.await
	}
	.await;
	let after = netns_state(ctx).await;
	eprintln!("after the deploy:\n{after}");
	let deleted = app.delete(ctx).await;
	answered
		.with_context(|| format!("deploy on a network with DNS after a stale file:\n{after}"))?;
	deleted?;
	ensure!(
		ssh(format!("test -e {dir}/{STALE} && echo yes; true"))
			.await?
			.trim()
			!= "yes",
		"the agent left the stale aardvark-dns file of a network that is gone:\n{after}"
	);
	Ok(())
}

/// Make the rootless network namespace new, and prove that a container can use it. With no
/// container left, the state Podman keeps for the namespace is only what a reboot clears: the
/// helper processes (pasta, rootlessport, aardvark-dns), the namespace directory (a stale
/// reference count keeps the namespace across the removal, seen in CI) and the per-network files
/// aardvark-dns reads. One of those files can outlive its network (seen in CI, after several
/// containers of a network were removed at once); the next aardvark-dns, in a new namespace,
/// then binds the gateway of a bridge that does not exist, and no container on a network with
/// DNS starts until the file is gone. The agent now clears such a file itself (podkit#520,
/// `rootless.dns.recovery`), but the containers here are removed by `podman rm -af`, which
/// removes them in parallel and outside the agent, and the probe below is a plain `podman run`,
/// so this reset keeps removing the files itself.
async fn reset_netns(ctx: &Ctx, conf: &str) -> Result<()> {
	let ssh = |cmd: String| async move { ctx.nodes.ssh(NODE, &cmd).await };
	let gone = || async {
		let n = ssh(format!("pgrep -u podkit '{HELPERS}' | wc -l")).await?;
		Ok((n.trim() == "0").then_some(()))
	};
	ssh(format!("pkill -u podkit '{HELPERS}'; true")).await?;
	until("the helper processes are gone", 60, gone).await?;
	// The pause process holds the mount of the namespace, so `system migrate` drops that too.
	ssh(format!(
		"{AS_PODKIT} podman system migrate && rm -rf {RUN}/rootless-netns {RUN}/aardvark-dns/*"
	))
	.await
	.context("drop the rootless network namespace")?;
	ssh(conf.to_owned())
		.await
		.context("write containers.conf")?;
	let net = "podkit-e2e-probe";
	ssh(format!(
		"{AS_PODKIT} podman network rm -f {net} >/dev/null 2>&1; \
		 {AS_PODKIT} podman network create {net} >/dev/null && {AS_PODKIT} podman run --rm --network {net} {PROBE} -help >/dev/null; \
		 rc=$?; {AS_PODKIT} podman network rm -f {net} >/dev/null 2>&1; [ $rc -lt 125 ]"
	))
	.await
	.context("run a container on a network with DNS")?;
	until("the probe's network namespace is gone", 60, gone).await
}

/// What the node's rootless networking holds, for a failure message.
async fn netns_state(ctx: &Ctx) -> String {
	let cmd = format!(
		"{AS_PODKIT} podman ps -a 2>&1; {AS_PODKIT} podman network ls 2>&1; ls -la {RUN}/aardvark-dns 2>&1; \
		 head -n 4 {RUN}/aardvark-dns/* 2>&1; pgrep -a -u podkit '{HELPERS}'; \
		 journalctl --no-pager -t aardvark-dns -n 10; true"
	);
	ctx.nodes
		.ssh(NODE, &cmd)
		.await
		.unwrap_or_else(|e| format!("{e:#}"))
}

/// Deploy, and deploy again when the agent was not there for the first try: the server's agent
/// restarts after earlier scenarios, and a deployment that found it down is failed for good.
pub async fn deploy(ctx: &Ctx, app: &Deployed) -> Result<()> {
	let mut last = String::new();
	for _ in 0..5 {
		let id = ctx
			.post(&app.app_path(ctx, "/deployments"), &json!({}))
			.await?["id"]
			.to_string();
		let status = until("the deployment ends", 300, || async {
			let d = ctx
				.get(&app.app_path(ctx, &format!("/deployments/{id}")))
				.await?;
			Ok(match d["status"].as_str() {
				Some("running") => Some(Ok(())),
				Some(s @ ("failed" | "crashed" | "cancelled")) => {
					Some(Err(format!("deployment {s}: {}", d["error_message"])))
				}
				_ => None,
			})
		})
		.await?;
		match status {
			Ok(()) => return Ok(()),
			Err(e) => last = e,
		}
		tokio::time::sleep(Duration::from_secs(15)).await;
	}
	bail!("{last}")
}
