//! Outbound limits for the containers of limited teams (#297), applied in one place.
//!
//! The control plane's quota guard stamps an [`Egress`] on the launch requests of a limited team.
//! [`Podman::create_container`] and [`Podman::start`] are the only ways a container comes to exist
//! and run here, so they are where this module is asked: [`admit`] before a container is created
//! (it is then labelled [`LABEL`]) and [`after_start`] once it runs.
//!
//! The limits are an nftables table, `inet podkit_egress`, with a `forward` and an `input` chain
//! at priority -10, so they run before netavark's own chains, and an `accept` of ours ends only
//! our chain: netavark's isolation between networks still applies after it. They apply to the
//! addresses of the running containers that carry the label, read from Podman each time the table
//! is loaded; every other container (the proxy, probes, the containers of other teams) is
//! untouched, whichever bridge it sits on. Stacks that cannot change their own address (a
//! container needs `NET_ADMIN` or `NET_RAW` for that, which the guard refuses limited teams)
//! cannot leave the list.
//!
//! * **Rootless Podman:** every bridge lives in one network namespace owned by Podman, which
//!   exists only while a container runs. The table is loaded into it with
//!   `podman unshare --rootless-netns nft -f -` and disappears with the namespace, so it is loaded
//!   again after every start and by [`reconcile`] every half minute.
//! * **Rootful Podman, agent running as root:** the same script is loaded into the host's
//!   namespace with `nft -f -`. The table `inet podkit` of `podkit-firewall` is not touched.
//!
//! The agent says [`EgressState::Enforced`] only when `nft list table` shows the marker of the
//! script it would load now. Without `nft` (or `podman` for the rootless case), or as a non-root
//! user with rootful Podman, it says [`EgressState::NotEnforced`] and why.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

use proto::{Egress, EgressRules, EgressState, EgressStatus};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt as _;
use tokio::process::Command;
use tokio::sync::Mutex;
use tracing::{info, warn};

use crate::podman::Podman;
use crate::supervisor::write_atomic;

/// The nft table the limits live in.
pub const TABLE: &str = "podkit_egress";
/// The label of a limited container, as a Podman filter.
pub const LABEL: &str = "podkit.egress=limited";
/// What no open sandbox may reach, whatever the team's policy says: this host, private and
/// shared networks, link-local (cloud metadata and pasta's way to the host), multicast and
/// reserved ranges. The sandbox has no IPv6 address.
const SANDBOX_REFUSED: [&str; 10] = [
	"0.0.0.0/8",
	"10.0.0.0/8",
	"100.64.0.0/10",
	"127.0.0.0/8",
	"169.254.0.0/16",
	"172.16.0.0/12",
	"192.0.0.0/24",
	"192.168.0.0/16",
	"198.18.0.0/15",
	"224.0.0.0/3",
];
/// How often [`reconcile`] looks for a table a restarted network namespace lost.
pub const RECONCILE_EVERY: Duration = Duration::from_secs(30);
/// What a load that did not read back says.
const NOT_READ_BACK: &str = "the table did not read back as it was written";
const RUN_TIMEOUT: Duration = Duration::from_secs(15);
const MARKER_PREFIX: &str = "podkit-egress:";
/// Connection-tracking entries per source address kept for the connection limits.
const TRACKED: u32 = 65_536;
/// Most container names a status lists.
const LISTED: usize = 50;
/// How long a refused limited container keeps the server from reporting idle: the container
/// is not there to be listed, but an operator who set a limit must not see a green badge.
const REFUSAL_MEMORY: Duration = Duration::from_secs(600);

/// The programs the limits are applied with.
#[derive(Debug, Clone)]
pub struct Tools {
	/// The `podman` command and any leading arguments.
	pub podman: Vec<String>,
	/// The `nft` command.
	pub nft: Vec<String>,
}

/// Where `nft` and `podman` live on hosts whose service `PATH` leaves out the system binaries.
const SYSTEM_DIRS: [&str; 3] = ["/usr/sbin", "/sbin", "/usr/local/sbin"];

impl Tools {
	/// `podman` and `nft` from the environment (`PODKIT_PODMAN`, `PODKIT_NFT`), else found on
	/// the agent's `PATH` and in [`SYSTEM_DIRS`].
	#[must_use]
	pub fn detect() -> Self {
		Self::resolve(
			|key| std::env::var(key).ok(),
			std::env::var_os("PATH").as_deref(),
			&SYSTEM_DIRS,
		)
	}

	fn resolve(
		var: impl Fn(&str) -> Option<String>,
		path: Option<&std::ffi::OsStr>,
		system_dirs: &[&str],
	) -> Self {
		let dirs: Vec<PathBuf> = path
			.iter()
			.flat_map(std::env::split_paths)
			.chain(system_dirs.iter().map(PathBuf::from))
			.collect();
		let get = |key: &str, program: &str| {
			var(key).filter(|v| !v.is_empty()).unwrap_or_else(|| {
				find_program(program, &dirs)
					.map_or_else(|| program.to_owned(), |found| found.display().to_string())
			})
		};
		Self {
			podman: vec![get("PODKIT_PODMAN", "podman")],
			nft: vec![get("PODKIT_NFT", "nft")],
		}
	}
}

