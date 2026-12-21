//! How a server's reachability moves, with the proofs that it moves the way `docs/server-health.md`
//! says.
//!
//! `podkit_core::servers::health` builds on this module. The state beside `servers.status` is
//! `Healthy`, then `Suspect` after a failed check, then `Down` once nothing has answered for the
//! grace window, then `Recovering` after the first answer. Failover and placement read it, so a
//! wrong move either strands a working server or keeps sending work to a dead one.
//!
//! Proven by `scripts/verus.sh`:
//! - A check that succeeded never leaves a server `Suspect` or `Down`: it is `Healthy`, or
//!   `Recovering` when it was `Down` (one success resets the miss count).
//! - A check that failed never makes a server healthier. A `Healthy` server needs two failed
//!   checks to be `Down` (one makes it `Suspect`, and `Down` follows only from `Suspect`).
//!   `Down` is reached only from `Suspect` past the grace window, and a held server (most of its
//!   team failed at once) is never sent down by it.
//! - `guard_holds` is true exactly when at least two servers were checked and more than half
//!   failed, and never for a lone server.
#![allow(missing_docs, clippy::all, clippy::pedantic)]

use vstd::prelude::*;

verus! {

/// Where a server is, as far as the control plane can tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Health {
	/// Answered the last check.
	Healthy,
	/// Missed a check; not long enough to say it is gone.
	Suspect,
	/// Nothing has answered for the grace window.
	Down,
	/// Answered after being down; one more answer makes it healthy, a miss sends it down again.
	Recovering,
}

/// The state after a check that succeeded. A server that was down passes through `Recovering`;
/// any other becomes `Healthy` at once.
pub fn after_success(current: Option<Health>) -> (r: Health)
	ensures
		current == Some(Health::Down) ==> r == Health::Recovering,
		current != Some(Health::Down) ==> r == Health::Healthy,
		r == Health::Healthy || r == Health::Recovering,
{
	match current {
		Some(Health::Down) => Health::Recovering,
		_ => Health::Healthy,
	}
}

/// The state after a check that failed, or `None` for a server that never answered.
///
/// `reached` is whether the time since the last success has reached the grace window; `held`
/// keeps a server out of `Down` because most of its team is out of reach at once.
pub fn after_failure(current: Option<Health>, reached: bool, held: bool) -> (r: Option<Health>)
	ensures
		// A server that never answered has no state to move.
		current == None::<Health> <==> r == None::<Health>,
		// A failure never makes a server healthier.
		r != Some(Health::Healthy),
		// One failure moves a healthy server to suspect only: down needs a second check.
		current == Some(Health::Healthy) ==> r == Some(Health::Suspect),
		// A suspect server goes down only past the grace window and when not held.
		current == Some(Health::Suspect) ==> (r == Some(Health::Down) <==> !held && reached),
		current == Some(Health::Suspect) ==> (r == Some(Health::Suspect) <==> held || !reached),
		// Down stays down until a check succeeds.
		current == Some(Health::Down) ==> r == Some(Health::Down),
		// A recovering server that misses goes down again, unless the team-wide guard holds it.
		current == Some(Health::Recovering) ==> (r == Some(Health::Recovering) <==> held),
		current == Some(Health::Recovering) ==> (r == Some(Health::Down) <==> !held),
		// The guard sends nobody down who was not down.
		held && current != Some(Health::Down) ==> r != Some(Health::Down),
		// Down is reached from nowhere else.
		r == Some(Health::Down) ==> (current == Some(Health::Down) || (current == Some(
			Health::Suspect,
		) && !held && reached) || (current == Some(Health::Recovering) && !held)),
{
	match current {
		None => None,
		Some(Health::Suspect) => {
			if !held && reached {
				Some(Health::Down)
			} else {
				Some(Health::Suspect)
			}
		},
		Some(Health::Recovering) => {
			if held {
				Some(Health::Recovering)
			} else {
				Some(Health::Down)
			}
		},
		Some(Health::Healthy) => Some(Health::Suspect),
		Some(Health::Down) => Some(Health::Down),
	}
}

/// Whether so many of a team's servers failed this sweep that the fault is more likely podkit's
/// own network than the servers: more than half, with at least two to compare.
pub fn guard_holds(checked: usize, failed: usize) -> (r: bool)
	ensures
		r <==> checked >= 2 && failed * 2 > checked,
		checked < 2 ==> !r,
{
	checked >= 2 && failed > checked / 2
}

} // verus!
