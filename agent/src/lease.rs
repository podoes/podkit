//! Self-fencing for failover (#248). The control plane renews a lease with `PUT /v1/lease`; when
//! it stops renewing, the agent stops the listed services' containers itself, so an application
//! rescheduled to another server never runs twice. Only listed services are fenced; nothing is
//! fenced until a first lease arrives.

use std::collections::BTreeSet;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bollard::models::ContainerSummaryStateEnum;
use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::podman::summary_name;
use crate::supervisor::{Supervisor, write_atomic};

/// Shortest lease the agent accepts, in seconds.
pub const MIN_TTL_S: u32 = 10;
/// Longest lease the agent accepts, in seconds.
pub const MAX_TTL_S: u32 = 3600;
const CHECK_EVERY: Duration = Duration::from_secs(1);

/// What the agent knows about its lease. The deadline is monotonic, so a wall-clock jump can
/// neither fence nor revive anything.
#[derive(Debug, Default)]
pub struct State {
	deadline: Option<Instant>,
	services: BTreeSet<String>,
	/// Containers stopped by a lapse that no renewal has restarted or dropped yet.
	held: BTreeSet<String>,
	/// The lapse for the current deadline is done.
	lapsed: bool,
}

/// `lease.json`. The deadline is wall-clock unix seconds because it only has to survive an
/// agent restart, where no `Instant` exists.
#[derive(Debug, Serialize, Deserialize)]
struct Persisted {
	services: BTreeSet<String>,
	held: BTreeSet<String>,
	deadline_unix: u64,
}

/// Checks the shape of a lease body.
///
/// # Errors
/// The message for a 400: the ttl is out of range or a service is not `app-<digits>`.
pub fn validate(lease: &proto::Lease) -> Result<(), String> {
	if !(MIN_TTL_S..=MAX_TTL_S).contains(&lease.ttl_s) {
		return Err(format!("ttl_s must be between {MIN_TTL_S} and {MAX_TTL_S}"));
	}
	match lease
		.services
		.iter()
		.chain(&lease.resident)
		.find(|s| !is_app_service(s))
	{
		Some(s) => Err(format!("{s:?} is not an application service (app-<id>)")),
		None => Ok(()),
	}
}

fn is_app_service(s: &str) -> bool {
	s.strip_prefix("app-").is_some_and(|id| {
		!id.is_empty() && s.len() <= 255 && id.bytes().all(|b| b.is_ascii_digit())
	})
}

impl State {
	/// The lapse is due: a lease with services exists, its deadline passed, and no lapse ran for it.
	fn due(&self, now: Instant) -> bool {
		!self.lapsed
			&& !self.services.is_empty()
			&& self.deadline.is_some_and(|deadline| now >= deadline)
	}

	/// Replaces the lease and sorts the held containers into those to restart (their service
	/// is listed, or still lives here unfenced) and those to drop (the application lives
	/// elsewhere now).
	fn renew(&mut self, now: Instant, lease: &proto::Lease) -> (Vec<String>, Vec<String>) {
		self.deadline = Some(now + Duration::from_secs(u64::from(lease.ttl_s)));
		self.services = lease.services.iter().cloned().collect();
		self.lapsed = false;
		let (release, drop) = self.held.iter().cloned().partition(|name| {
			lease
				.services
				.iter()
				.chain(&lease.resident)
				.any(|s| belongs_to(name, s))
		});
		(release, drop)
	}

	fn persisted(&self, now: Instant, now_unix: u64) -> Persisted {
		let remaining = self
			.deadline
			.map_or(Duration::ZERO, |d| d.saturating_duration_since(now));
		Persisted {
			services: self.services.clone(),
			held: self.held.clone(),
			deadline_unix: now_unix + remaining.as_secs(),
		}
	}
}

/// Whether container `name` (`podkit-<service>-<instance>[-r<n>]`) belongs to `service`.
fn belongs_to(name: &str, service: &str) -> bool {
	name.strip_prefix("podkit-")
		.and_then(|rest| rest.strip_prefix(service))
		.and_then(|rest| rest.strip_prefix('-'))
		.is_some_and(crate::replicas::is_instance)
}

fn restore(persisted: Persisted, now: Instant, now_unix: u64) -> State {
	let remaining = persisted.deadline_unix.saturating_sub(now_unix);
	State {
		deadline: Some(now + Duration::from_secs(remaining)),
		services: persisted.services,
		held: persisted.held,
		lapsed: false,
	}
}

fn unix_now() -> u64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.map_or(0, |d| d.as_secs())
}

/// Reads `lease.json`. A missing or corrupt file means no lease: nothing is fenced.
pub(crate) async fn load(path: &Path) -> State {
	let bytes = match tokio::fs::read(path).await {
		Ok(bytes) => bytes,
		Err(e) if e.kind() == io::ErrorKind::NotFound => return State::default(),
		Err(e) => {
			warn!(error = %e, path = %path.display(), "reading lease.json failed, no lease");
			return State::default();
		}
	};
	match serde_json::from_slice(&bytes) {
		Ok(persisted) => restore(persisted, Instant::now(), unix_now()),
		Err(e) => {
			warn!(error = %e, path = %path.display(), "lease.json is corrupt, no lease");
			State::default()
		}
	}
}

