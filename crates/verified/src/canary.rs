//! The arithmetic of a canary rollout, with the proofs that it cannot loop forever, overflow or
//! hand a rollout no time.
//!
//! `podkit_core::canary` and the agent build on this module. A canary gives the new revision
//! `step_percent` of the sessions first and adds that much every `interval_secs`, so it needs
//! [`steps`] intervals to reach 100 percent. A rollout holds one of its server's job places for as
//! long as it runs, which is why [`MAX_RAMP_SECS`] bounds it.
//!
//! Proven by `scripts/verus.sh`:
//! - `steps(step)` is the fewest steps that reach 100 percent: `steps` of them do, one fewer does
//!   not. The ramp never skips a step and never needs more than 100 (a step of `0` counts as `1`).
//! - `ramp_secs` and `timeout_secs` never overflow for any `u32` step and interval, and
//!   `timeout_secs` is never below the slack, so a rollout is never given a zero deadline.
//! - `ramp_fits` is true exactly when the ramp is within [`MAX_RAMP_SECS`], and then the timeout is
//!   within [`MAX_TIMEOUT_SECS`].
//! - `apply` keeps the policy for `Keep`, turns it off for `Clear`, and for `Set` takes each field
//!   from the patch and otherwise from the stored policy (or the default); a patch of valid
//!   fields over a valid policy gives a valid policy.
#![allow(missing_docs, clippy::all, clippy::pedantic)]

use vstd::prelude::*;

verus! {

/// Seconds a rollout may run on top of the ramp itself.
pub const SLACK_S: u64 = 300;

/// The longest ramp a policy may have: 24 hours.
pub const MAX_RAMP_SECS: u64 = 86_400;

/// The most a rollout may add to the deploy deadline: the longest ramp plus its slack.
pub const MAX_TIMEOUT_SECS: u64 = 86_700;

/// The step with a `0` taken as `1`.
pub open spec fn step_of(step: u32) -> int {
	if step == 0 { 1 } else { step as int }
}

/// `ceil(100 / step)`.
pub open spec fn steps_spec(step: u32) -> int {
	99int / step_of(step) + 1
}

/// The ramp: every step takes one interval.
pub open spec fn ramp_spec(step: u32, interval: u32) -> int {
	steps_spec(step) * (interval as int)
}

/// How many intervals a ramp of `step` percent needs to reach 100: `ceil(100 / step)`.
pub fn steps(step: u32) -> (n: u32)
	ensures
		n == steps_spec(step),
		1 <= n <= 100,
		n * step_of(step) >= 100,
		(n - 1) * step_of(step) < 100,
{
	let s: u32 = if step == 0 { 1 } else { step };
	let n = 99u32 / s + 1;
	proof {
		let q = (99u32 / s) as int;
		let r = (99u32 % s) as int;
		assert(99 == s * q + r) by (nonlinear_arith)
			requires
				q == 99int / (s as int),
				r == 99int % (s as int),
				s >= 1,
		;
		assert(n * s >= 100 && (n - 1) * s < 100) by (nonlinear_arith)
			requires
				99 == s * q + r,
				0 <= r < s,
				n == q + 1,
				s >= 1,
		;
		assert(q <= 99) by (nonlinear_arith)
			requires
				99 == s * q + r,
				0 <= r < s,
				s >= 1,
				q >= 0,
		;
	}
	n
}

/// Seconds the ramp takes.
pub fn ramp_secs(step: u32, interval: u32) -> (t: u64)
	ensures
		t == ramp_spec(step, interval),
		t <= 429_496_729_500u64,
{
	let n = steps(step);
	proof {
		assert((n as int) * (interval as int) <= 100 * 0xffff_ffffint) by (nonlinear_arith)
			requires
				0 <= n <= 100,
				0 <= interval <= 0xffff_ffffint,
		;
	}
	(n as u64) * (interval as u64)
}

/// The longest a rollout may run before it is rolled back: the ramp plus the slack for the start.
pub fn timeout_secs(step: u32, interval: u32) -> (t: u64)
	ensures
		t == ramp_spec(step, interval) + SLACK_S,
		t >= SLACK_S,
{
	let ramp = ramp_secs(step, interval);
	ramp + SLACK_S
}

/// Whether the ramp is short enough to be allowed.
pub fn ramp_fits(step: u32, interval: u32) -> (r: bool)
	ensures
		r <==> ramp_spec(step, interval) <= MAX_RAMP_SECS,
		r ==> ramp_spec(step, interval) + SLACK_S <= MAX_TIMEOUT_SECS,
{
	ramp_secs(step, interval) <= MAX_RAMP_SECS
}

/// A percent step podgate accepts.
pub fn step_valid(step: u32) -> (r: bool)
	ensures
		r <==> 1 <= step <= 100,
{
	1 <= step && step <= 100
}

/// An interval in seconds podgate accepts.
pub fn interval_valid(interval: u32) -> (r: bool)
	ensures
		r <==> 1 <= interval <= 86_400,
{
	1 <= interval && interval <= 86_400
}

/// An error limit per thousand requests podgate accepts.
pub fn permille_valid(permille: u32) -> (r: bool)
	ensures
		r <==> 1 <= permille <= 1000,
{
	1 <= permille && permille <= 1000
}

/// How a canary ramps up and when it is pulled back: podgate's `podgate.canary` fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
	pub step_percent: u32,
	pub interval_secs: u32,
	pub max_error_permille: u32,
}

