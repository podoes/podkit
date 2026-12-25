//! Sandboxes against a real rootless Podman.
//!
//! It needs the alpine image or the network for it, and removes every container and network it
//! makes. `PODKIT_LIVE_PODMAN_SOCKET` names another API socket.
//!
//! Run with `cargo test -p agent --test sandbox -- --ignored --test-threads=1`.

use std::time::{Duration, Instant};

use agent::egress::{self, Tools};
use agent::podman::{self, Podman};
use agent::sandbox::{self, SandboxError};
use proto::sandbox::{SandboxExec, SandboxExecResult, SandboxNetwork, SandboxSpec};
use proto::{VolumeMount, VolumeSource};

const IMAGE: &str = "docker.io/library/alpine:3.21";
const MEMORY: i64 = 64 << 20;
const PIDS: i64 = 64;

fn connect() -> Podman {
	outbound::install_ring_provider();
	let socket =
		std::env::var("PODKIT_LIVE_PODMAN_SOCKET").unwrap_or_else(|_| podman::local_socket_path());
	Podman::connect(&socket).expect("podman socket")
}

/// A name no other run uses, shaped like the control plane's.
fn name(n: u32) -> String {
	format!("podkit-sbx-{}{n}", std::process::id())
}

/// Where the proxies of the tests keep their settings.
fn data_dir() -> std::path::PathBuf {
	std::env::temp_dir().join(format!("podkit-sandbox-test-{}", std::process::id()))
}

fn spec(name: &str) -> SandboxSpec {
	SandboxSpec {
		name: name.to_owned(),
		owner: "live-test".to_owned(),
		image: IMAGE.to_owned(),
		builtin: false,
		runtime: "crun".to_owned(),
		env: vec![("GREETING".to_owned(), "hello".to_owned())],
		memory_bytes: MEMORY,
		cpu_cores: 0.5,
		pids_limit: PIDS,
		lifetime_s: 600,
		network: SandboxNetwork::None,
		proxy: None,
		egress: None,
		workspace: Some(VolumeMount {
			name: "workspace".to_owned(),
			path: "/workspace".to_owned(),
			read_only: false,
			source: VolumeSource::Tmpfs { size_mb: 16 },
		}),
	}
}

async fn sh(podman: &Podman, name: &str, cmd: &str, timeout_s: u32) -> SandboxExecResult {
	sandbox::exec(
		podman,
		name,
		&SandboxExec {
			cmd: cmd.to_owned(),
			cwd: None,
			env: vec![("EXTRA".to_owned(), "one".to_owned())],
			timeout_s,
		},
	)
	.await
	.expect("exec")
}

/// The command lines of every process in the sandbox.
async fn processes(podman: &Podman, name: &str) -> String {
	let (_, out) = podman
		.exec_output(
			name,
			&[
				"sh",
				"-c",
				"for f in /proc/[0-9]*/cmdline; do tr '\\0' ' ' <$f; echo; done 2>/dev/null",
			],
		)
		.await
		.expect("exec");
	out
}