/// Names of the containers a loaded lease still holds.
pub(crate) fn held(state: &State) -> impl Iterator<Item = &String> {
	state.held.iter()
}

async fn persist(sup: &Supervisor, st: &State) -> io::Result<()> {
	let bytes = serde_json::to_vec(&st.persisted(Instant::now(), unix_now()))?;
	write_atomic(sup.lease_path(), &bytes).await
}

/// Handles `PUT /v1/lease`: moves the deadline, replaces the service set and, after a lapse,
/// restarts the held containers of listed services and drops the others.
///
/// # Errors
/// `lease.json` could not be written, so a restart would not know about this lease.
pub async fn put(sup: &Supervisor, lease: &proto::Lease) -> io::Result<()> {
	let mut st = sup.lease_state().lock().await;
	let (release, drop) = st.renew(Instant::now(), lease);
	for name in drop {
		sup.remove(&name).await;
		sup.release(&name).await;
		st.held.remove(&name);
		info!(container = %name, "lease renewed without its service, not restarting");
	}
	for name in release {
		sup.release(&name).await;
		sup.add(&name).await;
		match sup.podman().start(&name).await {
			Ok(()) => {
				st.held.remove(&name);
				info!(container = %name, "lease renewed, container restarted");
			}
			Err(e) if e.is_not_found() => {
				sup.remove(&name).await;
				st.held.remove(&name);
			}
			Err(e) => {
				// Still held: the next renewal tries again.
				warn!(container = %name, error = %e, "restarting a fenced container failed");
				sup.hold(&name).await;
			}
		}
	}
	persist(sup, &st).await
}

/// Lapses the lease when it is due: holds every container of every listed service so the
/// supervisor leaves it alone, then stops the running ones. A failed stop is retried by the
/// next tick.
pub(crate) async fn tick(sup: &Supervisor, now: Instant) {
	let mut st = sup.lease_state().lock().await;
	if !st.due(now) {
		return;
	}
	let podman = sup.podman();
	let mut found = Vec::new();
	for service in &st.services {
		match podman.service_containers(service).await {
			Ok(containers) => found.extend(containers),
			Err(e) => {
				warn!(service, error = %e, "listing containers of a lapsed lease failed, retrying");
				return;
			}
		}
	}
	for name in found.iter().filter_map(summary_name) {
		sup.hold(name).await;
		st.held.insert(name.to_owned());
	}
	let running: Vec<&str> = found
		.iter()
		.filter(|c| c.state == Some(ContainerSummaryStateEnum::RUNNING))
		.filter_map(summary_name)
		.collect();
	let stops = join_all(running.iter().map(|name| podman.stop(name))).await;
	let mut failed = false;
	for (name, result) in running.iter().zip(stops) {
		if let Err(e) = result {
			failed = true;
			warn!(container = %name, error = %e, "stopping a container of a lapsed lease failed");
		}
	}
	if !failed {
		st.lapsed = true;
	}
	warn!(
		services = ?st.services,
		stopped = running.len(),
		held = st.held.len(),
		"lease lapsed, fenced the listed services"
	);
	if let Err(e) = persist(sup, &st).await {
		warn!(error = %e, "persisting the lapsed lease failed");
	}
}

