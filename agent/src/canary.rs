//! Canary rollouts on podgate (`docs/canary.md`).
//!
//! A deploy with a canary starts the new containers as their own revision next to the old
//! ones and labels them `podgate.canary`. podgate then gives that revision a growing share of the
//! new sessions while its `5xx` rate stays under the limit. podgate has two ways to say how it
//! went and no event for the good one:
//!
//! - a regression is the `canary_regressed` event (the agent keeps it in its log) and
//!   `regressed` in the app's overview;
//! - a promotion is the share reaching `100` in `GET /v1/overview`. Judging stops there.
//!
//! [`wait`] follows both until one decides, and [`decide`] is the whole decision.

use std::io;
use std::path::Path;
use std::time::Duration;

use proto::{Canary, DeploySpec, Event, PodgateEvent, Stream};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::podman::Podman;
use crate::supervisor::Supervisor;

/// How often the overview and the agent's event log are read.
const TICK: Duration = Duration::from_secs(1);
/// Slack on top of the time the ramp needs: the first judgment, a slow start, a busy proxy.
const SLACK_SECS: u64 = 300;
/// How long podgate may take to show the canary after its containers are healthy. A canary it
/// refuses (no serving old revision to share traffic with, a label it rejects) never shows.
const SHOW_WITHIN: Duration = Duration::from_secs(30);
/// How long a regression the overview shows waits for its event, which carries the figure.
const EVENT_WITHIN: Duration = Duration::from_secs(5);
/// The label that makes a revision a canary; a container that carries it outside a deploy is
/// left over.
pub const LABEL: &str = "podgate.canary";
/// The label every container podkit runs carries; the sweep only touches those.
const SERVICE_LABEL: &str = "podkit.service";

/// The canary revision of a deployment: the revision of its final containers with a `c`.
#[must_use]
pub fn revision(instance_id: i64) -> String {
	format!("d-{instance_id}c")
}

/// The name of canary replica `index` (0-based). Not an instance name
/// ([`crate::replicas::is_instance`]): the canary is not what a later deploy replaces.
#[must_use]
pub fn name(service: &str, instance_id: i64, index: usize) -> String {
	if index == 0 {
		format!("podkit-{service}-canary-{instance_id}")
	} else {
		format!("podkit-{service}-canary-{instance_id}-r{}", index + 1)
	}
}

/// podgate's app id of `service`.
#[must_use]
pub fn app_id(service: &str) -> String {
	format!("podkit-{service}")
}

/// The value of `podgate.canary`: every field is required and none may be added.
#[must_use]
pub fn policy_label(revision: &str, canary: &Canary) -> String {
	json!({
		"revision": revision,
		"step_percent": canary.step_percent,
		"interval_secs": canary.interval_secs,
		"max_error_permille": canary.max_error_permille,
	})
	.to_string()
}

/// Makes the labels of a final container the labels of a canary one: its own revision, and the
/// policy.
pub fn relabel(labels: &mut Vec<(String, String)>, revision: &str, canary: &Canary) {
	for (key, value) in labels.iter_mut() {
		if key == "podgate.revision" {
			revision.clone_into(value);
		}
	}
	labels.push((LABEL.to_owned(), policy_label(revision, canary)));
}

/// Refuses a canary that cannot work with the rest of the spec.
///
/// # Errors
/// A message for the deploy log.
pub fn validate(spec: &DeploySpec) -> Result<(), String> {
	let Some(canary) = &spec.canary else {
		return Ok(());
	};
	if spec.ingress.proxy != proto::Proxy::Podgate {
		return Err("Canary rollouts need podgate on this server.".to_string());
	}
	if spec.routing.is_none() || spec.container_port.is_none() {
		return Err("Canary rollouts need a routed service.".to_string());
	}
	if spec.strategy != proto::Strategy::Rolling {
		return Err(
			"Canary rollouts need the old and the new container side by side, which an application with a volume of its own cannot have."
				.to_string(),
		);
	}
	if spec.sleep.is_some() {
		return Err("Canary rollouts and sleeping when idle cannot be combined.".to_string());
	}
	if !(1..=100).contains(&canary.step_percent)
		|| canary.interval_secs == 0
		|| !(1..=1000).contains(&canary.max_error_permille)
	{
		return Err(
			"A canary gains 1 to 100 percent every 1 second or more and is pulled back at 1 to 1000 errors per thousand."
				.to_string(),
		);
	}
	Ok(())
}

