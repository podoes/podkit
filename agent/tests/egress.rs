//! Outbound limits of limited teams against a real rootless Podman (#297).
//!
//! The test runs its own Podman in a private storage directory (`--root`, `--runroot`, its own
//! API socket) and touches nothing else on the machine. It needs `podman` with netavark and
//! pasta, an `nft` binary (`PODKIT_NFT` names it when it is not on the path), and the network
//! for one small image.
//!
//! Run with `cargo test -p agent --test egress -- --ignored --nocapture`.
//!
//! It proves, from inside containers: a blocked port is refused while another port works; the
//! container of an unlimited network is not affected; the link-local mapping of the host and
//! private addresses that are not the server's own networks are refused; networks that are not
//! attached to each other stay unreachable from each other with both subnets allowed, while a
//! container attached to two networks reaches both; containers that share a bridge with a limited one,
//! or join a limited network, are not limited; an IPv6 range is refused; and the limits come back after every container
//! stopped and the network namespace was made anew.

use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use agent::egress::{self, Tools};
use agent::podman::{ContainerSpec, Podman};
use agent::runtimes::ClassSpec;
use proto::{Egress, EgressRules, EgressState};

const IMAGE: &str = "docker.io/library/alpine:3.20";
const HOST: &str = "169.254.1.2";
/// A refusal answers at once; a drop or a timeout takes the whole of `nc -w3`.
const QUICK: Duration = Duration::from_millis(2_000);

struct Private {
	dir: PathBuf,
	service: Child,
}

impl Private {
	fn args(&self) -> Vec<String> {
		vec![
			"podman".to_owned(),
			"--root".to_owned(),
			self.dir.join("root").display().to_string(),
			"--runroot".to_owned(),
			self.dir.join("run").display().to_string(),
		]
	}

	fn cli(&self, extra: &[&str]) -> std::process::Output {
		let mut argv = self.args();
		let program = argv.remove(0);
		Command::new(program)
			.args(argv)
			.args(extra)
			.output()
			.expect("podman runs")
	}

	fn must(&self, args: &[&str]) -> String {
		let out = self.cli(args);
		assert!(
			out.status.success(),
			"podman {args:?}: {}",
			String::from_utf8_lossy(&out.stderr)
		);
		String::from_utf8_lossy(&out.stdout).trim().to_owned()
	}

	/// Runs `script` in a container; whether it succeeded and how long it took.
	fn exec(&self, container: &str, script: &str) -> (bool, Duration, String) {
		let started = Instant::now();
		let out = self.cli(&["exec", container, "sh", "-c", script]);
		(
			out.status.success(),
			started.elapsed(),
			String::from_utf8_lossy(&out.stdout).trim().to_owned(),
		)
	}

	fn connect(&self, container: &str, host: &str, port: u16) -> (bool, Duration) {
		let (open, took, _) = self.exec(container, &format!("nc -w3 -z {host} {port}"));
		(open, took)
	}

	fn table(&self, nft: &str) -> String {
		let mut argv = self.args();
		let program = argv.remove(0);
		let out = Command::new(program)
			.args(argv)
			.args([
				"unshare",
				"--rootless-netns",
				nft,
				"list",
				"table",
				"inet",
				"podkit_egress",
			])
			.output()
			.expect("podman runs");
		String::from_utf8_lossy(&out.stdout).into_owned()
	}
}

impl Drop for Private {
	fn drop(&mut self) {
		let _ = self.cli(&["rm", "-f", "-a", "-t", "0"]);
		let _ = self.service.kill();
		let _ = self.service.wait();
		let _ = self.cli(&["system", "reset", "-f"]);
		let _ = self.cli(&["unshare", "rm", "-rf", &self.dir.display().to_string()]);
		let _ = std::fs::remove_dir_all(&self.dir);
	}
}

/// A host port that accepts and drops connections, for containers to reach.
fn listener() -> (u16, TcpListener) {
	let l = TcpListener::bind("0.0.0.0:0").unwrap();
	let port = l.local_addr().unwrap().port();
	let accept = l.try_clone().unwrap();
	std::thread::spawn(move || {
		for stream in accept.incoming().flatten() {
			// Hold the connection open and read until the peer is gone.
			std::thread::spawn(move || {
				let mut stream = stream;
				let mut buf = [0u8; 256];
				while std::io::Read::read(&mut stream, &mut buf).is_ok_and(|n| n > 0) {}
			});
		}
	});
	(port, l)
}