/// Checks the deadline every second for as long as the agent runs.
pub(crate) async fn watch(sup: Supervisor) {
	let mut ticker = tokio::time::interval(CHECK_EVERY);
	ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
	loop {
		ticker.tick().await;
		tick(&sup, Instant::now()).await;
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn lease(ttl_s: u32, services: &[&str]) -> proto::Lease {
		proto::Lease {
			ttl_s,
			services: services.iter().map(|s| (*s).to_owned()).collect(),
			resident: Vec::new(),
		}
	}

	fn state(services: &[&str], held: &[&str], deadline: Option<Instant>) -> State {
		State {
			deadline,
			services: services.iter().map(|s| (*s).to_owned()).collect(),
			held: held.iter().map(|s| (*s).to_owned()).collect(),
			lapsed: false,
		}
	}

	#[test]
	fn validates_ttl_and_service_names() {
		assert!(validate(&lease(10, &["app-1"])).is_ok());
		assert!(validate(&lease(3600, &[])).is_ok());
		assert!(validate(&lease(9, &["app-1"])).is_err());
		assert!(validate(&lease(3601, &["app-1"])).is_err());
		for bad in [
			"db-1",
			"app-",
			"app-1x",
			"app-1-2",
			"podkit-app-1",
			"../app-1",
			"",
		] {
			assert!(validate(&lease(30, &["app-2", bad])).is_err(), "{bad:?}");
		}
	}

	#[test]
	fn lapse_needs_a_lease_with_services_and_a_passed_deadline() {
		let t0 = Instant::now();
		let deadline = t0 + Duration::from_secs(120);
		assert!(!State::default().due(t0 + Duration::from_secs(999)));
		assert!(!state(&[], &[], Some(deadline)).due(deadline));
		let st = state(&["app-1"], &[], Some(deadline));
		assert!(!st.due(t0 + Duration::from_secs(119)));
		assert!(st.due(deadline));
		let mut done = state(&["app-1"], &[], Some(deadline));
		done.lapsed = true;
		assert!(!done.due(deadline + Duration::from_secs(60)));
	}

	#[test]
	fn renewal_restarts_listed_services_and_drops_the_others() {
		let t0 = Instant::now();
		let mut st = state(
			&["app-1", "app-2"],
			&[
				"podkit-app-1-5",
				"podkit-app-1-5-r2",
				"podkit-app-2-7",
				"podkit-app-12-3",
			],
			Some(t0),
		);
		st.lapsed = true;
		let (release, drop) = st.renew(t0, &lease(120, &["app-1", "app-12"]));
		assert_eq!(
			release,
			["podkit-app-1-5", "podkit-app-1-5-r2", "podkit-app-12-3"]
		);
		assert_eq!(drop, ["podkit-app-2-7"]);
		assert!(!st.lapsed);
		assert_eq!(st.deadline, Some(t0 + Duration::from_secs(120)));
	}

	#[test]
	fn renewal_restarts_a_resident_service_that_is_no_longer_fenced() {
		let t0 = Instant::now();
		let mut st = state(
			&["app-1", "app-2"],
			&["podkit-app-1-5", "podkit-app-2-7"],
			Some(t0),
		);
		st.lapsed = true;
		let mut renewal = lease(120, &[]);
		renewal.resident = vec!["app-1".to_owned()];
		let (release, drop) = st.renew(t0, &renewal);
		assert_eq!(release, ["podkit-app-1-5"]);
		assert_eq!(drop, ["podkit-app-2-7"]);
		assert!(!st.due(t0 + Duration::from_secs(3600)), "no longer fenced");
	}

	#[test]
	fn renewal_in_neither_list_drops_the_container() {
		let t0 = Instant::now();
		let mut st = state(&["app-1"], &["podkit-app-1-5"], Some(t0));
		let mut renewal = lease(120, &["app-3"]);
		renewal.resident = vec!["app-4".to_owned(), "app-12".to_owned()];
		let (release, drop) = st.renew(t0, &renewal);
		assert!(release.is_empty());
		assert_eq!(drop, ["podkit-app-1-5"]);
	}

	#[test]
	fn resident_names_are_validated_like_services() {
		let mut renewal = lease(30, &["app-1"]);
		renewal.resident = vec!["app-2".to_owned()];
		assert!(validate(&renewal).is_ok());
		renewal.resident = vec!["app-2".to_owned(), "db-2".to_owned()];
		assert!(validate(&renewal).is_err());
	}

	#[test]
	fn renewal_with_an_empty_list_drops_everything_held() {
		let t0 = Instant::now();
		let mut st = state(&["app-1"], &["podkit-app-1-5"], Some(t0));
		let (release, drop) = st.renew(t0, &lease(30, &[]));
		assert!(release.is_empty());
		assert_eq!(drop, ["podkit-app-1-5"]);
		assert!(!st.due(t0 + Duration::from_secs(3600)));
	}

	#[test]
	fn container_belongs_to_the_exact_service() {
		assert!(belongs_to("podkit-app-1-5", "app-1"));
		assert!(belongs_to("podkit-app-1-5-r3", "app-1"));
		assert!(!belongs_to("podkit-app-12-5", "app-1"));
		assert!(!belongs_to("podkit-app-1-db", "app-1"));
		assert!(!belongs_to("app-1-5", "app-1"));
	}

	#[test]
	fn restored_deadline_in_the_past_is_due_at_once() {
		let now = Instant::now();
		let persisted = |deadline_unix| Persisted {
			services: ["app-1".to_owned()].into(),
			held: BTreeSet::new(),
			deadline_unix,
		};
		assert!(restore(persisted(1_000), now, 5_000).due(now));
		let future = restore(persisted(5_090), now, 5_000);
		assert!(!future.due(now + Duration::from_secs(89)));
		assert!(future.due(now + Duration::from_secs(90)));
	}

	#[test]
	fn persisted_deadline_is_wall_clock_remaining() {
		let now = Instant::now();
		let st = state(
			&["app-1"],
			&["podkit-app-1-5"],
			Some(now + Duration::from_secs(40)),
		);
		let persisted = st.persisted(now, 1_000);
		assert_eq!(persisted.deadline_unix, 1_040);
		assert!(persisted.held.contains("podkit-app-1-5"));
		let past = state(&["app-1"], &[], Some(now));
		assert_eq!(
			past.persisted(now + Duration::from_secs(5), 1_000)
				.deadline_unix,
			1_000
		);
	}
}