/// The first executable file called `program` in `dirs`.
fn find_program(program: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
	use std::os::unix::fs::PermissionsExt as _;
	dirs.iter()
		.filter(|d| d.is_absolute())
		.map(|d| d.join(program))
		.find(|p| {
			std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
		})
}

/// Where the script is loaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
	/// Into Podman's rootless network namespace.
	Rootless,
	/// Into the host's network namespace, as root.
	Host,
}

impl Backend {
	const fn label(self) -> &'static str {
		match self {
			Self::Rootless => "rootless nft",
			Self::Host => "nft",
		}
	}
}

/// The state that survives a restart: the policy the last limited container came with.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct Saved {
	rules: Option<EgressRules>,
	required: bool,
	/// Names of the containers created as limited: written before they start, so an agent that
	/// restarted still knows them, and dropped when they are removed.
	#[serde(default)]
	limited: BTreeSet<String>,
	/// Names of the open sandboxes, kept the same way: their limits are never optional.
	#[serde(default)]
	sandboxes: BTreeSet<String>,
}

#[derive(Debug, Default)]
struct Inner {
	saved: Saved,
	/// The marker of the script last loaded and read back.
	applied: Option<String>,
	/// Why the last attempt failed.
	problem: Option<String>,
	/// The last limited container refused because the limits cannot be applied, and when.
	refused: Option<(String, Instant)>,
	/// Whether a probe found the tools.
	ready: bool,
	/// Counts the names admitted in this process, and when each came: a sweep that listed the
	/// containers earlier than a name was admitted must not drop it.
	epoch: u64,
	admitted_at: BTreeMap<String, (u64, Weak<()>)>,
}

impl Inner {
	/// Marks `name` as being made: no sweep drops it while the returned value lives.
	fn admitted(&mut self, name: &str) -> Admission {
		let admission = Admission::default();
		self.epoch += 1;
		self.admitted_at
			.insert(name.to_owned(), (self.epoch, Arc::downgrade(&admission.0)));
		admission
	}
}

/// Held by whoever is making an admitted container, until it exists or the making failed: a
/// sweep that does not list it yet keeps its name.
#[derive(Debug, Default)]
pub struct Admission(Arc<()>);

/// The enforcer of one agent.
#[derive(Debug)]
pub struct Enforcer {
	tools: Tools,
	backend: Option<Backend>,
	why_not: Option<String>,
	path: PathBuf,
	inner: Mutex<Inner>,
	/// Held across reading the containers, loading the table and reading it back, so two
	/// starts at once cannot load a table that misses the other's address.
	apply_lock: Mutex<()>,
	/// The saved rules and requirement as of the last [`Enforcer::persist`], readable while
	/// `inner` is held by something slow, so a status that gave up waiting still shows them.
	view: std::sync::Mutex<(Option<EgressRules>, bool)>,
}

static ENFORCER: OnceLock<Arc<Enforcer>> = OnceLock::new();

/// Whether this process owns the host's network namespace's firewall: root.
fn is_root() -> bool {
	use std::os::unix::fs::MetadataExt as _;
	std::fs::metadata("/proc/self").is_ok_and(|m| m.uid() == 0)
}

/// Reads what the last run knew and decides where the limits can be loaded.
async fn load(data_dir: &Path, rootless: Option<bool>, tools: Tools) -> Enforcer {
	let (backend, why_not) = match rootless {
		Some(true) => (Some(Backend::Rootless), None),
		Some(false) if is_root() => (Some(Backend::Host), None),
		Some(false) => (
			None,
			Some("Podman runs as root and the agent does not: run the agent as root".to_owned()),
		),
		None => (
			None,
			Some("the agent cannot tell whether Podman runs rootless".to_owned()),
		),
	};
	let path = data_dir.join("egress.json");
	let saved: Saved = tokio::fs::read(&path)
		.await
		.ok()
		.and_then(|b| serde_json::from_slice(&b).ok())
		.unwrap_or_default();
	Enforcer {
		tools,
		backend,
		why_not,
		path,
		view: std::sync::Mutex::new((saved.rules.clone(), saved.required)),
		inner: Mutex::new(Inner {
			saved,
			..Inner::default()
		}),
		apply_lock: Mutex::new(()),
	}
}

/// Starts enforcing for this agent: makes the enforcer of the process. A second call keeps the
/// first.
pub async fn install(data_dir: &Path, rootless: Option<bool>, tools: Tools) -> Arc<Enforcer> {
	let enforcer = Arc::new(load(data_dir, rootless, tools).await);
	ENFORCER.get_or_init(|| enforcer).clone()
}

/// The enforcer of this process, once [`install`]ed.
#[must_use]
pub fn get() -> Option<Arc<Enforcer>> {
	ENFORCER.get().cloned()
}

