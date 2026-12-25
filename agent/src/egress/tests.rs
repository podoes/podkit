use std::os::unix::fs::PermissionsExt as _;

use super::*;

const NETWORKS: &str = r#"[
		{"name":"podkit","driver":"bridge","network_interface":"podman1",
		 "subnets":[{"subnet":"10.89.0.0/24","gateway":"10.89.0.1"}]},
		{"name":"podkit-env-7","driver":"bridge","network_interface":"podman3",
		 "subnets":[{"subnet":"10.89.2.0/24","gateway":"10.89.2.1"},
		            {"subnet":"fd00:1::/64","gateway":"fd00:1::1"}]},
		{"name":"host-side","driver":"macvlan","network_interface":"eth9",
		 "subnets":[{"subnet":"192.168.77.0/24"}]}
	]"#;

fn rules() -> EgressRules {
	EgressRules {
		blocked_ports: vec![25, 3333],
		blocked_cidrs: vec!["169.254.0.0/16".to_owned(), "fc00::/7".to_owned()],
		max_connections: 0,
		new_per_second: 0,
	}
}

fn limited(required: bool) -> Egress {
	Egress {
		required,
		rules: rules(),
	}
}

fn layout() -> Layout {
	let (subnets4, subnets6) = subnets_from(NETWORKS).unwrap();
	Layout {
		names: vec!["podkit-app-1-2".to_owned()],
		limited4: vec!["10.89.2.5".to_owned(), "10.89.2.9".to_owned()],
		limited6: vec!["fd00:1::5".to_owned()],
		subnets4,
		subnets6,
		sandboxes: Vec::new(),
	}
}

fn marker_free(script: &str) -> String {
	let re = regex::Regex::new(r"podkit-egress:[0-9a-f]{16}").unwrap();
	re.replace_all(script, "MARK").into_owned()
}

#[test]
fn the_subnets_are_the_bridge_networks_split_by_family() {
	assert_eq!(
		subnets_from(NETWORKS).unwrap(),
		(
			vec!["10.89.0.0/24".to_owned(), "10.89.2.0/24".to_owned()],
			vec!["fd00:1::/64".to_owned()]
		),
		"a macvlan network is not a bridge and is not listed"
	);
}

#[test]
fn the_script_names_the_limited_addresses_the_podman_subnets_and_the_blocked_things() {
	let script = marker_free(&render(&rules().normalized().unwrap(), &layout()).script);
	assert_eq!(
		script,
		r#"add table inet podkit_egress
delete table inet podkit_egress
table inet podkit_egress {
	set limited4 { type ipv4_addr; elements = { 10.89.2.5, 10.89.2.9 }; }
	set limited6 { type ipv6_addr; elements = { fd00:1::5 }; }
	chain input {
		type filter hook input priority -10; policy accept;
		ip saddr != @limited4 accept comment "MARK"
		ip6 saddr != @limited6 accept
		ct direction reply accept
		ct state related accept
		meta l4proto { tcp, udp } th dport 53 accept
		meta l4proto { icmp, ipv6-icmp } accept
		meta l4proto tcp counter reject with tcp reset
		counter reject
	}
	chain forward {
		type filter hook forward priority -10; policy accept;
		ip saddr != @limited4 accept
		ip6 saddr != @limited6 accept
		ct direction reply accept
		ct state related accept
		ct state invalid drop
		ip daddr { 10.89.0.0/24, 10.89.2.0/24 } accept
		ip6 daddr { fd00:1::/64 } accept
		ip daddr { 169.254.0.0/16 } meta l4proto tcp counter reject with tcp reset
		ip daddr { 169.254.0.0/16 } counter reject with icmp type admin-prohibited
		ip6 daddr { fc00::/7 } meta l4proto tcp counter reject with tcp reset
		ip6 daddr { fc00::/7 } counter reject with icmpv6 type admin-prohibited
		tcp dport { 25, 3333 } counter reject with tcp reset
		udp dport { 25, 3333 } counter reject with icmpx type port-unreachable
	}
}
"#
	);
}

