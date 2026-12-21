//! Where a new resource goes: the choice among servers, with the proofs that it is a fit and the
//! best one.
//!
//! `podkit_core::placement::decide` builds on this module. It turns each candidate server into a
//! [`Slot`] and asks [`pick`]. What is a floating-point comparison in podkit (the CPU left on a
//! server, its live memory use) is decided by the caller and arrives as a `bool`; everything that
//! is whole numbers (memory, the order of servers by how full they are) is decided here.
//!
//! A slot is dropped, in this order, when it is not healthy, is draining, lacks a GPU the resource
//! needs, has no hardware snapshot, lacks the unreserved memory or CPU, or has too much live
//! memory use. [`depth`] counts how many of those six checks a slot passes in a row.
//!
//! Proven by `scripts/verus.sh`:
//! - `Pick` is a slot that passes all six checks, so it is never over capacity: it has a
//!   hardware snapshot and `reserved + need <= memory`. `fitting` is the number of slots that
//!   pass all six.
//! - If a slot passes all six checks, the verdict is a `Pick`: a server that fits is always
//!   found. Otherwise `Refuse(k)` names the first check `k` after which no slot is left, and
//!   some slot passed the checks before it.
//! - The slot picked is the least reserved share of its memory (`Spread`) or the most
//!   (`Binpack`) among those that pass, ties going to the lower id.
//!
//! The order by reserved share compares `reserved_a * capacity_b` with `reserved_b *
//! capacity_a` in whole numbers. The code this replaced divided as `f64`, which gives the same
//! order whenever both capacities are below 2^26 MB (64 TiB); see `placement::tests`.
#![allow(missing_docs, clippy::all, clippy::pedantic)]

use vstd::prelude::*;

verus! {

/// A server as the scheduler sees it, with the floating-point decisions already made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Slot {
	/// The server's id; the lower one wins a tie.
	pub id: i64,
	/// Its health state is `healthy`.
	pub healthy: bool,
	/// It is being drained.
	pub draining: bool,
	/// The resource needs no GPU, or the server has one.
	pub gpu_ok: bool,
	/// Memory in MB from its hardware snapshot, `None` before the agent reported one.
	pub memory_mb: Option<u64>,
	/// Its hardware snapshot has a CPU thread count.
	pub has_cpu_threads: bool,
	/// Memory reserved by everything on it, in MB.
	pub reserved_memory_mb: u64,
	/// The CPU the resource needs is unreserved.
	pub cpu_fits: bool,
	/// Its live memory use is at most the limit, or there is no sample.
	pub live_ok: bool,
}

/// What `pick` decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
	/// No slots at all.
	NoServers,
	/// No slot was left after the check of this number (0 healthy, 1 draining, 2 GPU, 3
	/// hardware, 4 room, 5 live memory).
	Refuse(u8),
	/// The slot at `index`, one of `fitting` that pass every check.
	Pick { index: usize, fitting: usize },
}

/// The slot has a hardware snapshot.
pub open spec fn hw_known(s: Slot) -> bool {
	s.memory_mb is Some && s.has_cpu_threads
}

/// The slot has `need_mb` MB unreserved, and the CPU.
pub open spec fn has_room(s: Slot, need_mb: u64) -> bool {
	&&& s.memory_mb matches Some(m) && s.reserved_memory_mb + need_mb <= m
	&&& s.cpu_fits
}

/// How many of the checks, in order, the slot passes in a row: `0..=6`.
pub open spec fn depth_spec(s: Slot, need_mb: u64) -> int {
	if !s.healthy {
		0
	} else if s.draining {
		1
	} else if !s.gpu_ok {
		2
	} else if !hw_known(s) {
		3
	} else if !has_room(s, need_mb) {
		4
	} else if !s.live_ok {
		5
	} else {
		6
	}
}

/// The slot passes every check.
pub open spec fn survives(s: Slot, need_mb: u64) -> bool {
	depth_spec(s, need_mb) == 6
}

/// The memory the share is taken of: at least 1.
pub open spec fn cap(s: Slot) -> nat {
	match s.memory_mb {
		Some(m) => if m == 0 { 1 } else { m as nat },
		None => 1,
	}
}

/// The reserved share of `a` is at most that of `b`: `ra / ca <= rb / cb`.
pub open spec fn share_le(a: Slot, b: Slot) -> bool {
	a.reserved_memory_mb * cap(b) <= b.reserved_memory_mb * cap(a)
}

/// `a` is at or before `b` in the order of the policy: by share, ascending for `Spread` and
/// descending for `Binpack`, then by id ascending.
pub open spec fn before(a: Slot, b: Slot, binpack: bool) -> bool {
	let le_ab = if binpack { share_le(b, a) } else { share_le(a, b) };
	let le_ba = if binpack { share_le(a, b) } else { share_le(b, a) };
	le_ab && (le_ba ==> a.id <= b.id)
}

/// Slots in `s[0..n]` that pass every check.
pub open spec fn count(s: Seq<Slot>, n: int, need_mb: u64) -> int
	decreases n,
{
	if n <= 0 {
		0
	} else {
		count(s, n - 1, need_mb) + if survives(s[n - 1], need_mb) { 1int } else { 0int }
	}
}