fn rules(ports: &[u16], cidrs: &[&str]) -> EgressRules {
	EgressRules {
		blocked_ports: ports.to_vec(),
		blocked_cidrs: cidrs.iter().map(|c| (*c).to_owned()).collect(),
		max_connections: 0,
		new_per_second: 0,
	}
}

#[allow(
	clippy::unnecessary_wraps,
	reason = "the shape ContainerSpec::egress wants"
)]
fn limited(rules: EgressRules) -> Option<Egress> {
	Some(Egress {
		required: true,
		rules,
	})
}

fn spec(name: &str, network: &str, egress: Option<Egress>) -> ContainerSpec {
	ContainerSpec {
		name: name.to_owned(),
		image: IMAGE.to_owned(),
		command: Some(vec!["sleep".to_owned(), "3600".to_owned()]),
		network: network.to_owned(),
		egress,
		..Default::default()
	}
}

async fn run(podman: &Podman, spec: ContainerSpec) {
	let name = spec.name.clone();
	podman.create_container(spec).await.expect("create");
	podman.start(&name).await.expect("start");
}

/// The packets a counter line of the table has seen, by a part of the rule.
fn packets(table: &str, rule: &str) -> u64 {
	table
		.lines()
		.find(|l| l.contains(rule) && l.contains("counter packets"))
		.and_then(|l| l.split("counter packets ").nth(1))
		.and_then(|rest| rest.split_whitespace().next())
		.and_then(|n| n.parse().ok())
		.unwrap_or_else(|| panic!("no counter for {rule:?} in:\n{table}"))
}

fn lan_address() -> Option<String> {
	let out = Command::new("ip")
		.args(["-4", "route", "get", "1.1.1.1"])
		.output()
		.ok()?;
	let text = String::from_utf8_lossy(&out.stdout).into_owned();
	text.split_whitespace()
		.skip_while(|w| *w != "src")
		.nth(1)
		.map(str::to_owned)
}