#[test]
fn connection_ceilings_add_tracking_sets_and_rules_for_both_families() {
	let script = render(
		&EgressRules {
			max_connections: 500,
			new_per_second: 50,
			..EgressRules::default()
		},
		&layout(),
	)
	.script;
	for line in [
		"set conn_ip { type ipv4_addr; flags dynamic; size 65536; }",
		"set rate_ip6 { type ipv6_addr; flags dynamic; size 65536; }",
		"meta l4proto tcp ct state new add @conn_ip { ip saddr ct count over 500 } counter reject with tcp reset",
		"meta l4proto != tcp ct state new add @conn_ip6 { ip6 saddr ct count over 500 } counter drop",
		"meta l4proto tcp ct state new add @rate_ip { ip saddr limit rate over 50/second burst 50 packets } counter reject with tcp reset",
	] {
		assert!(script.contains(line), "{line}\n{script}");
	}
	let none = render(&EgressRules::default(), &layout()).script;
	assert!(
		!none.contains("set conn_") && !none.contains("dport {"),
		"{none}"
	);
}

#[test]
fn an_open_sandboxes_network_is_refused_private_addresses_and_the_server() {
	let listed = r#"[{"name":"podkit-sbx-7","driver":"bridge",
			"subnets":[{"subnet":"10.89.7.0/24","gateway":"10.89.7.1"}]},
			{"name":"podkit-sbx-8","driver":"bridge",
			"subnets":[{"subnet":"10.89.8.0/24","gateway":"10.89.8.1"}]}]"#;
	// Only what was admitted as a sandbox: a network somebody else named is not one.
	let names = BTreeSet::from(["podkit-sbx-7".to_owned()]);
	let layout = Layout {
		sandboxes: sandbox_nets(listed, &names).unwrap(),
		..layout()
	};
	let script = render(&EgressRules::default(), &layout).script;
	for line in [
		"ip saddr 10.89.7.0/24 ip daddr 10.89.7.1 meta l4proto { tcp, udp } th dport 53 accept",
		"ip saddr 10.89.7.0/24 counter reject\n",
		"ip saddr 10.89.7.0/24 ip daddr { 0.0.0.0/8, 10.0.0.0/8, 100.64.0.0/10, 127.0.0.0/8, 169.254.0.0/16, 172.16.0.0/12, 192.0.0.0/24, 192.168.0.0/16, 198.18.0.0/15, 224.0.0.0/3 } counter reject",
		"ip saddr 10.89.7.0/24 ip daddr { 10.89.0.0/24, 10.89.2.0/24 } counter reject",
	] {
		assert!(script.contains(line), "{line}\n{script}");
	}
	assert!(!script.contains("10.89.8."), "{script}");
	// Ahead of the accepts of the containers that are not limited.
	assert!(
		script.find("ip saddr 10.89.7.0/24 ip daddr {").unwrap()
			< script.find("ip saddr != @limited4 accept\n").unwrap(),
		"{script}"
	);
}

#[test]
fn the_marker_changes_with_the_script_it_stands_for() {
	let a = render(&rules(), &layout());
	let mut other = rules();
	other.blocked_ports.push(14444);
	assert_ne!(a.marker, render(&other, &layout()).marker);
	let mut moved = layout();
	moved.limited4.push("10.89.2.10".to_owned());
	assert_ne!(a.marker, render(&rules(), &moved).marker);
	assert!(a.marker.starts_with(MARKER_PREFIX));
	assert!(a.script.contains(&a.marker));
}

/// An agent whose `podman` and `nft` are scripts: `nft -f -` keeps the script it is given
/// and `nft list table` prints it, as long as the file is there (a lost network namespace
/// is the file removed).
struct Fake {
	dir: tempfile::TempDir,
	enforcer: Enforcer,
}