/// Ratios compare like their cross products, so the order of shares is transitive.
proof fn lemma_share_le_trans(a: Slot, b: Slot, c: Slot)
	requires
		share_le(a, b),
		share_le(b, c),
	ensures
		share_le(a, c),
{
	let ra = a.reserved_memory_mb as int;
	let rb = b.reserved_memory_mb as int;
	let rc = c.reserved_memory_mb as int;
	let ca = cap(a) as int;
	let cb = cap(b) as int;
	let cc = cap(c) as int;
	assert(ca >= 1 && cb >= 1 && cc >= 1);
	// ra*cb <= rb*ca and rb*cc <= rc*cb. Scale by cc and ca, then cancel cb.
	assert(ra * cb * cc <= rb * ca * cc) by (nonlinear_arith)
		requires
			ra * cb <= rb * ca,
			cc >= 1,
	;
	assert(rb * cc * ca <= rc * cb * ca) by (nonlinear_arith)
		requires
			rb * cc <= rc * cb,
			ca >= 1,
	;
	assert(cb * (ra * cc) <= cb * (rc * ca)) by (nonlinear_arith)
		requires
			ra * cb * cc <= rb * ca * cc,
			rb * cc * ca <= rc * cb * ca,
	;
	assert(ra * cc <= rc * ca) by (nonlinear_arith)
		requires
			cb * (ra * cc) <= cb * (rc * ca),
			cb >= 1,
	;
}

/// The order of the policy is transitive.
proof fn lemma_before_trans(a: Slot, b: Slot, c: Slot, binpack: bool)
	requires
		before(a, b, binpack),
		before(b, c, binpack),
	ensures
		before(a, c, binpack),
{
	if binpack {
		lemma_share_le_trans(c, b, a);
		if share_le(a, c) {
			lemma_share_le_trans(a, c, b);
			lemma_share_le_trans(b, a, c);
			lemma_share_le_trans(c, a, b);
		}
	} else {
		lemma_share_le_trans(a, b, c);
		if share_le(c, a) {
			lemma_share_le_trans(c, a, b);
			lemma_share_le_trans(b, c, a);
			lemma_share_le_trans(a, c, b);
		}
	}
}

/// Any two slots are ordered one way or the other.
proof fn lemma_before_total(a: Slot, b: Slot, binpack: bool)
	ensures
		before(a, b, binpack) || before(b, a, binpack),
{
	let ra = a.reserved_memory_mb as int;
	let rb = b.reserved_memory_mb as int;
	let ca = cap(a) as int;
	let cb = cap(b) as int;
	assert(share_le(a, b) || share_le(b, a)) by (nonlinear_arith)
		requires
			true,
	;
}

/// A slot is at or before itself.
proof fn lemma_before_refl(a: Slot, binpack: bool)
	ensures
		before(a, a, binpack),
{
}

/// The number of checks a slot passes in a row.
fn depth(s: &Slot, need_mb: u64) -> (d: u8)
	ensures
		d == depth_spec(*s, need_mb),
{
	if !s.healthy {
		return 0;
	}
	if s.draining {
		return 1;
	}
	if !s.gpu_ok {
		return 2;
	}
	let known = match s.memory_mb {
		Some(_) => s.has_cpu_threads,
		None => false,
	};
	if !known {
		return 3;
	}
	let room = match s.memory_mb {
		Some(m) => need_mb <= m && s.reserved_memory_mb <= m - need_mb && s.cpu_fits,
		None => false,
	};
	if !room {
		return 4;
	}
	if !s.live_ok {
		return 5;
	}
	6
}

/// `a * b` in whole numbers, which two `u64` never overflow.
fn mul(a: u64, b: u64) -> (r: u128)
	ensures
		r == a * b,
{
	proof {
		assert(a * b <= 0xffff_ffff_ffff_ffffint * 0xffff_ffff_ffff_ffffint) by (nonlinear_arith)
			requires
				0 <= a <= 0xffff_ffff_ffff_ffffint,
				0 <= b <= 0xffff_ffff_ffff_ffffint,
		;
	}
	(a as u128) * (b as u128)
}

/// The memory a share is taken of, at least 1.
fn capacity(s: &Slot) -> (c: u64)
	ensures
		c == cap(*s),
		c >= 1,
{
	match s.memory_mb {
		Some(m) => if m == 0 {
			1
		} else {
			m
		},
		None => 1,
	}
}

/// The reserved share of `a` is at most that of `b`.
fn share_at_most(a: &Slot, b: &Slot) -> (r: bool)
	ensures
		r == share_le(*a, *b),
{
	mul(a.reserved_memory_mb, capacity(b)) <= mul(b.reserved_memory_mb, capacity(a))
}

/// `a` is at or before `b` in the order of the policy.
fn is_before(a: &Slot, b: &Slot, binpack: bool) -> (r: bool)
	ensures
		r == before(*a, *b, binpack),
{
	let le_ab = if binpack {
		share_at_most(b, a)
	} else {
		share_at_most(a, b)
	};
	let le_ba = if binpack {
		share_at_most(a, b)
	} else {
		share_at_most(b, a)
	};
	le_ab && (!le_ba || a.id <= b.id)
}