#[tokio::test]
#[ignore = "needs a rootless Podman"]
async fn sandbox_live_runs_unprivileged_with_no_network_and_within_its_limits() {
	let podman = connect();
	let name = name(1);
	sandbox::create(&podman, &data_dir(), &spec(&name))
		.await
		.unwrap();
	let owned = sandbox::owned(&podman, "live-test").await.unwrap();
	let others = sandbox::owned(&podman, "another").await.unwrap();
	assert!(
		owned.contains(&name) && !others.contains(&name),
		"{owned:?} {others:?}"
	);

	let who = sh(
		&podman,
		&name,
		"id -u; id -g; id -un; id -gn; pwd; echo $GREETING $EXTRA; grep -E '^(CapEff|CapPrm|CapBnd|NoNewPrivs)' /proc/self/status",
		20,
	)
	.await;
	assert_eq!(
		who.stdout,
		"1000\n1000\nsandbox\nsandbox\n/workspace\nhello one\nCapPrm:\t0000000000000000\nCapEff:\t0000000000000000\nCapBnd:\t0000000000000000\nNoNewPrivs:\t1\n"
	);
	let net = sh(
		&podman,
		&name,
		"ls /sys/class/net; wget -T3 -qO- http://1.1.1.1 2>&1; wget -T3 -qO- http://169.254.1.2 2>&1",
		20,
	)
	.await;
	assert_eq!(
		net.stdout.matches("Network unreachable").count(),
		2,
		"{net:?}"
	);
	assert!(net.stdout.starts_with("lo\n"), "{net:?}");
	let limits = sh(
		&podman,
		&name,
		"cd /sys/fs/cgroup; cat memory.max memory.swap.max pids.max cpu.max",
		20,
	)
	.await;
	assert_eq!(
		limits.stdout,
		format!("{MEMORY}\n0\n{PIDS}\n50000 100000\n")
	);

	let exit = sandbox::exec(
		&podman,
		&name,
		&SandboxExec {
			cmd: "echo out; echo err >&2; exit 3".to_owned(),
			cwd: Some("/tmp".to_owned()),
			env: Vec::new(),
			timeout_s: 20,
		},
	)
	.await;
	// More memory than the limit: the kernel kills it, and on some hosts the shell with it. The
	// sandbox stays, which the next command shows.
	let oom = sh(
		&podman,
		&name,
		"head -c 200m /dev/zero | tail >/dev/null; echo $?",
		60,
	)
	.await;
	assert!(oom.stdout == "137\n" || oom.exit_code == 137, "{oom:?}");
	// More processes than the limit: the forks fail.
	let fork = sh(
		&podman,
		&name,
		"i=0; while [ $i -lt 100 ]; do sleep 30 & i=$((i+1)); done; echo after",
		20,
	)
	.await;
	assert!(fork.stderr.contains("fork"), "{fork:?}");

	sandbox::delete(&podman, &data_dir(), &name).await.unwrap();
	let exit = exit.unwrap();
	assert_eq!(
		(exit.stdout.as_str(), exit.stderr.as_str(), exit.exit_code),
		("out\n", "err\n", 3)
	);
	assert!(podman.inspect(&name).await.unwrap().is_none());
}

#[tokio::test]
#[ignore = "needs a rootless Podman"]
async fn sandbox_live_a_reader_that_leaves_at_any_moment_keeps_the_sandbox() {
	let podman = connect();
	let name = name(7);
	sandbox::create(&podman, &data_dir(), &spec(&name))
		.await
		.unwrap();
	// From before the exec exists to after the command has begun.
	for delay_ms in [0, 2, 5, 10, 20, 40, 80, 160, 320, 640] {
		let (sink, output) = tokio::sync::mpsc::channel(1);
		let reader = async {
			tokio::time::sleep(Duration::from_millis(delay_ms)).await;
			drop(output);
		};
		let command = SandboxExec {
			cmd: "sleep 30".to_owned(),
			cwd: None,
			env: Vec::new(),
			timeout_s: 60,
		};
		let (ran, ()) = tokio::join!(
			sandbox::exec_stream(&podman, &name, &command, &sink),
			reader
		);
		assert_eq!(ran.expect("exec").exit_code, 137, "after {delay_ms} ms");
		assert!(
			sandbox::state(&podman, &name).await.unwrap().running,
			"the sandbox stopped: reader gone after {delay_ms} ms"
		);
	}
	let left = processes(&podman, &name).await;
	sandbox::delete(&podman, &data_dir(), &name).await.unwrap();
	assert!(!left.contains("sleep 30"), "{left}");
}

#[tokio::test]
#[ignore = "needs a rootless Podman"]
async fn sandbox_live_a_timeout_kills_every_process_the_command_started() {
	let podman = connect();
	let name = name(2);
	sandbox::create(&podman, &data_dir(), &spec(&name))
		.await
		.unwrap();

	// Left by an earlier command: it is not the timed out command's to kill.
	let earlier = sh(&podman, &name, "sleep 301 >/dev/null 2>&1 & echo ok", 20).await;
	let began = Instant::now();
	let out = sh(
		&podman,
		&name,
		"setsid sleep 302 & sh -c 'sleep 303 &'; (trap '' TERM HUP; exec sleep 304) & echo started; sleep 305",
		3,
	)
	.await;
	let took = began.elapsed();
	let left = processes(&podman, &name).await;
	let loud = sh(&podman, &name, "yes | head -c 3000000", 30).await;
	// It closes its output and runs on, past the time a closed output is waited for.
	let quiet = sh(&podman, &name, "exec >/dev/null 2>&1; sleep 306", 8).await;
	let after_quiet = processes(&podman, &name).await;
	sandbox::delete(&podman, &data_dir(), &name).await.unwrap();

	assert_eq!(earlier.stdout, "ok\n");
	assert_eq!(
		(out.exit_code, out.timed_out, out.stdout.as_str()),
		(124, true, "started\n"),
		"{out:?}"
	);
	assert!(took < Duration::from_secs(10), "{took:?}");
	assert!(left.contains("sleep 301"), "{left}");
	for gone in ["sleep 302", "sleep 303", "sleep 304", "sleep 305"] {
		assert!(!left.contains(gone), "{gone} outlived the timeout: {left}");
	}
	assert_eq!(
		(loud.stdout.len(), loud.truncated, loud.exit_code),
		(1 << 20, true, 0)
	);
	assert_eq!((quiet.exit_code, quiet.timed_out), (124, true), "{quiet:?}");
	assert!(!after_quiet.contains("sleep 306"), "{after_quiet}");
}