impl Fake {
	async fn new(rootless: bool, with_nft: bool) -> Self {
		let dir = tempfile::tempdir().unwrap();
		let d = dir.path().display();
		std::fs::write(dir.path().join("networks.json"), NETWORKS).unwrap();
		let script = |name: &str, body: &str| {
			let path = dir.path().join(name);
			std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
			std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
			path
		};
		let podman = script(
			"podman",
			&format!(
				r#"case "$1" in
--version) echo podman 6;;
network) cat {d}/networks.json;;
unshare) shift 2; exec "$@";;
esac"#
			),
		);
		let nft = if with_nft {
			script(
				"nft",
				&format!(
					r#"case "$1" in
--version) echo nft 1;;
-f) if mkdir {d}/busy 2>/dev/null; then sleep 0.0$(( $$ % 9 )); cat > {d}/loaded.nft; rmdir {d}/busy; else touch {d}/overlap; cat > /dev/null; fi;;
list) sleep 0.0$(( $$ % 9 )); cat {d}/loaded.nft;;
esac"#
				),
			)
		} else {
			dir.path().join("missing-nft")
		};
		let tools = Tools {
			// Through `sh`: a script that was just written is never exec'd, which would
			// fail with ETXTBSY while another thread's fork still holds its write fd.
			podman: vec!["sh".to_owned(), podman.display().to_string()],
			nft: vec!["sh".to_owned(), nft.display().to_string()],
		};
		let mut enforcer = load(dir.path(), Some(rootless), tools).await;
		if !rootless {
			enforcer.backend = Some(Backend::Host);
		}
		Self { dir, enforcer }
	}

	fn loaded(&self) -> String {
		std::fs::read_to_string(self.dir.path().join("loaded.nft")).unwrap_or_default()
	}

	fn lose_the_table(&self) {
		let _ = std::fs::remove_file(self.dir.path().join("loaded.nft"));
	}

	async fn status(&self, layout: Layout) -> EgressStatus {
		self.enforcer.status_for(Ok(layout)).await
	}
}

#[tokio::test]
async fn a_server_with_the_tools_is_idle_then_enforced_and_notices_a_lost_table() {
	let fake = Fake::new(true, true).await;
	let e = &fake.enforcer;
	assert_eq!(
		fake.status(Layout::default()).await.state,
		EgressState::Idle
	);
	e.limit(&limited(true), "c1").await.unwrap();
	assert_eq!(
		fake.status(layout()).await.state,
		EgressState::NotEnforced,
		"a limited container runs and nothing is loaded yet"
	);
	e.apply_layout(&layout()).await.unwrap();
	let status = fake.status(layout()).await;
	assert_eq!(status.state, EgressState::Enforced);
	assert_eq!(status.backend, "rootless nft");
	assert_eq!(status.containers, ["podkit-app-1-2"]);
	assert_eq!(status.rules, Some(rules().normalized().unwrap()));
	assert!(status.required);
	assert!(
		fake.loaded()
			.contains("elements = { 10.89.2.5, 10.89.2.9 }"),
		"{}",
		fake.loaded()
	);

	fake.lose_the_table();
	let status = fake.status(layout()).await;
	assert_eq!(status.state, EgressState::NotEnforced);
	assert_eq!(status.reason.as_deref(), Some("the table is not in force"));
	e.apply_layout(&layout()).await.unwrap();
	assert_eq!(fake.status(layout()).await.state, EgressState::Enforced);

	let mut grown = layout();
	grown.limited4.push("10.89.2.77".to_owned());
	assert_eq!(
		fake.status(grown).await.state,
		EgressState::NotEnforced,
		"a new limited container is not in the table in force"
	);

	e.apply_layout(&Layout::default()).await.unwrap();
	assert_eq!(
		fake.status(Layout::default()).await.state,
		EgressState::Idle
	);
	assert!(fake.loaded().contains("delete table inet podkit_egress"));
}

fn executable(dir: &Path, name: &str) -> PathBuf {
	let path = dir.join(name);
	std::fs::write(&path, "#!/bin/sh\n").unwrap();
	std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
	path
}

#[test]
fn nft_and_podman_are_found_in_the_system_directories_when_the_path_lacks_them() {
	let root = tempfile::tempdir().unwrap();
	let (bin, sbin, other) = (
		root.path().join("bin"),
		root.path().join("sbin"),
		root.path().join("other"),
	);
	for d in [&bin, &sbin, &other] {
		std::fs::create_dir(d).unwrap();
	}
	let nft = executable(&sbin, "nft");
	let podman = executable(&bin, "podman");
	executable(&other, "podman");
	let path = std::env::join_paths([&bin]).unwrap();
	let system = [sbin.to_str().unwrap()];
	let tools = Tools::resolve(|_| None, Some(&path), &system);
	assert_eq!(tools.nft, [nft.display().to_string()]);
	assert_eq!(
		tools.podman,
		[podman.display().to_string()],
		"the path comes before the system directories"
	);

	let own = |key: &str| (key == "PODKIT_NFT").then(|| "/opt/nft".to_owned());
	assert_eq!(Tools::resolve(own, Some(&path), &system).nft, ["/opt/nft"]);
	let empty = |key: &str| (key == "PODKIT_NFT").then(String::new);
	assert_eq!(
		Tools::resolve(empty, Some(&path), &system).nft,
		[nft.display().to_string()],
		"an empty override is no override"
	);

	let tools = Tools::resolve(|_| None, Some(&path), &[]);
	assert_eq!(
		tools.nft,
		["nft"],
		"not found: the bare name, which fails by name"
	);
}