/// The server to place on, or why there is none. `binpack` picks the fullest server that fits,
/// otherwise the emptiest.
pub fn pick(slots: &[Slot], need_mb: u64, binpack: bool) -> (v: Verdict)
	ensures
		slots.len() == 0 <==> v == Verdict::NoServers,
		v is Refuse ==> {
			let k = v->Refuse_0;
			&&& k < 6
			&&& forall|j: int| 0 <= j < slots.len() ==> depth_spec(#[trigger] slots@[j], need_mb) <= k
			&&& exists|j: int| 0 <= j < slots.len() && depth_spec(#[trigger] slots@[j], need_mb) == k
		},
		v is Pick ==> {
			let i = v->Pick_index;
			let fitting = v->Pick_fitting;
			&&& i < slots.len()
			&&& survives(slots@[i as int], need_mb)
			&&& fitting == count(slots@, slots.len() as int, need_mb)
			&&& 1 <= fitting <= slots.len()
			&&& forall|j: int| 0 <= j < slots.len() && survives(#[trigger] slots@[j], need_mb)
				==> before(slots@[i as int], slots@[j], binpack)
		},
{
	let n = slots.len();
	if n == 0 {
		return Verdict::NoServers;
	}
	let mut deepest: u8 = 0;
	let mut i: usize = 0;
	while i < n
		invariant
			n == slots@.len(),
			i <= n,
			deepest <= 6,
			forall|j: int| 0 <= j < i ==> depth_spec(#[trigger] slots@[j], need_mb) <= deepest,
			i == 0 ==> deepest == 0,
			i > 0 ==> exists|j: int| 0 <= j < i && depth_spec(#[trigger] slots@[j], need_mb) == deepest,
		decreases n - i,
	{
		let d = depth(&slots[i], need_mb);
		if d > deepest {
			deepest = d;
		}
		i += 1;
	}
	if deepest < 6 {
		return Verdict::Refuse(deepest);
	}
	let mut best: usize = n;
	let mut fitting: usize = 0;
	let mut i: usize = 0;
	while i < n
		invariant
			n == slots@.len(),
			i <= n,
			fitting == count(slots@, i as int, need_mb),
			fitting <= i,
			best <= n,
			best == n ==> forall|j: int| 0 <= j < i ==> !survives(#[trigger] slots@[j], need_mb),
			best < n ==> best < i && survives(slots@[best as int], need_mb),
			best < n ==> forall|j: int| 0 <= j < i && survives(#[trigger] slots@[j], need_mb)
				==> before(slots@[best as int], slots@[j], binpack),
		decreases n - i,
	{
		assert(count(slots@, (i + 1) as int, need_mb) == count(slots@, i as int, need_mb) + if survives(
			slots@[i as int],
			need_mb,
		) {
			1int
		} else {
			0int
		});
		if depth(&slots[i], need_mb) == 6 {
			fitting += 1;
			let replace = best == n || if binpack {
				is_before(&slots[i], &slots[best], true)
			} else {
				!is_before(&slots[best], &slots[i], false)
			};
			proof {
				if best < n {
					lemma_before_total(slots@[best as int], slots@[i as int], binpack);
				}
				lemma_before_refl(slots@[i as int], binpack);
				let nb = if replace { i } else { best };
				assert forall|j: int| 0 <= j < i + 1 && survives(slots@[j], need_mb) implies before(
					slots@[nb as int],
					slots@[j],
					binpack,
				) by {
					if replace && j < i {
						assert(best < n);
						lemma_before_trans(slots@[i as int], slots@[best as int], slots@[j], binpack);
					}
				}
			}
			if replace {
				best = i;
			}
		}
		i += 1;
	}
	proof {
		let j = choose|j: int| 0 <= j < n && depth_spec(slots@[j], need_mb) == 6;
		assert(survives(slots@[j], need_mb));
		lemma_count_mono(slots@, 0, j, need_mb);
		lemma_count_mono(slots@, j + 1, n as int, need_mb);
		assert(count(slots@, j + 1, need_mb) >= 1);
		lemma_count_le(slots@, n as int, need_mb);
	}
	Verdict::Pick { index: best, fitting }
}

/// No more slots are counted than there are.
proof fn lemma_count_le(s: Seq<Slot>, n: int, need_mb: u64)
	requires
		0 <= n,
	ensures
		count(s, n, need_mb) <= n,
	decreases n,
{
	if n > 0 {
		lemma_count_le(s, n - 1, need_mb);
	}
}

/// Counting more slots never counts fewer.
proof fn lemma_count_mono(s: Seq<Slot>, a: int, b: int, need_mb: u64)
	requires
		0 <= a <= b,
	ensures
		count(s, a, need_mb) <= count(s, b, need_mb),
	decreases b - a,
{
	if a < b {
		lemma_count_mono(s, a, b - 1, need_mb);
	}
}

} // verus!
