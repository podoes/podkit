//! Where a new resource goes (#246, `docs/placement.md`).
//!
//! [`decide`] is one pure function: candidates and requirements in, one server out, or the
//! constraint that left none. The same inputs always give the same answer. Loading the
//! candidates from the database is in [`service`].

pub mod grants;
pub mod pool;
pub mod routes;
pub mod service;

#[cfg(test)]
mod db_tests;
#[cfg(test)]
mod tests;

use serde::{Deserialize, Serialize};

use crate::ids::ServerId;
use crate::servers::health::State;
use verified::placement as kernel;

/// What a resource without limits counts as, in MB and cores; the UI says so.
pub const DEFAULT_MEMORY_MB: u64 = 256;
pub const DEFAULT_CPU: f64 = 0.25;

/// Live memory use above this share keeps new resources off a server.
pub const MAX_LIVE_MEMORY: f64 = 0.9;

/// How a resource is placed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
#[cfg_attr(feature = "openapi", schemars(rename = "PlacementPolicy"))]
pub enum Policy {
	/// The server it was created with.
	#[default]
	Pinned,
	/// The pool server with the lowest reserved share.
	Spread,
	/// The fullest pool server that still fits.
	Binpack,
}

impl Policy {
	#[must_use]
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Pinned => "pinned",
			Self::Spread => "spread",
			Self::Binpack => "binpack",
		}
	}

	#[must_use]
	pub fn parse(s: &str) -> Option<Self> {
		[Self::Pinned, Self::Spread, Self::Binpack]
			.into_iter()
			.find(|p| p.as_str() == s)
	}
}

/// What a create call asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Where {
	/// This server: one the team owns or was granted.
	Server(ServerId),
	/// Whichever pool server `Policy::Spread` or `Policy::Binpack` picks.
	Auto(Policy),
}

impl Where {
	/// What a request body says: `server_id` alone is a server, `placement` alone (`spread` or
	/// `binpack`) is the pool, and both or neither is a mistake.
	///
	/// # Errors
	/// The sentence to show for a request that says both or neither.
	pub fn from_request(
		server: Option<ServerId>,
		placement: Option<Policy>,
	) -> Result<Self, String> {
		match (server, placement.unwrap_or_default()) {
			(Some(id), Policy::Pinned) => Ok(Self::Server(id)),
			(None, policy @ (Policy::Spread | Policy::Binpack)) => Ok(Self::Auto(policy)),
			(Some(_), _) => Err("Pick a server or let the pool choose, not both.".to_string()),
			(None, Policy::Pinned) => {
				Err("Pick a server, or set placement to spread or binpack.".to_string())
			}
		}
	}
}

impl From<ServerId> for Where {
	fn from(id: ServerId) -> Self {
		Self::Server(id)
	}
}

/// A server as the scheduler sees it. Capacity comes from the hardware snapshot; `None` means
/// the agent has not reported one yet, and such a server is never picked.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
	pub id: ServerId,
	pub name: String,
	pub health: State,
	pub draining: bool,
	pub memory_mb: Option<u64>,
	pub cpu_threads: Option<u32>,
	pub gpus: u32,
	/// Sum of the memory limits of everything on it, from every team.
	pub reserved_memory_mb: u64,
	pub reserved_cpu: f64,
	/// Share of RAM in use at the latest sample, `0.0..=1.0`; `None` without a sample.
	pub live_memory: Option<f64>,
}

/// What the new resource needs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Requirements {
	pub memory_mb: u64,
	pub cpu: f64,
	pub gpu: bool,
}

/// The server chosen and why, as one sentence for the resource page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
	pub server: ServerId,
	pub why: String,
}

/// The constraint that removed the last candidate, worded for the person who hit it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct NoFit(pub String);

/// Picks a server for `policy`, which is `Spread` or `Binpack` (`Pinned` has nothing to
/// decide and returns the first candidate that passes, for a caller that wants the checks).
///
/// A server is dropped, in this order, when it is not `healthy`, is draining, lacks a GPU the
/// resource needs, has no hardware snapshot, lacks the unreserved memory or CPU, or has more
/// than 90 % of its RAM in use. `Spread` takes the lowest reserved memory share, `Binpack`
/// the highest; ties go to the lower id.
///
/// The choice is made by `verified::placement::pick`, which is proven to return a server that
/// passes every check whenever one does, and the best of them. The two comparisons of `f64`
/// (the CPU left, the live memory use) are made here and handed to it as booleans.
///
/// # Errors
/// [`NoFit`] naming the first constraint after which no candidate was left.
pub fn decide(
	candidates: &[Candidate],
	need: &Requirements,
	policy: Policy,
) -> Result<Choice, NoFit> {
	let slots: Vec<kernel::Slot> = candidates.iter().map(|c| slot(c, need)).collect();
	match kernel::pick(&slots, need.memory_mb, policy == Policy::Binpack) {
		kernel::Verdict::NoServers => {
			Err(NoFit("The environment's pool has no servers.".to_string()))
		}
		kernel::Verdict::Refuse(stage) => Err(NoFit(refusal(stage, need))),
		kernel::Verdict::Pick { index, fitting } => {
			let best = &candidates[index];
			let verdict = match policy {
				Policy::Binpack => "the fullest that still fits",
				Policy::Spread | Policy::Pinned => "the least reserved",
			};
			Ok(Choice {
				server: best.id,
				why: format!(
					"{}: {verdict} of {fitting} fitting ({} of {} MB reserved, needs {} MB).",
					best.name,
					best.reserved_memory_mb,
					best.memory_mb.unwrap_or(0),
					need.memory_mb,
				),
			})
		}
	}
}

/// What the kernel needs of a candidate: its facts, and the answers of the two checks that
/// compare `f64`.
fn slot(c: &Candidate, need: &Requirements) -> kernel::Slot {
	kernel::Slot {
		id: c.id.0,
		healthy: c.health == State::Healthy,
		draining: c.draining,
		gpu_ok: !need.gpu || c.gpus > 0,
		memory_mb: c.memory_mb,
		has_cpu_threads: c.cpu_threads.is_some(),
		reserved_memory_mb: c.reserved_memory_mb,
		cpu_fits: c
			.cpu_threads
			.is_some_and(|threads| c.reserved_cpu + need.cpu <= f64::from(threads)),
		live_ok: c.live_memory.is_none_or(|m| m <= MAX_LIVE_MEMORY),
	}
}

/// The sentence for the check, numbered as in `verified::placement::Verdict::Refuse`, that left
/// no server.
fn refusal(stage: u8, need: &Requirements) -> String {
	match stage {
		0 => "No server in the pool is healthy.".to_string(),
		1 => "Every healthy server in the pool is being drained.".to_string(),
		2 => "No server in the pool that is up has a GPU.".to_string(),
		3 => "No server in the pool has reported its hardware yet, so its room is unknown."
			.to_string(),
		4 => format!(
			"No server in the pool has {} MB and {} CPU unreserved.",
			need.memory_mb, need.cpu
		),
		_ => "Every server in the pool that has room is above 90 % memory use.".to_string(),
	}
}