#[test]
fn a_file_that_is_not_executable_or_a_relative_directory_is_not_a_tool() {
	let root = tempfile::tempdir().unwrap();
	std::fs::write(root.path().join("nft"), "").unwrap();
	std::fs::create_dir(root.path().join("podman")).unwrap();
	let system = [root.path().to_str().unwrap()];
	let tools = Tools::resolve(|_| None, Some(std::ffi::OsStr::new(".")), &system);
	assert_eq!(tools.nft, ["nft"]);
	assert_eq!(tools.podman, ["podman"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_server_with_something_limited_is_judged_on_its_tools() {
	for with_nft in [true, false] {
		let fake = Fake::new(true, with_nft).await;
		let containers = Arc::new(std::sync::Mutex::new(Vec::new()));
		let podman = fake_podman(fake.dir.path(), containers.clone());
		let e = &fake.enforcer;
		let status = e.status(&podman).await;
		assert_eq!(
			status.state,
			EgressState::Idle,
			"nothing limited, nft {with_nft}"
		);
		assert_eq!(status.reason, None);

		{
			let mut inner = e.inner.lock().await;
			inner.saved.rules = Some(rules().normalized().unwrap());
			inner.saved.required = true;
		}
		assert_eq!(
			e.status(&podman).await.state,
			EgressState::Idle,
			"rules saved and nothing limited, nft {with_nft}"
		);

		e.limit(&limited(false), "c1").await.unwrap();
		containers
			.lock()
			.unwrap()
			.push(("c1".to_owned(), "10.89.2.5".to_owned()));
		let status = e.status(&podman).await;
		assert_eq!(
			status.state,
			EgressState::NotEnforced,
			"limited, nft {with_nft}"
		);
		if with_nft {
			assert_eq!(status.reason.as_deref(), Some("the table is not in force"));
			e.apply(&podman).await.unwrap();
			assert_eq!(e.status(&podman).await.state, EgressState::Enforced);
		} else {
			assert!(status.reason.unwrap().contains("PODKIT_NFT"));
		}
	}
}

#[tokio::test]
async fn without_nft_a_required_policy_refuses_and_the_status_says_why() {
	let fake = Fake::new(true, false).await;
	let e = &fake.enforcer;
	let containers = Arc::new(std::sync::Mutex::new(Vec::new()));
	let podman = fake_podman(fake.dir.path(), containers);
	assert_eq!(
		e.status(&podman).await.state,
		EgressState::Idle,
		"before anyone was refused nothing is limited"
	);
	let refusal = e.limit(&limited(true), "c1").await.unwrap_err();
	assert!(refusal.contains("not installed"), "{refusal}");
	let status = e.status(&podman).await;
	assert_eq!(
		status.state,
		EgressState::NotEnforced,
		"a refused deploy is not a green badge"
	);
	assert!(status.reason.unwrap().contains("PODKIT_NFT"));

	e.inner.lock().await.refused = Some((
		refusal.clone(),
		Instant::now()
			.checked_sub(REFUSAL_MEMORY + Duration::from_secs(1))
			.expect("the machine has been up for ten minutes"),
	));
	assert_eq!(
		e.status(&podman).await.state,
		EgressState::Idle,
		"an old refusal is forgotten"
	);
	e.limit(&limited(true), "c1").await.unwrap_err();

	e.limit(&limited(false), "c1")
		.await
		.expect("best effort starts the container");
	assert_eq!(
		e.inner.lock().await.saved.rules,
		None,
		"nothing is promised"
	);
}

#[tokio::test]
async fn a_limited_container_that_starts_after_a_refusal_clears_it() {
	let fake = Fake::new(true, true).await;
	let e = &fake.enforcer;
	let containers = Arc::new(std::sync::Mutex::new(Vec::new()));
	let podman = fake_podman(fake.dir.path(), containers);
	e.inner.lock().await.refused = Some(("nft is gone".to_owned(), Instant::now()));
	assert_eq!(e.status(&podman).await.state, EgressState::NotEnforced);
	e.limit(&limited(true), "c1").await.unwrap();
	assert_eq!(e.inner.lock().await.refused, None);
	e.forget("c1").await;
	assert_eq!(e.status(&podman).await.state, EgressState::Idle);
}

#[tokio::test]
async fn rootful_podman_needs_the_agent_to_be_root() {
	let dir = tempfile::tempdir().unwrap();
	let enforcer = load(dir.path(), Some(false), Tools::detect()).await;
	if is_root() {
		assert_eq!(enforcer.backend, Some(Backend::Host));
	} else {
		assert_eq!(enforcer.backend, None);
		let refusal = enforcer.limit(&limited(true), "c1").await.unwrap_err();
		assert!(refusal.contains("run the agent as root"), "{refusal}");
	}
	let unknown = load(dir.path(), None, Tools::detect()).await;
	assert!(unknown.limit(&limited(true), "c1").await.is_err());
}

#[tokio::test]
async fn the_policy_survives_a_restart() {
	let fake = Fake::new(true, true).await;
	fake.enforcer.limit(&limited(true), "c1").await.unwrap();
	let again = load(fake.dir.path(), Some(true), fake.enforcer.tools.clone()).await;
	let saved = again.inner.lock().await.saved.clone();
	assert!(saved.required);
	assert_eq!(saved.rules, Some(rules().normalized().unwrap()));
}

#[tokio::test]
async fn rules_that_are_not_rules_are_refused_before_anything_is_recorded() {
	let fake = Fake::new(true, true).await;
	for bad in [
		EgressRules {
			blocked_ports: vec![0],
			..rules()
		},
		EgressRules {
			blocked_cidrs: vec!["10.0.0.0/99".to_owned()],
			..rules()
		},
	] {
		let egress = Egress {
			required: true,
			rules: bad,
		};
		assert!(fake.enforcer.limit(&egress, "c1").await.is_err());
	}
	assert_eq!(fake.enforcer.inner.lock().await.saved.rules, None);
}

/// A Podman API on a unix socket that lists `containers` (name, address) and fails every
/// other call, the way a Podman that cannot inspect does.
fn fake_podman(dir: &Path, containers: Arc<std::sync::Mutex<Vec<(String, String)>>>) -> Podman {
	let socket = dir.join("podman.sock");
	let listener = tokio::net::UnixListener::bind(&socket).unwrap();
	let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
		let containers = containers.clone();
		async move {
			if !uri.path().ends_with("/containers/json") {
				return (
					axum::http::StatusCode::INTERNAL_SERVER_ERROR,
					"no".to_owned(),
				);
			}
			let list: Vec<serde_json::Value> = containers
				.lock()
				.unwrap()
				.iter()
				.map(|(name, ip)| {
					serde_json::json!({
						"Id": name, "Names": [format!("/{name}")],
						"NetworkSettings": { "Networks": { "n": { "IPAddress": ip } } },
					})
				})
				.collect();
			(
				axum::http::StatusCode::OK,
				serde_json::Value::Array(list).to_string(),
			)
		}
	});
	tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	Podman::connect(&socket.display().to_string()).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sixteen_starts_at_once_all_succeed_and_the_last_table_holds_every_address() {
	let fake = Arc::new(Fake::new(true, true).await);
	let containers = Arc::new(std::sync::Mutex::new(Vec::new()));
	let podman = fake_podman(fake.dir.path(), containers.clone());
	let mut tasks = Vec::new();
	for n in 0..16 {
		let (fake, podman, containers) = (fake.clone(), podman.clone(), containers.clone());
		tasks.push(tokio::spawn(async move {
			let name = format!("c{n}");
			fake.enforcer.limit(&limited(true), &name).await.unwrap();
			containers
				.lock()
				.unwrap()
				.push((name.clone(), format!("10.89.2.{}", n + 10)));
			fake.enforcer.after_start(&podman, &name).await
		}));
	}
	for task in tasks {
		task.await
			.unwrap()
			.expect("a healthy start is never refused");
	}
	assert!(
		!fake.dir.path().join("overlap").exists(),
		"two loads ran at the same time"
	);
	let table = fake.loaded();
	for n in 0..16 {
		assert!(
			table.contains(&format!("10.89.2.{}", n + 10)),
			"{n}: {table}"
		);
	}
	let status = fake.enforcer.status(&podman).await;
	assert_eq!(status.state, EgressState::Enforced);
	assert_eq!(status.containers.len(), 16);
}

#[tokio::test]
async fn a_limited_container_whose_address_cannot_be_read_is_refused_under_required() {
	let fake = Fake::new(true, true).await;
	let dir = tempfile::tempdir().unwrap();
	let gone = fake_podman_failing(dir.path());
	fake.enforcer.limit(&limited(true), "c1").await.unwrap();
	let refusal = fake.enforcer.after_start(&gone, "c1").await.unwrap_err();
	assert!(refusal.contains("could not be applied"), "{refusal}");
	assert_eq!(fake.loaded(), "", "nothing was loaded on a guess");

	fake.enforcer.limit(&limited(false), "c2").await.unwrap();
	fake.enforcer
		.after_start(&gone, "c2")
		.await
		.expect("best effort starts it");
	let status = fake.enforcer.status_for(Err("x".to_owned())).await;
	assert_eq!(status.state, EgressState::NotEnforced);
}

#[tokio::test]
async fn a_start_of_an_unknown_container_is_never_refused_because_podman_failed() {
	for required in [true, false] {
		let fake = Fake::new(true, true).await;
		fake.enforcer.limit(&limited(required), "c1").await.unwrap();
		let dir = tempfile::tempdir().unwrap();
		let (podman, _) = counting_podman(dir.path(), 500);
		for name in ["traefik", "podgate", "podkit-cloudflared", "podkit-probe-7"] {
			fake.enforcer
				.after_start(&podman, name)
				.await
				.unwrap_or_else(|e| panic!("{name} (required: {required}): {e}"));
		}
		assert_eq!(fake.loaded(), "", "no table change on a guess");
	}
}

#[tokio::test]
async fn a_limited_container_is_known_after_an_agent_restart_and_fails_closed() {
	for required in [true, false] {
		let fake = Fake::new(true, true).await;
		fake.enforcer.limit(&limited(required), "c1").await.unwrap();
		// The agent restarts: fresh memory, the state read from its file.
		let again = load(fake.dir.path(), Some(true), fake.enforcer.tools.clone()).await;
		let dir = tempfile::tempdir().unwrap();
		let (podman, _) = counting_podman(dir.path(), 500);
		let result = again.after_start(&podman, "c1").await;
		if required {
			let refusal = result.unwrap_err();
			assert!(refusal.contains("could not be applied"), "{refusal}");
		} else {
			result.expect("best effort starts it");
			let status = again.status_for(Err("podman is down".to_owned())).await;
			assert_eq!(status.state, EgressState::NotEnforced);
		}
		assert_eq!(fake.loaded(), "");
	}
}

#[tokio::test]
async fn the_names_of_limited_containers_round_trip_and_go_when_the_container_does() {
	let fake = Fake::new(true, true).await;
	for name in ["c1", "c2"] {
		fake.enforcer.limit(&limited(true), name).await.unwrap();
	}
	let saved = |dir: &Path| -> Saved {
		serde_json::from_slice(&std::fs::read(dir.join("egress.json")).unwrap()).unwrap()
	};
	assert_eq!(
		saved(fake.dir.path()).limited,
		BTreeSet::from(["c1".to_owned(), "c2".to_owned()])
	);
	let again = load(fake.dir.path(), Some(true), fake.enforcer.tools.clone()).await;
	assert_eq!(again.inner.lock().await.saved.limited.len(), 2);

	fake.enforcer.forget("c2").await;
	assert_eq!(
		saved(fake.dir.path()).limited,
		BTreeSet::from(["c1".to_owned()]),
		"a removal drops the name"
	);
	let socket_dir = tempfile::tempdir().unwrap();
	let containers = Arc::new(std::sync::Mutex::new(vec![(
		"c1".to_owned(),
		"10.89.2.5".to_owned(),
	)]));
	let podman = fake_podman(socket_dir.path(), containers);
	// A sweep drops the name of a container that is gone: only c1 exists.
	fake.enforcer
		.inner
		.lock()
		.await
		.saved
		.limited
		.insert("c9".to_owned());
	fake.enforcer.prune(&podman).await;
	assert_eq!(
		saved(fake.dir.path()).limited,
		BTreeSet::from(["c1".to_owned()])
	);
}

#[tokio::test]
async fn a_sweep_does_not_drop_a_name_admitted_after_it_listed_the_containers() {
	let fake = Fake::new(true, true).await;
	let e = &fake.enforcer;
	e.limit(&limited(true), "old").await.unwrap();
	e.limit(&limited(true), "gone").await.unwrap();
	// The sweep starts and lists the containers: only `old` exists...
	let started = e.inner.lock().await.epoch;
	let listed = BTreeSet::from(["old".to_owned()]);
	// ...then a deploy admits `new`, whose container is not created yet...
	e.limit(&limited(true), "new").await.unwrap();
	// ...and the sweep goes on with the listing it has.
	e.prune_to(started, &listed).await;
	let names = e.inner.lock().await.saved.limited.clone();
	assert_eq!(names, BTreeSet::from(["old".to_owned(), "new".to_owned()]));
	// The next sweep lists after `new` was admitted: a name that is still absent goes.
	let started = e.inner.lock().await.epoch;
	e.prune_to(started, &listed).await;
	assert_eq!(
		e.inner.lock().await.saved.limited,
		BTreeSet::from(["old".to_owned()])
	);
}

#[tokio::test]
async fn a_reconcile_between_admission_and_creation_keeps_the_name_and_the_rules() {
	let fake = Fake::new(true, true).await;
	let e = &fake.enforcer;
	let containers = Arc::new(std::sync::Mutex::new(Vec::new()));
	let podman = fake_podman(fake.dir.path(), containers);
	let _sandbox = e.sandbox("podkit-sbx-7").await.unwrap();
	let _app = e.limit(&limited(true), "app").await.unwrap();

	// The sweep starts after both were admitted and before either container exists.
	e.prune(&podman).await;
	{
		let inner = e.inner.lock().await;
		assert_eq!(inner.saved.limited, BTreeSet::from(["app".to_owned()]));
		assert_eq!(
			inner.saved.sandboxes,
			BTreeSet::from(["podkit-sbx-7".to_owned()])
		);
	}

	assert!(
		e.verify(&podman, "podkit-sbx-7").await.is_err(),
		"its network does not exist, so nothing covers it"
	);
	std::fs::write(
		fake.dir.path().join("networks.json"),
		r#"[{"name":"podkit-sbx-7","driver":"bridge",
				"subnets":[{"subnet":"10.89.7.0/24","gateway":"10.89.7.1"}]}]"#,
	)
	.unwrap();
	// Even a name that was lost is put back before the table is judged.
	e.inner.lock().await.saved.sandboxes.clear();
	e.verify(&podman, "podkit-sbx-7").await.unwrap();
	assert!(
		fake.loaded()
			.contains("ip saddr 10.89.7.0/24 counter reject"),
		"{}",
		fake.loaded()
	);
}