#[tokio::test]
#[ignore = "needs a private rootless Podman, nft and the network"]
#[allow(clippy::too_many_lines, reason = "one scenario, told in order")]
async fn egress_live_limited_networks_are_limited_and_nothing_else_is() {
	let dir = std::env::temp_dir().join(format!("podkit-egress-live-{}", std::process::id()));
	std::fs::create_dir_all(dir.join("run")).unwrap();
	let socket = dir.join("podman.sock");
	let mut private = Private {
		dir: dir.clone(),
		service: Command::new("true").spawn().unwrap(),
	};
	let argv = private.args();
	private.service = Command::new(&argv[0])
		.args(&argv[1..])
		.args(["system", "service", "--time", "0"])
		.arg(format!("unix://{}", socket.display()))
		.stdout(Stdio::null())
		.stderr(Stdio::null())
		.spawn()
		.expect("podman system service");
	for _ in 0..100 {
		if socket.exists() {
			break;
		}
		tokio::time::sleep(Duration::from_millis(100)).await;
	}
	private.must(&["pull", "-q", IMAGE]);

	let nft = std::env::var("PODKIT_NFT").unwrap_or_else(|_| "nft".to_owned());
	let tools = Tools {
		podman: argv,
		nft: vec![nft.clone()],
	};
	egress::install(&dir, Some(true), tools).await;
	let podman = Podman::connect(&socket.display().to_string()).unwrap();
	for network in ["lim", "lim2", "unl", "helper", "shared"] {
		podman.create_network(network, false).await.unwrap();
	}
	private.must(&["network", "create", "--ipv6", "lim6"]);

	let (open_port, _keep_open) = listener();
	let (blocked_port, _keep_blocked) = listener();
	assert_eq!(
		egress::status(&podman).await.state,
		EgressState::Idle,
		"the tools are there and nothing is limited yet"
	);

	// Ports: the blocked one is refused at once, the other one works, and a container of a
	// network that is not limited is not touched.
	let ports_only = rules(&[blocked_port], &[]);
	run(&podman, spec("c-lim", "lim", limited(ports_only.clone()))).await;
	run(&podman, spec("c-unl", "unl", None)).await;
	let status = egress::status(&podman).await;
	assert_eq!(status.state, EgressState::Enforced, "{status:?}");
	assert_eq!(status.containers, ["c-lim"]);
	assert!(
		private.connect("c-lim", HOST, open_port).0,
		"another port works"
	);
	let (open, took) = private.connect("c-lim", HOST, blocked_port);
	assert!(
		!open && took < QUICK,
		"the blocked port is refused at once: {took:?}"
	);
	assert!(
		private.connect("c-unl", HOST, blocked_port).0,
		"a container of an unlimited network reaches it"
	);

	// A container with a runtime class is admitted and limited the same way.
	outbound::install_ring_provider();
	let name = "c-class";
	podman
		.create_in_class(ClassSpec {
			container: spec(name, "lim", limited(ports_only.clone())),
			runtime: std::env::var("PODKIT_TEST_RUNTIME").unwrap_or_else(|_| "crun".to_owned()),
			..Default::default()
		})
		.await
		.expect("create in class");
	podman.start(name).await.expect("start");
	assert!(private.connect(name, HOST, open_port).0);
	let (open, took) = private.connect(name, HOST, blocked_port);
	assert!(
		!open && took < QUICK,
		"the blocked port is refused for a class container: {took:?}"
	);
	assert_eq!(egress::status(&podman).await.containers, [name, "c-lim"]);
	podman.remove(name).await.unwrap();

	// The start window: a container of a limited network that was running, and talking to a
	// blocked port, before its address was in the table. Loading the table cuts that
	// connection (the flow is not waved through as `established`) and its counter moves.
	private.must(&[
		"run",
		"-d",
		"--name",
		"c-window",
		"--network",
		"lim",
		"--label",
		"podkit.egress=limited",
		IMAGE,
		"sh",
		"-c",
		&format!(
			"(while true; do echo x; sleep 1; done) | nc {HOST} {blocked_port}; touch /tmp/cut; sleep 600"
		),
	]);
	tokio::time::sleep(Duration::from_secs(3)).await;
	assert!(
		!private.exec("c-window", "test -e /tmp/cut").0,
		"before the table lists it, the connection to the blocked port is up"
	);
	let port_rule = format!("tcp dport {blocked_port} counter packets");
	egress::reconcile(&podman).await;
	let mut cut = false;
	for _ in 0..40 {
		if private.exec("c-window", "test -e /tmp/cut").0 {
			cut = true;
			break;
		}
		tokio::time::sleep(Duration::from_millis(250)).await;
	}
	assert!(cut, "the connection opened before the load is cut by it");
	assert!(
		packets(&private.table(&nft), &port_rule) > 0,
		"the reloaded table's counter for the blocked port moved"
	);
	podman.remove("c-window").await.unwrap();

	// New rules arrive without a restart: the host mapping (link-local) is now refused too.
	let defaults = rules(
		&[blocked_port],
		&[
			"169.254.0.0/16",
			"fe80::/10",
			"10.0.0.0/8",
			"172.16.0.0/12",
			"192.168.0.0/16",
			"100.64.0.0/10",
			"fc00::/7",
		],
	);
	egress::set_rules(
		&podman,
		&Egress {
			required: true,
			rules: defaults.clone(),
		},
	)
	.await
	.unwrap();
	let (open, took) = private.connect("c-lim", HOST, open_port);
	assert!(
		!open && took < QUICK,
		"the host mapping is refused: {took:?}"
	);
	assert!(private.connect("c-unl", HOST, open_port).0);

	// A private address that is not one of this server's networks, and the host's own address.
	let table = private.table(&nft);
	let before = packets(&table, "ip daddr { 10.0.0.0/8");
	let (open, took) = private.connect("c-lim", "10.200.0.5", 80);
	assert!(
		!open && took < QUICK,
		"a private address is refused: {took:?}"
	);
	let after = packets(&private.table(&nft), "ip daddr { 10.0.0.0/8");
	assert!(
		after > before,
		"the range's counter moved: {before} -> {after}"
	);
	if let Some(lan) = lan_address() {
		assert!(
			!private.connect("c-lim", &lan, open_port).0,
			"the host's own address does not reach the host's services"
		);
	}

	// Two limited networks that are not attached to each other stay apart although both
	// subnets are in the allowed set; a container on both reaches each of them.
	run(&podman, spec("c-lim2", "lim2", limited(defaults.clone()))).await;
	let mut both = spec("c-both", "lim", limited(defaults.clone()));
	both.extra_networks = vec![("lim2".to_owned(), Vec::new())];
	run(&podman, both).await;
	for c in ["c-lim2", "c-both"] {
		private.must(&["exec", "-d", c, "sh", "-c", "nc -lk -p 9000 -e echo hi"]);
	}
	let ip_of = |container: &str, network: &str| {
		private.must(&[
			"inspect",
			container,
			"--format",
			&format!("{{{{(index .NetworkSettings.Networks \"{network}\").IPAddress}}}}"),
		])
	};
	let lim2_ip = ip_of("c-lim2", "lim2");
	assert!(
		private.connect("c-lim2", &lim2_ip, 9000).0,
		"the listener is up (same network)"
	);
	assert!(
		!private.connect("c-lim", &lim2_ip, 9000).0,
		"networks not attached to each other stay unreachable from each other"
	);
	assert!(
		private.connect("c-lim", &ip_of("c-both", "lim"), 9000).0,
		"a container on two networks answers on the first"
	);
	assert!(
		private.connect("c-lim2", &ip_of("c-both", "lim2"), 9000).0,
		"and on the second"
	);

	// A container of the proxy's kind sits on a limited container's bridge, and also joins one
	// network more: it is not limited, whichever of its networks its traffic leaves by.
	run(&podman, spec("c-same", "lim", None)).await;
	assert!(
		private.connect("c-same", HOST, blocked_port).0,
		"an unlimited container on the bridge of a limited one is not limited"
	);
	let mut proxy = spec("c-helper", "helper", None);
	proxy.extra_networks = vec![("lim".to_owned(), Vec::new())];
	run(&podman, proxy).await;
	assert!(
		private.connect("c-helper", HOST, blocked_port).0,
		"a helper with a limited network second is not limited"
	);
	// A limited container on a network that other containers share is limited alone.
	run(
		&podman,
		spec("c-shared-lim", "shared", limited(defaults.clone())),
	)
	.await;
	run(&podman, spec("c-shared-other", "shared", None)).await;
	assert!(!private.connect("c-shared-lim", HOST, blocked_port).0);
	assert!(private.connect("c-shared-other", HOST, blocked_port).0);
	let status = egress::status(&podman).await;
	assert_eq!(
		status.containers,
		["c-both", "c-lim", "c-lim2", "c-shared-lim"],
		"only the limited containers are listed"
	);

	// IPv6: the range is refused. Its counter moves when a packet to it reaches the chain.
	run(&podman, spec("c-six", "lim6", limited(defaults.clone()))).await;
	assert_eq!(egress::status(&podman).await.state, EgressState::Enforced);
	let table = private.table(&nft);
	assert!(
		table.contains("ip6 daddr { fc00::/7, fe80::/10 } counter packets"),
		"the IPv6 rule is in force:\n{table}"
	);
	let before = packets(&table, "ip6 daddr { fc00::/7, fe80::/10 }");
	let (open, _) = private.connect("c-six", "fdf0:1::5", 80);
	assert!(!open);
	let after = packets(&private.table(&nft), "ip6 daddr { fc00::/7, fe80::/10 }");
	assert!(
		after > before,
		"an IPv6 packet to a unique local address was refused: {before} -> {after}"
	);

	// Every container stops, the network namespace goes with them, and the next start brings
	// the limits back before it returns.
	private.must(&["rm", "-f", "-a", "-t", "0"]);
	for network in ["lim", "lim2", "unl", "helper", "shared"] {
		podman.create_network(network, false).await.ok();
	}
	assert!(
		!private.table(&nft).contains("podkit_egress"),
		"the table went with the namespace"
	);
	run(&podman, spec("c-again", "lim", limited(defaults.clone()))).await;
	assert!(
		private.table(&nft).contains("podkit-egress:"),
		"the start loaded the table again"
	);
	let (open, took) = private.connect("c-again", HOST, blocked_port);
	assert!(
		!open && took < QUICK,
		"refused again after the restart: {took:?}"
	);
	assert_eq!(egress::status(&podman).await.state, EgressState::Enforced);

	// With no limited container left there is nothing to limit and the table goes.
	podman.remove("c-again").await.unwrap();
	egress::reconcile(&podman).await;
	assert_eq!(egress::status(&podman).await.state, EgressState::Idle);
	assert!(!private.table(&nft).contains("podkit-egress:"));
}