/// Asks before a container is created: records the policy it comes with and refuses a limited
/// container the limits cannot cover when the policy is required.
///
/// # Errors
/// The message of the refusal; it reaches the deploy log.
pub async fn admit(egress: Option<&Egress>, container: &str) -> Result<Admission, String> {
	match (egress, get()) {
		(Some(egress), Some(e)) => e.limit(egress, container).await,
		_ => Ok(Admission::default()),
	}
}

/// Asks before an open sandbox is created: refuses it where its limits cannot be applied.
///
/// # Errors
/// The message of the refusal.
pub async fn admit_sandbox(name: &str) -> Result<Admission, String> {
	let admitted = match get() {
		Some(e) => e.sandbox(name).await,
		None => Err("egress limits are not set up in this agent".to_owned()),
	};
	admitted.map_err(|why| {
		format!("this server cannot limit a sandbox's network, so it runs no open sandbox: {why}")
	})
}

/// Makes sure the table in force refuses what the open sandbox `name` must not reach, loading
/// it when a restarted network namespace lost it.
///
/// # Errors
/// It cannot be applied, or the table in force does not cover the sandbox's network.
pub async fn verify_sandbox(podman: &Podman, name: &str) -> Result<(), String> {
	let Some(e) = get() else {
		return Err("egress limits are not set up in this agent".to_owned());
	};
	e.verify(podman, name)
		.await
		.map_err(|why| format!("this sandbox's network limits are not in force: {why}"))
}

/// Loads the table again after a sandbox went, so its subnet is free of rules.
pub async fn refresh(podman: &Podman) {
	if let Some(e) = get()
		&& let Err(message) = e.apply(podman).await
	{
		warn!(error = %message, "the outbound limits could not be applied");
	}
}

/// Forgets a container that was removed.
pub async fn forget(container: &str) {
	if let Some(e) = get() {
		e.forget(container).await;
	}
}

/// Loads the limits once a limited container runs, as a restarted network namespace has none.
///
/// # Errors
/// The limits could not be applied under a required policy: the caller stops the container.
pub async fn after_start(podman: &Podman, container: &str) -> Result<(), String> {
	match get() {
		Some(e) => e.after_start(podman, container).await,
		None => Ok(()),
	}
}

/// Starts the loop that keeps the table in force.
pub fn spawn(podman: Podman) {
	tokio::spawn(async move {
		loop {
			tokio::time::sleep(RECONCILE_EVERY).await;
			reconcile(&podman).await;
		}
	});
}

/// Loads the table again when it is gone or stale, and removes it when no limited container
/// runs.
pub async fn reconcile(podman: &Podman) {
	let Some(e) = get() else { return };
	{
		let inner = e.inner.lock().await;
		if inner.saved.rules.is_none() && inner.saved.sandboxes.is_empty() {
			return;
		}
	}
	e.prune(podman).await;
	let current = match e.layout(podman).await {
		Ok(layout) => match e.desired(&layout).await {
			Some(rendered) => e.is_loaded(&rendered.marker).await,
			None => !e.is_loaded("").await,
		},
		Err(_) => false,
	};
	if !current && let Err(message) = e.apply(podman).await {
		warn!(error = %message, "the outbound limits could not be applied");
	}
}

/// How long `GET /v1/health` waits for the probes behind the egress status. The control plane
/// gives the whole answer 5 s; `nft` and `podman unshare` can each take `RUN_TIMEOUT`.
pub const HEALTH_PROBE_BUDGET: Duration = Duration::from_millis(1500);

/// What `GET /v1/health` says about egress. A probe that does not finish within
/// [`HEALTH_PROBE_BUDGET`] answers "not enforced, could not check" with the rules and the
/// requirement the agent holds, so a hung helper never makes the agent look dead.
pub async fn status(podman: &Podman) -> EgressStatus {
	match get() {
		Some(e) => e.status_within(podman, HEALTH_PROBE_BUDGET).await,
		None => EgressStatus {
			state: EgressState::NotEnforced,
			backend: "none".to_owned(),
			reason: Some("egress limits are not set up in this agent".to_owned()),
			containers: Vec::new(),
			rules: None,
			required: false,
			builds: false,
		},
	}
}

/// `PUT /v1/egress`: the instance's rules changed.
///
/// # Errors
/// The rules are invalid, or they could not be applied.
pub async fn set_rules(podman: &Podman, egress: &Egress) -> Result<(), String> {
	let Some(e) = get() else {
		return Err("egress limits are not set up in this agent".to_owned());
	};
	let rules = egress.rules.normalized()?;
	{
		let mut inner = e.inner.lock().await;
		inner.saved.rules = Some(rules);
		inner.saved.required = egress.required;
		e.persist(&inner.saved).await;
	}
	e.apply(podman).await
}

/// `DELETE /v1/egress`: the policy is off; the table goes.
pub async fn clear(podman: &Podman) {
	let Some(e) = get() else { return };
	{
		let mut inner = e.inner.lock().await;
		inner.saved.rules = None;
		inner.saved.required = false;
		inner.problem = None;
		e.persist(&inner.saved).await;
	}
	if let Err(message) = e.apply(podman).await {
		warn!(error = %message, "removing the outbound limits failed");
	}
}