#[tokio::test]
async fn with_no_limited_team_a_start_asks_podman_nothing() {
	let fake = Fake::new(true, true).await;
	let dir = tempfile::tempdir().unwrap();
	let (podman, calls) = counting_podman(dir.path(), 500);
	for name in ["traefik", "podkit-app-1-2", "db"] {
		fake.enforcer.after_start(&podman, name).await.unwrap();
	}
	assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
	assert_eq!(fake.loaded(), "");
}

#[tokio::test]
async fn a_container_podman_says_is_not_limited_is_left_alone_while_rules_are_saved() {
	let fake = Fake::new(true, true).await;
	fake.enforcer.limit(&limited(true), "c1").await.unwrap();
	let dir = tempfile::tempdir().unwrap();
	let socket = dir.path().join("p.sock");
	let listener = tokio::net::UnixListener::bind(&socket).unwrap();
	let app = axum::Router::new().fallback(|| async {
		axum::Json(serde_json::json!({ "Id": "x", "Name": "/x", "Config": { "Labels": {} } }))
	});
	tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	let podman = Podman::connect(&socket.display().to_string()).unwrap();
	fake.enforcer
		.after_start(&podman, "proxy")
		.await
		.expect("labelled as nothing, so not limited, so no load");
	assert_eq!(fake.loaded(), "");
}