/// What the deploy log says when a canary starts.
#[must_use]
pub fn summary(canary: &Canary) -> String {
	format!(
		"the canary starts at {step}% of new sessions, gains {step}% every {}s and is pulled back at {}\u{2030} errors",
		canary.interval_secs,
		canary.max_error_permille,
		step = canary.step_percent,
	)
}

/// How long a canary may take: every step it needs, one interval each, and slack.
#[must_use]
pub fn timeout(canary: &Canary) -> Duration {
	let steps = u64::from(100_u32.div_ceil(canary.step_percent.max(1)));
	Duration::from_secs(steps * u64::from(canary.interval_secs) + SLACK_SECS)
}

/// The canary of an app as podgate's overview shows it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Status {
	/// The canary revision.
	pub revision: String,
	/// Percent of new sessions it gets now; `0` once regressed.
	pub share_percent: u8,
	/// It breached its error limit and was pulled back.
	pub regressed: bool,
}

/// What one look at podgate says, and how long the canary has been shown or not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Look<'a> {
	/// The canary of the app, `None` while podgate does not show one.
	pub status: Option<&'a Status>,
	/// The `canary_regressed` event of this revision, with its figure.
	pub event: Option<u64>,
	/// How long podgate has not shown a canary of this revision.
	pub unseen: Duration,
	/// How long the overview has shown a regression without its event.
	pub regressed_for: Duration,
	/// How long the rollout has run.
	pub elapsed: Duration,
}

/// What the deploy does next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
	/// Look again.
	Wait,
	/// The canary reached every session.
	Promote,
	/// Pull it back and fail the deploy with this message.
	RollBack(String),
}

fn rolled_back(permille: u64, canary: &Canary) -> Step {
	Step::RollBack(format!(
		"Canary rolled back: {permille}\u{2030} errors, limit {}\u{2030}",
		canary.max_error_permille
	))
}

/// The decision for one look. A regression wins over everything, then a canary that finished,
/// then the clock.
#[must_use]
pub fn decide(canary: &Canary, revision: &str, look: &Look<'_>) -> Step {
	if let Some(permille) = look.event {
		return rolled_back(permille, canary);
	}
	let mine = look.status.filter(|s| s.revision == revision);
	if let Some(status) = mine {
		if status.regressed {
			// The event is a moment behind the overview; without it the figure is unknown.
			return if look.regressed_for >= EVENT_WITHIN {
				Step::RollBack(format!(
					"Canary rolled back: errors over the limit of {}\u{2030}",
					canary.max_error_permille
				))
			} else {
				Step::Wait
			};
		}
		if status.share_percent >= 100 {
			return Step::Promote;
		}
	} else if look.unseen >= SHOW_WITHIN {
		return Step::RollBack(
			"Canary rolled back: podgate does not show the canary revision (is the previous revision still serving?)"
				.to_owned(),
		);
	}
	if look.elapsed >= timeout(canary) {
		return Step::RollBack("Canary did not finish in time".to_owned());
	}
	Step::Wait
}

/// The canary of `app` from podgate's overview; `None` while it shows none.
///
/// # Errors
/// The admin socket does not answer or says something that is not an overview.
pub async fn status(socket: &Path, app: &str) -> io::Result<Option<Status>> {
	let (code, body) = crate::podgate_events::get(
		socket,
		&format!("/v1/overview?section=apps&limit=1&app={app}"),
	)
	.await?;
	if code != 200 {
		return Err(io::Error::other(format!("podgate answered {code}")));
	}
	parse_status(&body)
}

fn parse_status(body: &[u8]) -> io::Result<Option<Status>> {
	#[derive(Deserialize)]
	struct Apps {
		#[serde(default)]
		items: Vec<App>,
	}
	#[derive(Deserialize)]
	struct App {
		canary: Option<Status>,
	}
	#[derive(Deserialize)]
	struct Overview {
		apps: Option<Apps>,
	}
	let overview: Overview =
		serde_json::from_slice(body).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
	Ok(overview
		.apps
		.and_then(|apps| apps.items.into_iter().next())
		.and_then(|app| app.canary))
}

/// The `canary_regressed` figure of `revision` in the agent's log after `seq`, and the new
/// position.
fn regression(app: &str, revision: &str, seq: u64) -> (Option<u64>, u64) {
	let Ok(events) = crate::podgate_events::log().after(seq) else {
		return (None, seq);
	};
	let found = events.events.iter().find_map(|record| match &record.event {
		PodgateEvent::CanaryRegressed {
			app: a,
			revision: r,
			error_permille,
		} if a == app && r == revision => Some(*error_permille),
		_ => None,
	});
	(found, events.latest.max(seq))
}