/// The running limited containers, their addresses, and the networks a destination may be in.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Layout {
	/// Names of the limited containers that run.
	pub names: Vec<String>,
	/// IPv4 addresses of limited containers.
	pub limited4: Vec<String>,
	/// IPv6 addresses of limited containers.
	pub limited6: Vec<String>,
	/// IPv4 subnets of every bridge network on the server.
	pub subnets4: Vec<String>,
	/// IPv6 subnets of every bridge network on the server.
	pub subnets6: Vec<String>,
	/// The IPv4 subnet and gateway of each open sandbox's own network.
	pub sandboxes: Vec<(String, String)>,
}

#[derive(Deserialize)]
struct Net {
	#[serde(default)]
	name: String,
	#[serde(default)]
	driver: String,
	#[serde(default)]
	subnets: Vec<Subnet>,
}

#[derive(Deserialize)]
struct Subnet {
	subnet: String,
	#[serde(default)]
	gateway: Option<String>,
}

/// The IPv4 subnet and gateway of the networks of `names` in `podman network ls --format json`.
fn sandbox_nets(json: &str, names: &BTreeSet<String>) -> Result<Vec<(String, String)>, String> {
	let nets: Vec<Net> =
		serde_json::from_str(json).map_err(|e| format!("reading networks: {e}"))?;
	let mut found: Vec<(String, String)> = nets
		.into_iter()
		.filter(|n| names.contains(&n.name))
		.flat_map(|n| n.subnets)
		.filter(|s| !s.subnet.contains(':'))
		.filter_map(|s| Some((s.subnet, s.gateway?)))
		.collect();
	found.sort();
	Ok(found)
}

/// Reads the subnets out of `podman network ls --format json`.
fn subnets_from(json: &str) -> Result<(Vec<String>, Vec<String>), String> {
	let nets: Vec<Net> =
		serde_json::from_str(json).map_err(|e| format!("reading networks: {e}"))?;
	let (mut v4, mut v6) = (Vec::new(), Vec::new());
	for subnet in nets
		.iter()
		.filter(|n| n.driver == "bridge")
		.flat_map(|n| &n.subnets)
	{
		if subnet.subnet.contains(':') {
			v6.push(subnet.subnet.clone());
		} else {
			v4.push(subnet.subnet.clone());
		}
	}
	v4.sort();
	v6.sort();
	Ok((v4, v6))
}

fn marker_of(script: &str) -> String {
	let digest = Sha256::digest(script.as_bytes());
	let hex = digest.iter().take(8).fold(String::new(), |mut s, b| {
		let _ = write!(s, "{b:02x}");
		s
	});
	format!("{MARKER_PREFIX}{hex}")
}

fn list<T: std::fmt::Display>(items: impl IntoIterator<Item = T>) -> String {
	items
		.into_iter()
		.map(|i| i.to_string())
		.collect::<Vec<_>>()
		.join(", ")
}

/// A script and the marker its table carries once loaded.
#[derive(Debug)]
pub struct Rendered {
	/// What `nft -f` reads.
	pub script: String,
	/// The comment on the table's first rule; `nft list table` shows it when this script is in
	/// force.
	pub marker: String,
}

impl Layout {
	fn is_empty(&self) -> bool {
		self.limited4.is_empty() && self.limited6.is_empty()
	}
}