fn counting_podman(dir: &Path, status: u16) -> (Podman, Arc<std::sync::atomic::AtomicUsize>) {
	let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
	let counted = calls.clone();
	let socket = dir.join("counting.sock");
	let listener = tokio::net::UnixListener::bind(&socket).unwrap();
	let app = axum::Router::new().fallback(move || {
		let counted = counted.clone();
		async move {
			counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
			(axum::http::StatusCode::from_u16(status).unwrap(), "no")
		}
	});
	tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	(
		Podman::connect(&socket.display().to_string()).unwrap(),
		calls,
	)
}

fn fake_podman_failing(dir: &Path) -> Podman {
	let socket = dir.join("failing.sock");
	let listener = tokio::net::UnixListener::bind(&socket).unwrap();
	let app = axum::Router::new().fallback(|| async {
		(
			axum::http::StatusCode::INTERNAL_SERVER_ERROR,
			"podman is down",
		)
	});
	tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	Podman::connect(&socket.display().to_string()).unwrap()
}

#[tokio::test]
async fn a_hung_podman_makes_the_egress_status_answer_in_time_with_what_is_saved() {
	let fake = Fake::new(true, true).await;
	fake.enforcer.limit(&limited(true), "c1").await.unwrap();
	let socket = fake.dir.path().join("hung.sock");
	let listener = tokio::net::UnixListener::bind(&socket).unwrap();
	let app = axum::Router::new().fallback(std::future::pending::<&'static str>);
	tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	let podman = Podman::connect(&socket.display().to_string()).unwrap();

	// Something slow (an apply stuck in nft) holds the state while the status is asked for.
	let held = fake.enforcer.inner.lock().await;
	let started = std::time::Instant::now();
	let status = fake
		.enforcer
		.status_within(&podman, Duration::from_millis(200))
		.await;
	assert!(started.elapsed() < Duration::from_secs(2));
	assert_eq!(status.state, EgressState::NotEnforced);
	assert_eq!(
		status.reason.as_deref(),
		Some("the outbound limits could not be checked within 200ms")
	);
	drop(held);
	assert!(status.required);
	assert_eq!(status.rules, Some(rules().normalized().unwrap()));
}

#[tokio::test]
async fn a_refused_required_start_still_shows_required_when_the_status_cannot_look() {
	// No `nft`: the limits cannot be applied, and the container is refused.
	let fake = Fake::new(true, false).await;
	assert!(fake.enforcer.limit(&limited(true), "c1").await.is_err());
	let socket = fake.dir.path().join("hung.sock");
	let listener = tokio::net::UnixListener::bind(&socket).unwrap();
	let app = axum::Router::new().fallback(std::future::pending::<&'static str>);
	tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	let podman = Podman::connect(&socket.display().to_string()).unwrap();
	let status = fake
		.enforcer
		.status_within(&podman, Duration::from_millis(200))
		.await;
	assert!(status.required);
}

#[tokio::test]
async fn a_load_that_does_not_read_back_is_tried_once_more() {
	let fake = Fake::new(true, true).await;
	let containers = Arc::new(std::sync::Mutex::new(vec![(
		"c1".to_owned(),
		"10.89.2.5".to_owned(),
	)]));
	let podman = fake_podman(fake.dir.path(), containers);
	fake.enforcer.limit(&limited(true), "c1").await.unwrap();
	// The first listing after a load is empty (a flaky read), the second is the table.
	let nft = fake.dir.path().join("nft");
	let d = fake.dir.path().display();
	std::fs::write(
		&nft,
		format!(
			r#"#!/bin/sh
case "$1" in
--version) echo nft 1;;
-f) cat > {d}/loaded.nft; n=$(cat {d}/loads 2>/dev/null || echo 0); echo $((n+1)) > {d}/loads;;
list) if [ "$(cat {d}/loads 2>/dev/null)" = 1 ]; then echo stale; else cat {d}/loaded.nft; fi;;
esac
"#
		),
	)
	.unwrap();
	fake.enforcer
		.apply(&podman)
		.await
		.expect("the second load reads back");
	assert_eq!(
		std::fs::read_to_string(fake.dir.path().join("loads"))
			.unwrap()
			.trim(),
		"2"
	);
}