/// The position of the agent's event log: events after it are what [`wait`] reads. Take it
/// before the canary starts, so a regression that comes at once is not missed.
#[must_use]
pub fn mark() -> u64 {
	crate::podgate_events::log()
		.after(u64::MAX)
		.map_or(0, |events| events.latest)
}

/// Follows the canary of `spec` until it is promoted or has to go. `seq` is a [`mark`].
///
/// # Errors
/// The message the deploy fails with: a regression, the time that ran out, podgate not showing
/// the canary, or the client going away.
pub async fn wait(
	data_dir: &Path,
	spec: &DeploySpec,
	canary: &Canary,
	mut seq: u64,
	tx: &mpsc::Sender<Event>,
) -> Result<(), String> {
	let socket = data_dir.join("podgate/run/admin.sock");
	let app = app_id(&spec.service);
	let revision = revision(spec.instance_id);
	let start = Instant::now();
	let mut unseen_since = start;
	let mut regressed_since: Option<Instant> = None;
	let mut share = None;
	loop {
		tokio::time::sleep(TICK).await;
		let (event, next) = regression(&app, &revision, seq);
		seq = next;
		let seen = match status(&socket, &app).await {
			Ok(seen) => seen,
			Err(e) => {
				tracing::warn!(error = %e, "reading podgate's overview failed");
				None
			}
		};
		let mine = seen.as_ref().filter(|s| s.revision == revision);
		if mine.is_some() {
			unseen_since = Instant::now();
		}
		match mine {
			Some(s) if s.regressed => {
				regressed_since.get_or_insert_with(Instant::now);
			}
			_ => regressed_since = None,
		}
		if let Some(s) = mine
			&& share != Some(s.share_percent)
			&& !s.regressed
		{
			share = Some(s.share_percent);
			crate::deploy::log(
				tx,
				Stream::System,
				format!("canary serves {}% of new sessions", s.share_percent),
			)
			.await?;
		}
		let now = Instant::now();
		let look = Look {
			status: seen.as_ref(),
			event,
			unseen: now - unseen_since,
			regressed_for: regressed_since.map_or(Duration::ZERO, |t| now - t),
			elapsed: now - start,
		};
		match decide(canary, &revision, &look) {
			Step::Wait => {}
			Step::Promote => return Ok(()),
			Step::RollBack(message) => return Err(message),
		}
	}
}