/// The nft script for `rules` over `layout`. It replaces the whole table, so loading it twice
/// is the same as loading it once.
#[must_use]
#[allow(clippy::too_many_lines, reason = "one script, written top to bottom")]
pub fn render(rules: &EgressRules, layout: &Layout) -> Rendered {
	let (v4, v6): (Vec<&String>, Vec<&String>) =
		rules.blocked_cidrs.iter().partition(|c| !c.contains(':'));
	let mut sets = String::new();
	let mut set = |name: &str, kind: &str, flags: &str, elements: &[String]| {
		let _ = write!(sets, "\tset {name} {{ type {kind};{flags}");
		if !elements.is_empty() {
			let _ = write!(sets, " elements = {{ {} }};", list(elements));
		}
		sets.push_str(" }\n");
	};
	set("limited4", "ipv4_addr", "", &layout.limited4);
	set("limited6", "ipv6_addr", "", &layout.limited6);
	let mut body = String::new();
	let mut rule = |line: String| {
		let _ = writeln!(body, "\t\t{line}");
	};
	rule("ct direction reply accept".to_owned());
	rule("ct state related accept".to_owned());
	rule("ct state invalid drop".to_owned());
	if !layout.subnets4.is_empty() {
		rule(format!("ip daddr {{ {} }} accept", list(&layout.subnets4)));
	}
	if !layout.subnets6.is_empty() {
		rule(format!("ip6 daddr {{ {} }} accept", list(&layout.subnets6)));
	}
	if !v4.is_empty() {
		rule(format!(
			"ip daddr {{ {} }} meta l4proto tcp counter reject with tcp reset",
			list(&v4)
		));
		rule(format!(
			"ip daddr {{ {} }} counter reject with icmp type admin-prohibited",
			list(&v4)
		));
	}
	if !v6.is_empty() {
		rule(format!(
			"ip6 daddr {{ {} }} meta l4proto tcp counter reject with tcp reset",
			list(&v6)
		));
		rule(format!(
			"ip6 daddr {{ {} }} counter reject with icmpv6 type admin-prohibited",
			list(&v6)
		));
	}
	if !rules.blocked_ports.is_empty() {
		let ports = list(&rules.blocked_ports);
		rule(format!(
			"tcp dport {{ {ports} }} counter reject with tcp reset"
		));
		rule(format!(
			"udp dport {{ {ports} }} counter reject with icmpx type port-unreachable"
		));
	}
	for (limit, name, test) in [
		(rules.max_connections, "conn", "ct count over"),
		(rules.new_per_second, "rate", "limit rate over"),
	] {
		if limit == 0 {
			continue;
		}
		let test = if name == "rate" {
			format!("{test} {limit}/second burst {limit} packets")
		} else {
			format!("{test} {limit}")
		};
		for (family, kind) in [("ip", "ipv4_addr"), ("ip6", "ipv6_addr")] {
			let set_name = format!("{name}_{family}");
			set(
				&set_name,
				kind,
				&format!(" flags dynamic; size {TRACKED};"),
				&[],
			);
			rule(format!(
				"meta l4proto tcp ct state new add @{set_name} {{ {family} saddr {test} }} counter reject with tcp reset"
			));
			rule(format!(
				"meta l4proto != tcp ct state new add @{set_name} {{ {family} saddr {test} }} counter drop"
			));
		}
	}
	// Ahead of everything else, by the subnet of the sandbox's own network, so the rules are in
	// place before its container starts: it reaches no private address and no other network of
	// this server, and nothing on the server but the name server of its own network.
	let (mut sandbox_in, mut sandbox_out) = (String::new(), String::new());
	for (subnet, gateway) in &layout.sandboxes {
		let _ = write!(
			sandbox_in,
			"\t\tip saddr {subnet} ct direction reply accept\n\
			\t\tip saddr {subnet} ip daddr {gateway} meta l4proto {{ tcp, udp }} th dport 53 accept\n\
			\t\tip saddr {subnet} counter reject\n"
		);
		for refused in [list(SANDBOX_REFUSED), list(&layout.subnets4)] {
			let _ = writeln!(
				sandbox_out,
				"\t\tip saddr {subnet} ip daddr {{ {refused} }} counter reject with icmp type admin-prohibited"
			);
		}
	}
	let marker = marker_of(&format!("{sets}\n{sandbox_in}{sandbox_out}{body}"));
	let script = format!(
		"add table inet {TABLE}\n\
		delete table inet {TABLE}\n\
		table inet {TABLE} {{\n\
		{sets}\
		\tchain input {{\n\
		\t\ttype filter hook input priority -10; policy accept;\n\
		{sandbox_in}\
		\t\tip saddr != @limited4 accept comment \"{marker}\"\n\
		\t\tip6 saddr != @limited6 accept\n\
		\t\tct direction reply accept\n\
		\t\tct state related accept\n\
		\t\tmeta l4proto {{ tcp, udp }} th dport 53 accept\n\
		\t\tmeta l4proto {{ icmp, ipv6-icmp }} accept\n\
		\t\tmeta l4proto tcp counter reject with tcp reset\n\
		\t\tcounter reject\n\
		\t}}\n\
		\tchain forward {{\n\
		\t\ttype filter hook forward priority -10; policy accept;\n\
		{sandbox_out}\
		\t\tip saddr != @limited4 accept\n\
		\t\tip6 saddr != @limited6 accept\n\
		{body}\
		\t}}\n\
		}}\n"
	);
	Rendered { script, marker }
}

impl Enforcer {
	async fn persist(&self, saved: &Saved) {
		*self.view.lock().unwrap_or_else(PoisonError::into_inner) =
			(saved.rules.clone(), saved.required);
		match serde_json::to_vec(saved) {
			Ok(bytes) => {
				if let Err(e) = write_atomic(&self.path, &bytes).await {
					warn!(error = %e, "saving the egress state failed");
				}
			}
			Err(e) => warn!(error = %e, "encoding the egress state failed"),
		}
	}

	async fn sandbox(&self, name: &str) -> Result<Admission, String> {
		let mut inner = self.inner.lock().await;
		self.ready(&mut inner).await?;
		let admission = inner.admitted(name);
		inner.saved.sandboxes.insert(name.to_owned());
		self.persist(&inner.saved).await;
		Ok(admission)
	}

