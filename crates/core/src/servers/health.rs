//! How reachable a server is over time (#245, `docs/server-health.md`).
//!
//! `servers.status` flips on one failed check. This is the state beside it that does not:
//! `healthy`, then `suspect` after a failed check, then `down` once nothing has answered for
//! the grace window, then `recovering` after the first answer, then `healthy` again. Nothing
//! reacts to `down` yet; placement and failover (#246, #248) read it.
//!
//! The rules are pure ([`after_success`], [`after_failure`], [`guard_holds`]) and take the
//! time as an argument, so a test moves a clock instead of waiting. They are proven in
//! `verified::health`; the three functions here only convert to and from it. [`record`] applies one
//! sweep's checks to the database.

use std::collections::HashMap;
use std::net::IpAddr;

use serde::{Deserialize, Serialize};
use sqlx::PgExecutor;
use time::{Duration, OffsetDateTime};
use verified::health::{self as kernel, Health};

use crate::audit::{self, Diff, Target};
use crate::ids::{ServerId, TeamId};
use crate::state::AppState;

pub const DEFAULT_GRACE_S: i32 = 180;
pub const MIN_GRACE_S: i32 = 60;
pub const MAX_GRACE_S: i32 = 1800;

/// Where a server is, as far as the control plane can tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", schemars(rename = "ServersHealthState"))]
pub enum State {
	/// Answered the last check.
	Healthy,
	/// Missed a check; not long enough to say it is gone.
	Suspect,
	/// Nothing has answered for the grace window.
	Down,
	/// Answered after being down; one more answer makes it healthy, a miss sends it down again.
	Recovering,
}

impl State {
	#[must_use]
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Healthy => "healthy",
			Self::Suspect => "suspect",
			Self::Down => "down",
			Self::Recovering => "recovering",
		}
	}

	#[must_use]
	pub fn parse(s: &str) -> Option<Self> {
		[Self::Healthy, Self::Suspect, Self::Down, Self::Recovering]
			.into_iter()
			.find(|state| state.as_str() == s)
	}
}

impl From<State> for Health {
	fn from(state: State) -> Self {
		match state {
			State::Healthy => Self::Healthy,
			State::Suspect => Self::Suspect,
			State::Down => Self::Down,
			State::Recovering => Self::Recovering,
		}
	}
}

impl From<Health> for State {
	fn from(health: Health) -> Self {
		match health {
			Health::Healthy => Self::Healthy,
			Health::Suspect => Self::Suspect,
			Health::Down => Self::Down,
			Health::Recovering => Self::Recovering,
		}
	}
}

/// The state after a check that succeeded. A server that was down passes through
/// `Recovering`; any other becomes `Healthy` at once, so a missed check is a blip.
#[must_use]
pub fn after_success(current: Option<State>) -> State {
	kernel::after_success(current.map(Into::into)).into()
}

/// The state after a check that failed, or `None` for a server that never answered (it has no
/// state to move).
///
/// `silent_for` is the time since the last success and `grace` the window after which a
/// suspect server is down. `held` keeps a server out of `Down` because most of its team is out
/// of reach at once ([`guard_holds`]).
#[must_use]
pub fn after_failure(
	current: Option<State>,
	silent_for: Duration,
	grace: Duration,
	held: bool,
) -> Option<State> {
	kernel::after_failure(current.map(Into::into), silent_for >= grace, held).map(Into::into)
}

/// Whether so many of a team's servers failed this sweep that the fault is more likely podkit's
/// own network than the servers. More than half, with at least two to compare: a lone server
/// has nobody to be compared with and goes down after its grace window like any other.
#[must_use]
pub fn guard_holds(checked: usize, failed: usize) -> bool {
	kernel::guard_holds(checked, failed)
}

/// What the control plane knows of a server's reachability, and the two settings beside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Availability {
	/// `None` until the server has answered once.
	pub state: Option<State>,
	pub since: Option<OffsetDateTime>,
	pub last_seen_at: Option<OffsetDateTime>,
	/// Set while the team-wide guard keeps this server from going down.
	pub held_since: Option<OffsetDateTime>,
	pub grace_s: i32,
	pub private_address: Option<IpAddr>,
}