/// Removes the canary containers of podkit's services that a restart left behind: the deploy that waited on them died
/// with the agent, and podgate would keep ramping a revision nobody judges.
pub async fn sweep(podman: &Podman, supervisor: &Supervisor) {
	let left = match podman
		.containers_with_labels(&[LABEL.to_owned(), SERVICE_LABEL.to_owned()])
		.await
	{
		Ok(left) => left,
		Err(e) => {
			tracing::warn!(error = %e, "listing canary containers failed");
			return;
		}
	};
	for name in left.iter().filter_map(crate::podman::summary_name) {
		tracing::info!(container = %name, "removing a canary container a restart left behind");
		supervisor.remove(name).await;
		if let Err(e) = podman.remove(name).await {
			tracing::warn!(container = %name, error = %e, "remove failed");
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const CANARY: Canary = Canary {
		step_percent: 20,
		interval_secs: 30,
		max_error_permille: 20,
	};

	fn status(revision: &str, share_percent: u8, regressed: bool) -> Status {
		Status {
			revision: revision.to_owned(),
			share_percent,
			regressed,
		}
	}

	fn look(status: Option<&Status>) -> Look<'_> {
		Look {
			status,
			event: None,
			unseen: Duration::ZERO,
			regressed_for: Duration::ZERO,
			elapsed: Duration::from_secs(10),
		}
	}

	#[test]
	fn the_label_carries_exactly_the_four_fields_podgate_reads() {
		let label: serde_json::Value =
			serde_json::from_str(&policy_label("d-7c", &CANARY)).unwrap();
		assert_eq!(
			label,
			json!({"revision": "d-7c", "step_percent": 20, "interval_secs": 30, "max_error_permille": 20})
		);
	}

	#[test]
	fn the_canary_gets_its_own_revision_and_the_policy() {
		let mut labels = vec![
			("podkit.service".to_owned(), "app-1".to_owned()),
			("podgate.revision".to_owned(), "d-7".to_owned()),
		];
		relabel(&mut labels, &revision(7), &CANARY);
		assert_eq!(
			labels[1],
			("podgate.revision".to_owned(), "d-7c".to_owned())
		);
		assert_eq!(labels[2].0, "podgate.canary");
		assert!(labels[2].1.contains(r#""revision":"d-7c""#));
	}

	#[test]
	fn the_time_allowed_is_every_step_plus_slack() {
		let secs = |step_percent, interval_secs| {
			timeout(&Canary {
				step_percent,
				interval_secs,
				max_error_permille: 20,
			})
			.as_secs()
		};
		assert_eq!(secs(20, 30), 5 * 30 + 300);
		assert_eq!(secs(30, 10), 4 * 10 + 300);
		assert_eq!(secs(100, 1), 301);
		assert_eq!(secs(1, 60), 100 * 60 + 300);
	}

	#[test]
	fn canary_containers_are_not_instances_of_the_service() {
		let rest = |name: &str| name.strip_prefix("podkit-app-1-").unwrap().to_owned();
		assert_eq!(name("app-1", 7, 0), "podkit-app-1-canary-7");
		assert_eq!(name("app-1", 7, 1), "podkit-app-1-canary-7-r2");
		assert!(!crate::replicas::is_instance(&rest(&name("app-1", 7, 0))));
		assert!(!crate::replicas::is_instance(&rest(&name("app-1", 7, 1))));
	}

	#[test]
	fn a_regression_rolls_back_with_its_figure() {
		let s = status("d-7c", 40, false);
		let step = decide(
			&CANARY,
			"d-7c",
			&Look {
				event: Some(45),
				..look(Some(&s))
			},
		);
		assert_eq!(
			step,
			Step::RollBack("Canary rolled back: 45\u{2030} errors, limit 20\u{2030}".to_owned())
		);
	}

	#[test]
	fn a_regression_the_overview_shows_waits_for_its_event_then_goes_without_it() {
		let s = status("d-7c", 0, true);
		assert_eq!(decide(&CANARY, "d-7c", &look(Some(&s))), Step::Wait);
		let late = Look {
			regressed_for: EVENT_WITHIN,
			..look(Some(&s))
		};
		assert_eq!(
			decide(&CANARY, "d-7c", &late),
			Step::RollBack("Canary rolled back: errors over the limit of 20\u{2030}".to_owned())
		);
	}

	#[test]
	fn a_canary_at_a_hundred_percent_is_promoted() {
		let s = status("d-7c", 100, false);
		assert_eq!(decide(&CANARY, "d-7c", &look(Some(&s))), Step::Promote);
		let partway = status("d-7c", 80, false);
		assert_eq!(decide(&CANARY, "d-7c", &look(Some(&partway))), Step::Wait);
	}

	#[test]
	fn another_revisions_canary_is_not_ours() {
		let other = status("d-6c", 100, false);
		assert_eq!(decide(&CANARY, "d-7c", &look(Some(&other))), Step::Wait);
		let shown_late = Look {
			unseen: SHOW_WITHIN,
			..look(Some(&other))
		};
		assert!(matches!(
			decide(&CANARY, "d-7c", &shown_late),
			Step::RollBack(m) if m.contains("does not show")
		));
	}

	#[test]
	fn time_running_out_rolls_back_and_promotion_still_wins_at_the_last_moment() {
		let partway = status("d-7c", 60, false);
		let out = Look {
			elapsed: timeout(&CANARY),
			..look(Some(&partway))
		};
		assert_eq!(
			decide(&CANARY, "d-7c", &out),
			Step::RollBack("Canary did not finish in time".to_owned())
		);
		let done = status("d-7c", 100, false);
		let out = Look {
			elapsed: timeout(&CANARY),
			..look(Some(&done))
		};
		assert_eq!(decide(&CANARY, "d-7c", &out), Step::Promote);
	}

	#[test]
	fn the_overview_answer_gives_the_canary_or_none() {
		let with = br#"{"apps":{"total":1,"items":[{"id":"podkit-app-1","canary":
			{"revision":"d-7c","share_percent":40,"regressed":false,"step_percent":20,
			"interval_secs":30,"max_error_permille":20}}]}}"#;
		assert_eq!(parse_status(with).unwrap(), Some(status("d-7c", 40, false)));
		let without = br#"{"apps":{"total":1,"items":[{"id":"podkit-app-1"}]}}"#;
		assert_eq!(parse_status(without).unwrap(), None);
		assert_eq!(
			parse_status(br#"{"apps":{"total":0,"items":[]}}"#).unwrap(),
			None
		);
		assert!(parse_status(b"nope").is_err());
	}
}