	async fn verify(&self, podman: &Podman, name: &str) -> Result<(), String> {
		{
			let mut inner = self.inner.lock().await;
			if inner.saved.sandboxes.insert(name.to_owned()) {
				self.persist(&inner.saved).await;
			}
		}
		let layout = self.layout(podman).await?;
		let current = match self.desired(&layout).await {
			Some(rendered) => self.is_loaded(&rendered.marker).await,
			None => false,
		};
		if !current {
			self.apply(podman).await?;
		}
		let own = sandbox_nets(&self.networks().await?, &BTreeSet::from([name.to_owned()]))?;
		let table = run(&self.nft_argv(&["list", "table", "inet", TABLE]), None).await?;
		let covered =
			|(subnet, _): &(String, String)| table.contains(&format!("ip saddr {subnet} "));
		if own.is_empty() || !own.iter().all(covered) {
			return Err("the table does not cover its network".to_owned());
		}
		Ok(())
	}

	async fn limit(&self, egress: &Egress, container: &str) -> Result<Admission, String> {
		let rules = egress.rules.normalized()?;
		let mut inner = self.inner.lock().await;
		if let Err(why) = self.ready(&mut inner).await {
			inner.saved.required = egress.required;
			inner.problem = Some(why.clone());
			if egress.required {
				let refusal = format!(
					"the outbound limits of this team cannot be applied on this server: {why}"
				);
				inner.refused = Some((refusal.clone(), Instant::now()));
				// The requirement is part of what a status shows even when it cannot look.
				self.persist(&inner.saved).await;
				return Err(refusal);
			}
		} else {
			inner.refused = None;
			inner.saved.rules = Some(rules);
			inner.saved.required = egress.required;
		}
		let admission = inner.admitted(container);
		inner.saved.limited.insert(container.to_owned());
		self.persist(&inner.saved).await;
		Ok(admission)
	}

	/// Whether the tools are there; a found answer is kept, a missing tool is looked for again.
	async fn ready(&self, inner: &mut Inner) -> Result<(), String> {
		if inner.ready {
			return Ok(());
		}
		self.probe().await?;
		inner.ready = true;
		Ok(())
	}

	async fn probe(&self) -> Result<(), String> {
		let Some(backend) = self.backend else {
			return Err(self.why_not.clone().unwrap_or_default());
		};
		let mut version: Vec<&str> = self.tools.nft.iter().map(String::as_str).collect();
		version.push("--version");
		run(&version, None).await.map_err(|_| {
			format!(
				"{} is not installed or not on the agent's path (set PODKIT_NFT)",
				self.tools.nft.join(" ")
			)
		})?;
		if backend == Backend::Rootless {
			let mut argv: Vec<&str> = self.tools.podman.iter().map(String::as_str).collect();
			argv.push("--version");
			run(&argv, None).await.map_err(|_| {
				format!(
					"{} is not on the agent's path (set PODKIT_PODMAN)",
					self.tools.podman.join(" ")
				)
			})?;
		}
		Ok(())
	}