#[derive(sqlx::FromRow)]
struct Row {
	id: ServerId,
	health: Option<String>,
	health_since: Option<OffsetDateTime>,
	last_seen_at: Option<OffsetDateTime>,
	health_held_since: Option<OffsetDateTime>,
	failover_grace_s: i32,
	private_address: Option<String>,
}

impl From<Row> for Availability {
	fn from(row: Row) -> Self {
		Self {
			state: row.health.as_deref().and_then(State::parse),
			since: row.health_since,
			last_seen_at: row.last_seen_at,
			held_since: row.health_held_since,
			grace_s: row.failover_grace_s,
			private_address: row.private_address.as_deref().and_then(|a| a.parse().ok()),
		}
	}
}

/// One server's availability; `None` when it does not exist.
///
/// # Errors
/// The query fails.
pub async fn get(
	db: impl PgExecutor<'_>,
	id: ServerId,
) -> Result<Option<Availability>, sqlx::Error> {
	Ok(sqlx::query_as::<_, Row>(
		"SELECT id, health, health_since, last_seen_at, health_held_since, failover_grace_s, \
		 private_address FROM servers WHERE id = $1",
	)
	.bind(id)
	.fetch_optional(db)
	.await?
	.map(Availability::from))
}

/// The availability of every server of `team`.
///
/// # Errors
/// The query fails.
pub async fn for_team(
	db: impl PgExecutor<'_>,
	team: TeamId,
) -> Result<HashMap<ServerId, Availability>, sqlx::Error> {
	Ok(sqlx::query_as::<_, Row>(
		"SELECT id, health, health_since, last_seen_at, health_held_since, failover_grace_s, \
		 private_address FROM servers WHERE team_id = $1",
	)
	.bind(team)
	.fetch_all(db)
	.await?
	.into_iter()
	.map(|row| (row.id, Availability::from(row)))
	.collect())
}

/// A private address: an IP other servers can reach, not a name and not a wildcard.
///
/// # Errors
/// The text is not an IP address, or is the unspecified, multicast or broadcast address.
pub fn parse_private_address(raw: &str) -> Result<Option<IpAddr>, String> {
	let raw = raw.trim();
	if raw.is_empty() {
		return Ok(None);
	}
	let ip: IpAddr = raw
		.parse()
		.map_err(|_| "A private address is an IP address, such as 10.0.0.12.".to_owned())?;
	let broadcast = matches!(ip, IpAddr::V4(v4) if v4.is_broadcast());
	if ip.is_unspecified() || ip.is_multicast() || broadcast {
		return Err(format!(
			"{ip} is not an address a server can be reached at."
		));
	}
	Ok(Some(ip))
}

/// The grace window in seconds, within what the table accepts.
///
/// # Errors
/// `seconds` is outside [`MIN_GRACE_S`] to [`MAX_GRACE_S`].
pub fn check_grace(seconds: i32) -> Result<i32, String> {
	if (MIN_GRACE_S..=MAX_GRACE_S).contains(&seconds) {
		Ok(seconds)
	} else {
		Err(format!(
			"The grace window is between {} and {} minutes.",
			MIN_GRACE_S / 60,
			MAX_GRACE_S / 60
		))
	}
}

/// Stores a server's two settings.
///
/// # Errors
/// The query fails; a second server of the team with the same address violates
/// `servers_team_private_address_key`.
pub async fn save_settings(
	db: impl PgExecutor<'_>,
	id: ServerId,
	private_address: Option<IpAddr>,
	grace_s: i32,
) -> Result<(), sqlx::Error> {
	sqlx::query("UPDATE servers SET private_address = $2, failover_grace_s = $3 WHERE id = $1")
		.bind(id)
		.bind(private_address.map(|a| a.to_string()))
		.bind(grace_s)
		.execute(db)
		.await?;
	Ok(())
}