#[tokio::test]
#[ignore = "needs a rootless Podman"]
async fn sandbox_live_processes_that_wake_each_other_do_not_outlive_a_timeout() {
	let podman = connect();
	let name = name(7);
	sandbox::create(&podman, &data_dir(), &spec(&name))
		.await
		.unwrap();

	// Each keeps resuming the other, and forks once the other is dead.
	let pair = r#"cat >/tmp/pair <<'EOF'
while :; do
	kill -CONT "$1" 2>/dev/null
	s=
	read -r _ _ s _ </proc/$1/stat 2>/dev/null
	case $s in Z | X | '') sleep 307 >/dev/null 2>&1 & exit ;; esac
done
EOF
i=0
while [ $i -lt 8 ]; do
	sh -c 'sh /tmp/pair $$ & exec sh /tmp/pair $!' >/dev/null 2>&1 &
	i=$((i + 1))
done
sleep 308"#;
	let mut survived = Vec::new();
	for _ in 0..5 {
		let out = sh(&podman, &name, pair, 3).await;
		assert!(out.timed_out, "{out:?}");
		if !sandbox::state(&podman, &name).await.unwrap().running {
			break;
		}
		let left = processes(&podman, &name).await;
		if left.contains("sleep 30") || left.contains("/tmp/pair") {
			survived.push(left);
		}
	}
	sandbox::delete(&podman, &data_dir(), &name).await.unwrap();
	assert!(survived.is_empty(), "outlived the timeout: {survived:?}");
}

#[tokio::test]
#[ignore = "needs a rootless Podman"]
async fn sandbox_live_the_lifetime_ends_it_whatever_runs_inside() {
	let podman = connect();
	let name = name(3);
	let mut short = spec(&name);
	short.lifetime_s = 8;
	let began = Instant::now();
	sandbox::create(&podman, &data_dir(), &short).await.unwrap();
	// Everything the sandbox's user can do to stay: ignore signals, leave the session, and try
	// to kill the processes it can see.
	let tried = sh(
		&podman,
		&name,
		"(trap '' TERM INT HUP; setsid sleep 500 &); kill -9 1; echo $?",
		20,
	)
	.await;
	assert_eq!(tried.exit_code, 0, "{tried:?}");

	// No call into the agent's code from here: the host's monitor ends the container.
	while sandbox::state(&podman, &name).await.unwrap().running {
		assert!(
			began.elapsed() < Duration::from_secs(30),
			"it outlived its lifetime"
		);
		tokio::time::sleep(Duration::from_millis(500)).await;
	}
	let took = began.elapsed();
	let after = sandbox::exec(
		&podman,
		&name,
		&SandboxExec {
			cmd: "true".to_owned(),
			cwd: None,
			env: Vec::new(),
			timeout_s: 5,
		},
	)
	.await;
	sandbox::delete(&podman, &data_dir(), &name).await.unwrap();
	assert!(took >= Duration::from_secs(8), "{took:?}");
	assert!(matches!(after, Err(SandboxError::NotRunning)), "{after:?}");
}