	/// The argv of `nft <args>` where the limits live.
	fn nft_argv<'a>(&'a self, args: &[&'a str]) -> Vec<&'a str> {
		let mut command: Vec<&str> = Vec::new();
		if self.backend == Some(Backend::Rootless) {
			command.extend(self.tools.podman.iter().map(String::as_str));
			command.extend(["unshare", "--rootless-netns"]);
		}
		command.extend(self.tools.nft.iter().map(String::as_str));
		command.extend_from_slice(args);
		command
	}

	/// The limited containers that run now and the networks a destination may be in.
	async fn layout(&self, podman: &Podman) -> Result<Layout, String> {
		let running = podman
			.labeled_containers(LABEL)
			.await
			.map_err(|e| format!("listing the limited containers: {e}"))?;
		let mut addresses: BTreeSet<IpAddr> = BTreeSet::new();
		let mut names = Vec::new();
		for container in running {
			names.extend(crate::podman::summary_name(&container).map(str::to_owned));
			let endpoints = container
				.network_settings
				.and_then(|n| n.networks)
				.unwrap_or_default();
			for endpoint in endpoints.into_values() {
				let found = [endpoint.ip_address, endpoint.global_ipv6_address];
				addresses.extend(
					found
						.into_iter()
						.flatten()
						.filter_map(|a| a.parse::<IpAddr>().ok()),
				);
			}
		}
		names.sort();
		let (v6, v4): (Vec<_>, Vec<_>) = addresses.into_iter().partition(IpAddr::is_ipv6);
		let networks = self.networks().await?;
		let (subnets4, subnets6) = subnets_from(&networks)?;
		let sandboxes = sandbox_nets(&networks, &self.inner.lock().await.saved.sandboxes)?;
		Ok(Layout {
			names,
			limited4: v4.iter().map(ToString::to_string).collect(),
			limited6: v6.iter().map(ToString::to_string).collect(),
			subnets4,
			subnets6,
			sandboxes,
		})
	}

	/// `podman network ls` as JSON.
	async fn networks(&self) -> Result<String, String> {
		let mut argv: Vec<&str> = self.tools.podman.iter().map(String::as_str).collect();
		argv.extend(["network", "ls", "--format", "json"]);
		run(&argv, None).await
	}

	/// The table that should be in force for `layout`; `None` when no limited container runs
	/// or no rules are known.
	async fn desired(&self, layout: &Layout) -> Option<Rendered> {
		let rules = self.inner.lock().await.saved.rules.clone();
		if layout.sandboxes.is_empty() {
			(!layout.is_empty()).then(|| Some(render(&rules?, layout)))?
		} else {
			Some(render(&rules.unwrap_or_default(), layout))
		}
	}

	/// Whether the table in force carries `marker`; an empty marker asks whether a table is
	/// there at all.
	async fn is_loaded(&self, marker: &str) -> bool {
		run(&self.nft_argv(&["list", "table", "inet", TABLE]), None)
			.await
			.is_ok_and(|l| l.contains(marker))
	}

	/// Whether a container that just started is limited: it was created here as one (the names
	/// are saved, so an agent that restarted knows them), or Podman says it carries the label (a
	/// container made by an older agent or by hand). With no rules saved nothing is limited and
	/// Podman is not asked. A container in neither list is never taken for limited because
	/// Podman failed to answer: the proxy and the helpers start through here too.
	async fn is_limited(&self, podman: &Podman, container: &str) -> bool {
		{
			let inner = self.inner.lock().await;
			if inner.saved.limited.contains(container) {
				return true;
			}
			if inner.saved.rules.is_none() {
				return false;
			}
		}
		let labelled = podman
			.inspect(container)
			.await
			.ok()
			.flatten()
			.and_then(|c| c.config)
			.and_then(|c| c.labels)
			.is_some_and(|l| l.get("podkit.egress").is_some_and(|v| v == "limited"));
		if labelled {
			let mut inner = self.inner.lock().await;
			inner.saved.limited.insert(container.to_owned());
			self.persist(&inner.saved).await;
		}
		labelled
	}

	async fn forget(&self, container: &str) {
		let mut inner = self.inner.lock().await;
		let limited = inner.saved.limited.remove(container);
		if inner.saved.sandboxes.remove(container) || limited {
			self.persist(&inner.saved).await;
		}
	}

	/// Drops the names of containers that no longer exist.
	async fn prune(&self, podman: &Podman) {
		let started = self.inner.lock().await.epoch;
		let Ok(all) = podman.list("").await else {
			return;
		};
		let present: BTreeSet<String> = all
			.iter()
			.filter_map(|c| crate::podman::summary_name(c).map(str::to_owned))
			.collect();
		self.prune_to(started, &present).await;
	}

	/// Drops the names that are not in `present`, except those still being made and those
	/// admitted after `started`: the listing `present` came from may have been taken before
	/// their container existed.
	async fn prune_to(&self, started: u64, present: &BTreeSet<String>) {
		let mut inner = self.inner.lock().await;
		let admitted = std::mem::take(&mut inner.admitted_at);
		let before = inner.saved.limited.len() + inner.saved.sandboxes.len();
		let stays = |n: &String| {
			present.contains(n)
				|| admitted
					.get(n)
					.is_some_and(|(at, making)| *at > started || making.strong_count() > 0)
		};
		inner.saved.limited.retain(stays);
		inner.saved.sandboxes.retain(stays);
		inner.admitted_at = admitted;
		if inner.saved.limited.len() + inner.saved.sandboxes.len() != before {
			self.persist(&inner.saved).await;
		}
	}

	async fn after_start(&self, podman: &Podman, container: &str) -> Result<(), String> {
		if self.inner.lock().await.saved.sandboxes.contains(container) {
			return self
				.apply(podman)
				.await
				.map_err(|why| format!("this server cannot limit a sandbox's network: {why}"));
		}
		if !self.is_limited(podman, container).await {
			return Ok(());
		}
		let Err(message) = self.apply(podman).await else {
			return Ok(());
		};
		if self.inner.lock().await.saved.required {
			Err(format!(
				"the outbound limits of this team could not be applied on this server: {message}"
			))
		} else {
			Ok(())
		}
	}

	/// Loads the table that should be in force and reads it back, or removes it. One at a time:
	/// the containers are read under the lock, so the last table loaded holds every address.
	async fn apply(&self, podman: &Podman) -> Result<(), String> {
		let _one_at_a_time = self.apply_lock.lock().await;
		let mut result = self.apply_once(podman).await;
		if result.as_ref().is_err_and(|e| e == NOT_READ_BACK) {
			result = self.apply_once(podman).await;
		}
		let mut inner = self.inner.lock().await;
		match &result {
			Ok(marker) => {
				if let Some(marker) = marker {
					info!(marker = %marker, "outbound limits applied");
				}
				inner.applied.clone_from(marker);
				inner.problem = None;
			}
			Err(message) => {
				inner.applied = None;
				inner.problem = Some(message.clone());
			}
		}
		result.map(drop)
	}

	async fn apply_once(&self, podman: &Podman) -> Result<Option<String>, String> {
		self.ready_now().await?;
		let layout = self.layout(podman).await?;
		self.apply_layout(&layout).await
	}

	async fn ready_now(&self) -> Result<(), String> {
		let mut inner = self.inner.lock().await;
		self.ready(&mut inner).await
	}

	async fn apply_layout(&self, layout: &Layout) -> Result<Option<String>, String> {
		let Some(Rendered { script, marker }) = self.desired(layout).await else {
			let remove = format!("add table inet {TABLE}\ndelete table inet {TABLE}\n");
			run(&self.nft_argv(&["-f", "-"]), Some(remove.as_bytes())).await?;
			return Ok(None);
		};
		run(&self.nft_argv(&["-f", "-"]), Some(script.as_bytes())).await?;
		if self.is_loaded(&marker).await {
			Ok(Some(marker))
		} else {
			Err(NOT_READ_BACK.to_owned())
		}
	}

	/// The tools are only probed when a limited container runs or was admitted: a server nobody
	/// limited is idle whether or not it could enforce anything.
	async fn status(&self, podman: &Podman) -> EgressStatus {
		let layout = match podman.labeled_containers(LABEL).await {
			Err(e) => Err(format!("listing the limited containers: {e}")),
			Ok(running)
				if running.is_empty() && self.inner.lock().await.saved.limited.is_empty() =>
			{
				Ok(Layout::default())
			}
			Ok(_) => match self.ready_now().await {
				Ok(()) => self.layout(podman).await,
				Err(why) => Err(why),
			},
		};
		self.status_for(layout).await
	}

	async fn status_within(&self, podman: &Podman, budget: Duration) -> EgressStatus {
		match tokio::time::timeout(budget, self.status(podman)).await {
			Ok(status) => status,
			Err(_) => self.unknown_status(format!(
				"the outbound limits could not be checked within {budget:?}"
			)),
		}
	}

	/// The status when a probe did not answer: what is saved, read without waiting for a lock
	/// something slow may hold.
	fn unknown_status(&self, reason: String) -> EgressStatus {
		let (rules, required) = self
			.view
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.clone();
		EgressStatus {
			state: EgressState::NotEnforced,
			backend: self.backend.map_or("none", Backend::label).to_owned(),
			reason: Some(reason),
			containers: Vec::new(),
			rules,
			required,
			builds: false,
		}
	}

	async fn status_for(&self, layout: Result<Layout, String>) -> EgressStatus {
		let (rules, required, problem, admitted, refused) = {
			let inner = self.inner.lock().await;
			(
				inner.saved.rules.clone(),
				inner.saved.required,
				inner.problem.clone(),
				!inner.saved.limited.is_empty(),
				inner
					.refused
					.as_ref()
					.filter(|(_, at)| at.elapsed() < REFUSAL_MEMORY)
					.map(|(why, _)| why.clone()),
			)
		};
		let (state, reason, containers) = match (&layout, &rules) {
			(Err(why), _) => (EgressState::NotEnforced, Some(why.clone()), Vec::new()),
			(Ok(l), _) if l.is_empty() => match problem {
				Some(p) if admitted => (EgressState::NotEnforced, Some(p), Vec::new()),
				_ => match refused {
					Some(why) => (EgressState::NotEnforced, Some(why), Vec::new()),
					None => (EgressState::Idle, None, Vec::new()),
				},
			},
			(Ok(l), None) => (
				EgressState::NotEnforced,
				Some("limited containers run and the agent holds no rules for them".to_owned()),
				l.names.clone(),
			),
			(Ok(l), Some(rules)) => {
				if self.is_loaded(&render(rules, l).marker).await {
					(EgressState::Enforced, None, l.names.clone())
				} else {
					let why = problem.unwrap_or_else(|| "the table is not in force".to_owned());
					(EgressState::NotEnforced, Some(why), l.names.clone())
				}
			}
		};
		EgressStatus {
			state,
			backend: self.backend.map_or("none", Backend::label).to_owned(),
			reason,
			containers: containers.into_iter().take(LISTED).collect(),
			rules,
			required,
			builds: false,
		}
	}
}

/// Runs a command, optionally feeding it `stdin`, and returns its output.
async fn run(argv: &[&str], stdin: Option<&[u8]>) -> Result<String, String> {
	let (program, rest) = argv.split_first().ok_or("no command")?;
	let mut command = Command::new(program);
	command
		.args(rest)
		.stdin(if stdin.is_some() {
			Stdio::piped()
		} else {
			Stdio::null()
		})
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.kill_on_drop(true);
	let mut child = command.spawn().map_err(|e| format!("{program}: {e}"))?;
	if let (Some(bytes), Some(mut pipe)) = (stdin, child.stdin.take()) {
		pipe.write_all(bytes)
			.await
			.map_err(|e| format!("{program}: {e}"))?;
	}
	let out = tokio::time::timeout(RUN_TIMEOUT, child.wait_with_output())
		.await
		.map_err(|_| format!("{program} did not finish in {RUN_TIMEOUT:?}"))?
		.map_err(|e| format!("{program}: {e}"))?;
	if out.status.success() {
		Ok(String::from_utf8_lossy(&out.stdout).into_owned())
	} else {
		let err = String::from_utf8_lossy(&out.stderr);
		Err(format!("{program} failed: {}", err.trim()))
	}
}

#[cfg(test)]
mod tests;