/// Each field of a policy within what podgate accepts.
pub open spec fn valid(p: Policy) -> bool {
	&&& 1 <= p.step_percent <= 100
	&&& 1 <= p.interval_secs <= 86_400
	&&& 1 <= p.max_error_permille <= 1000
}

/// What a canary starts from when the request names no value.
pub const DEFAULT: Policy = Policy { step_percent: 20, interval_secs: 30, max_error_permille: 20 };

/// The fields of a policy a request changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Patch {
	pub step_percent: Option<u32>,
	pub interval_secs: Option<u32>,
	pub max_error_permille: Option<u32>,
}

/// A change to the canary: left out keeps it, `Clear` turns it off, `Set` turns it on with the
/// fields it names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
	Keep,
	Clear,
	Set(Patch),
}

/// Each field of a patch is a valid value or left out.
pub open spec fn patch_valid(p: Patch) -> bool {
	&&& p.step_percent matches Some(v) ==> 1 <= v <= 100
	&&& p.interval_secs matches Some(v) ==> 1 <= v <= 86_400
	&&& p.max_error_permille matches Some(v) ==> 1 <= v <= 1000
}

/// `current` with `change` applied.
pub fn apply(change: Change, current: Option<Policy>) -> (r: Option<Policy>)
	ensures
		change is Keep ==> r == current,
		change is Clear ==> r == None::<Policy>,
		change is Set ==> r is Some,
		change is Set ==> {
			let patch = change->Set_0;
			let base = match current {
				Some(p) => p,
				None => DEFAULT,
			};
			let p = r->Some_0;
			&&& p.step_percent == match patch.step_percent {
				Some(v) => v,
				None => base.step_percent,
			}
			&&& p.interval_secs == match patch.interval_secs {
				Some(v) => v,
				None => base.interval_secs,
			}
			&&& p.max_error_permille == match patch.max_error_permille {
				Some(v) => v,
				None => base.max_error_permille,
			}
		},
		// A patch of valid fields over a valid stored policy, or over none, is valid.
		(change is Set && patch_valid(change->Set_0) && (current matches Some(c) ==> valid(c)))
			==> valid(r->Some_0),
{
	match change {
		Change::Keep => current,
		Change::Clear => None,
		Change::Set(patch) => {
			let base = match current {
				Some(p) => p,
				None => DEFAULT,
			};
			Some(
				Policy {
					step_percent: match patch.step_percent {
						Some(v) => v,
						None => base.step_percent,
					},
					interval_secs: match patch.interval_secs {
						Some(v) => v,
						None => base.interval_secs,
					},
					max_error_permille: match patch.max_error_permille {
						Some(v) => v,
						None => base.max_error_permille,
					},
				},
			)
		},
	}
}

} // verus!