/// One change of state, as the audit log has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transition {
	pub at: OffsetDateTime,
	/// `unknown` for a server's first answer.
	pub from: String,
	pub to: String,
}

/// The latest `limit` changes of a server's state, newest first. They are read back from the
/// audit log, where [`record`] writes them.
///
/// # Errors
/// The query fails.
pub async fn history(
	db: impl PgExecutor<'_>,
	team: TeamId,
	id: ServerId,
	limit: i64,
) -> Result<Vec<Transition>, sqlx::Error> {
	let rows = sqlx::query_as::<_, (OffsetDateTime, serde_json::Value)>(
		"SELECT created_at, diff FROM audit_events \
		 WHERE team_id = $1 AND target_kind = 'server' AND target_id = $2 \
			AND action = 'server.health' \
		 ORDER BY created_at DESC, id DESC LIMIT $3",
	)
	.bind(team)
	.bind(id)
	.bind(limit)
	.fetch_all(db)
	.await?;
	Ok(rows
		.into_iter()
		.map(|(at, diff)| {
			let field = |key: &str| diff[key].as_str().unwrap_or("unknown").to_owned();
			Transition {
				at,
				from: field("from"),
				to: field("to"),
			}
		})
		.collect())
}

/// One server's check in a sweep.
#[derive(Debug, Clone)]
pub struct Probed {
	pub server: ServerId,
	pub team: TeamId,
	pub name: String,
	/// The agent answered.
	pub reached: bool,
}

/// A change of state [`record`] made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
	pub server: ServerId,
	pub from: Option<State>,
	pub to: State,
}

fn label(state: Option<State>) -> &'static str {
	state.map_or("unknown", State::as_str)
}

/// Applies the checks of one sweep at time `now`: moves each server's state, keeps servers
/// out of `down` while most of their team is out of reach, writes every change to the audit
/// log, and raises one alert per team when the guard first holds a server back. Returns what
/// changed.
pub async fn record(state: &AppState, probed: &[Probed], now: OffsetDateTime) -> Vec<Change> {
	let mut by_team: HashMap<TeamId, Vec<&Probed>> = HashMap::new();
	for p in probed {
		by_team.entry(p.team).or_default().push(p);
	}
	let mut changes = Vec::new();
	for (team, servers) in by_team {
		let failed = servers.iter().filter(|p| !p.reached).count();
		let held = guard_holds(servers.len(), failed);
		let mut newly_held = Vec::new();
		for p in servers {
			match apply(state, p, now, held).await {
				Ok((change, newly)) => {
					changes.extend(change);
					if newly {
						newly_held.push(p.name.clone());
					}
				}
				Err(e) => {
					tracing::warn!(server = %p.server, error = %e, "could not record the server's health");
				}
			}
		}
		if !newly_held.is_empty() {
			crate::notifications::hooks::server_health_held(state, team, &newly_held).await;
		}
	}
	changes
}

/// One server. Returns the change of state, if any, and whether the guard began holding it.
async fn apply(
	state: &AppState,
	p: &Probed,
	now: OffsetDateTime,
	guard: bool,
) -> Result<(Option<Change>, bool), sqlx::Error> {
	let Some(before) = get(&state.db, p.server).await? else {
		return Ok((None, false));
	};
	let (next, held_since, newly_held) = if p.reached {
		(Some(after_success(before.state)), None, false)
	} else {
		let silent = now - before.last_seen_at.or(before.since).unwrap_or(now);
		let grace = Duration::seconds(i64::from(before.grace_s));
		let next = after_failure(before.state, silent, grace, guard);
		let deferred = next != after_failure(before.state, silent, grace, false);
		let held_since = deferred.then(|| before.held_since.unwrap_or(now));
		(next, held_since, deferred && before.held_since.is_none())
	};
	let moved = next.is_some() && next != before.state;
	if !moved && held_since == before.held_since && !p.reached {
		return Ok((None, newly_held));
	}
	let since = if moved { Some(now) } else { before.since };
	sqlx::query(
		"UPDATE servers SET health = $2, health_since = $3, health_held_since = $4, \
		 last_seen_at = CASE WHEN $5 THEN $6 ELSE last_seen_at END WHERE id = $1",
	)
	.bind(p.server)
	.bind(next.map(State::as_str))
	.bind(since)
	.bind(held_since)
	.bind(p.reached)
	.bind(now)
	.execute(&state.db)
	.await?;
	let change = match next {
		Some(to) if moved => {
			audit::record(
				&state.db,
				&audit::system(p.team),
				"server.health",
				Target::new("server", p.server).named(&p.name),
				Diff::new()
					.set("from", label(before.state))
					.set("to", to.as_str()),
			)
			.await;
			Some(Change {
				server: p.server,
				from: before.state,
				to,
			})
		}
		_ => None,
	};
	Ok((change, newly_held))
}