#[tokio::test]
#[ignore = "needs a rootless Podman"]
async fn sandbox_live_file_calls_obey_the_sandbox_users_permissions() {
	let podman = connect();
	let name = name(4);
	sandbox::create(&podman, &data_dir(), &spec(&name))
		.await
		.unwrap();

	let content = b"print(1)\n\0\xff";
	sandbox::write_file(&podman, &name, "/workspace/deep/er/a.py", content)
		.await
		.unwrap();
	let read = sandbox::read_file(&podman, &name, "/workspace/deep/er/a.py").await;
	sh(
		&podman,
		&name,
		"cd /workspace; ln -s /etc/shadow shadow; mkdir .hidden; printf x >'with space'",
		20,
	)
	.await;
	let list = sandbox::list_files(&podman, &name, "/workspace").await;
	let shadow = sandbox::read_file(&podman, &name, "/etc/shadow").await;
	let through = sandbox::read_file(&podman, &name, "/workspace/shadow").await;
	let root_owned = sandbox::write_file(&podman, &name, "/etc/motd", b"mine").await;
	let through_write = sandbox::write_file(&podman, &name, "/workspace/shadow", b"mine").await;
	let missing = sandbox::read_file(&podman, &name, "/workspace/none").await;
	let directory = sandbox::read_file(&podman, &name, "/workspace").await;
	let relative = sandbox::read_file(&podman, &name, "workspace/a").await;
	let large = sandbox::write_file(&podman, &name, "/workspace/big", &vec![0; 10 << 20 | 1]).await;
	sh(&podman, &name, "head -c 11m /dev/zero >/tmp/big", 30).await;
	let large_read = sandbox::read_file(&podman, &name, "/tmp/big").await;
	sandbox::delete(&podman, &data_dir(), &name).await.unwrap();

	assert_eq!(read.unwrap(), content);
	let entries: Vec<(String, String, u64)> = list
		.unwrap()
		.entries
		.into_iter()
		.filter(|e| e.kind != "dir")
		.map(|e| (e.name, e.kind, e.size))
		.collect();
	assert_eq!(
		entries,
		[
			("shadow".to_owned(), "symlink".to_owned(), 11),
			("with space".to_owned(), "file".to_owned(), 1),
		]
	);
	for denied in [
		shadow.map(drop),
		through.map(drop),
		root_owned,
		through_write,
	] {
		let why = denied.expect_err("the sandbox user may not").to_string();
		assert!(
			why.contains("Permission denied") || why.contains("ermission"),
			"{why}"
		);
	}
	assert!(
		matches!(missing, Err(SandboxError::NotFound(_))),
		"{missing:?}"
	);
	assert!(
		matches!(directory, Err(SandboxError::Invalid(_))),
		"{directory:?}"
	);
	assert!(
		matches!(relative, Err(SandboxError::Invalid(_))),
		"{relative:?}"
	);
	assert!(matches!(large, Err(SandboxError::TooLarge)), "{large:?}");
	assert!(
		matches!(large_read, Err(SandboxError::TooLarge)),
		"{large_read:?}"
	);
}

/// The open profile on this host's own Podman: it needs `nft` (`PODKIT_NFT`).
#[tokio::test]
#[ignore = "needs a rootless Podman, nft and the internet"]
async fn sandbox_live_open_reaches_the_internet_and_no_private_address() {
	let podman = connect();
	let dir = std::env::temp_dir().join(format!("podkit-sbx-egress-{}", std::process::id()));
	std::fs::create_dir_all(&dir).unwrap();
	egress::install(&dir, Some(true), Tools::detect()).await;
	let (one, two) = (name(5), name(6));
	let listen = "nc -lk -p 8080 -e echo >/dev/null 2>&1 &";
	for name in [&one, &two] {
		let mut open = spec(name);
		open.network = SandboxNetwork::Open;
		sandbox::create(&podman, &data_dir(), &open).await.unwrap();
		sh(&podman, name, listen, 20).await;
	}
	let other = podman
		.inspect(&two)
		.await
		.unwrap()
		.and_then(|c| c.network_settings)
		.and_then(|n| n.networks)
		.and_then(|mut n| n.remove(&two))
		.and_then(|e| e.ip_address)
		.unwrap();
	// A service of the server itself, at the address containers reach the host by.
	let host = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
	let port = host.local_addr().unwrap().port();
	let out = sh(
		&podman,
		&one,
		&format!(
			"nslookup example.com >/dev/null 2>&1; echo dns $?; nc -z -w5 1.1.1.1 443; echo public $?; \
			nc -z -w3 169.254.1.2 {port}; echo host $?; nc -z -w3 169.254.169.254 80; echo metadata $?; \
			nc -z -w3 {other} 8080; echo other $?; nc -z -w3 127.0.0.1 8080; echo self $?; ip -6 addr | grep -c inet6"
		),
		60,
	)
	.await;
	for name in [&one, &two] {
		sandbox::delete(&podman, &data_dir(), name).await.unwrap();
	}
	let _ = std::fs::remove_dir_all(&dir);
	assert_eq!(
		out.stdout, "dns 0\npublic 0\nhost 1\nmetadata 1\nother 1\nself 0\n0\n",
		"{out:?}"
	);
}