#[cfg(test)]
mod tests {
	use super::*;

	const GRACE: Duration = Duration::seconds(180);

	fn fail(current: State, silent: i64, held: bool) -> State {
		after_failure(Some(current), Duration::seconds(silent), GRACE, held).unwrap()
	}

	#[test]
	fn health_one_miss_is_a_blip_and_the_grace_window_makes_it_down() {
		assert_eq!(fail(State::Healthy, 30, false), State::Suspect);
		assert_eq!(fail(State::Suspect, 60, false), State::Suspect);
		assert_eq!(fail(State::Suspect, 179, false), State::Suspect);
		assert_eq!(fail(State::Suspect, 180, false), State::Down);
		assert_eq!(fail(State::Down, 9999, false), State::Down);
	}

	#[test]
	fn health_a_down_server_recovers_through_probation() {
		assert_eq!(after_success(Some(State::Down)), State::Recovering);
		assert_eq!(after_success(Some(State::Recovering)), State::Healthy);
		assert_eq!(after_success(Some(State::Suspect)), State::Healthy);
		assert_eq!(after_success(None), State::Healthy);
		assert_eq!(fail(State::Recovering, 30, false), State::Down);
	}

	#[test]
	fn health_a_server_that_never_answered_has_no_state_to_move() {
		assert_eq!(after_failure(None, GRACE, GRACE, false), None);
	}

	#[test]
	fn health_the_guard_keeps_servers_out_of_down_but_not_out_of_suspect() {
		assert_eq!(fail(State::Healthy, 30, true), State::Suspect);
		assert_eq!(fail(State::Suspect, 600, true), State::Suspect);
		assert_eq!(fail(State::Recovering, 30, true), State::Recovering);
		assert_eq!(fail(State::Down, 600, true), State::Down);
	}

	#[test]
	fn health_the_guard_wants_more_than_half_of_at_least_two() {
		assert!(
			!guard_holds(1, 1),
			"a lone server has nobody to compare with"
		);
		assert!(!guard_holds(4, 2), "half is not more than half");
		assert!(guard_holds(4, 3));
		assert!(guard_holds(2, 2));
		assert!(!guard_holds(2, 1), "one of two is a real outage");
		assert!(!guard_holds(5, 0));
	}

	#[test]
	fn health_a_private_address_is_a_usable_ip() {
		assert_eq!(parse_private_address("  "), Ok(None));
		assert_eq!(
			parse_private_address(" 10.0.0.12 "),
			Ok(Some("10.0.0.12".parse().unwrap()))
		);
		assert!(parse_private_address("fd00::7").is_ok());
		assert!(parse_private_address("127.0.0.2").is_ok());
		for bad in [
			"node-2.lan",
			"10.0.0",
			"10.0.0.12:22",
			"0.0.0.0",
			"::",
			"224.0.0.1",
			"255.255.255.255",
			"10.0.0.0/24",
		] {
			assert!(parse_private_address(bad).is_err(), "{bad}");
		}
	}

	#[test]
	fn health_the_grace_window_is_one_to_thirty_minutes() {
		assert!(check_grace(59).is_err());
		assert_eq!(check_grace(60), Ok(60));
		assert_eq!(check_grace(1800), Ok(1800));
		assert!(check_grace(1801).is_err());
	}
}
