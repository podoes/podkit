//! IP ranges for a route's access rules, with the proofs that they are right.
//!
//! `proto::cidr` builds on this module. A [`Range`] is an address, a prefix length and a family;
//! the address is the first one of the range. The specification in terms of addresses is
//! [`holds`]: the address `x` is in a range when its leading bits are the range's.
//!
//! Proven by `scripts/verus.sh`:
//! - `contains(a, b)` is true exactly when every address of `b` is in `a` (P1).
//! - `minus(self, cut, out)` pushes ranges that together hold exactly the addresses of `self`
//!   that are not in `cut`, pairwise disjoint, each well formed (P2).
#![allow(missing_docs, clippy::all, clippy::pedantic)]

use vstd::prelude::*;

verus! {

/// An IPv4 or IPv6 range. The address is always the first one of the range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
	/// The first address, as a number.
	pub addr: u128,
	/// Leading bits that are fixed.
	pub prefix: u8,
	/// IPv6 when set.
	pub v6: bool,
}

/// Bits in an address of the family.
pub open spec fn width(v6: bool) -> nat {
	if v6 { 128 } else { 32 }
}

/// The low `h` bits set.
pub open spec fn hm(h: nat) -> u128 {
	if h >= 128 { u128::MAX } else { sub(1u128 << (h as u32), 1) as u128 }
}

/// The bits an address of the family may use.
pub open spec fn fam(v6: bool) -> u128 {
	hm(width(v6))
}

/// Host bits of a range: the ones below its prefix.
pub open spec fn host(r: Range) -> nat {
	(width(r.v6) - r.prefix) as nat
}

/// `x` is an address of the family.
pub open spec fn in_family(x: u128, v6: bool) -> bool {
	x & !fam(v6) == 0
}

/// A range of the family that starts where it says: its host bits are zero.
pub open spec fn wf(r: Range) -> bool {
	&&& r.prefix <= width(r.v6)
	&&& in_family(r.addr, r.v6)
	&&& r.addr & hm(host(r)) == 0
}

/// The address `x` of family `v6` is in `r`: it has the leading bits of `r`.
pub open spec fn holds(r: Range, x: u128, v6: bool) -> bool {
	&&& r.v6 == v6
	&&& in_family(x, v6)
	&&& x & !hm(host(r)) == r.addr
}

/// Every address of `b` is in `a`.
pub open spec fn subset(b: Range, a: Range) -> bool {
	forall|x: u128| holds(b, x, b.v6) ==> holds(a, x, b.v6)
}

proof fn lemma_hm_small(h: u32)
	requires
		h < 128,
	ensures
		hm(h as nat) == sub(1u128 << h, 1) as u128,
		(1u128 << h) >= 1,
{
	assert((1u128 << h) >= 1) by (bit_vector)
		requires
			h < 128,
	;
}

/// Masks of fewer bits are inside masks of more bits.
proof fn lemma_hm_mono(h1: nat, h2: nat)
	requires
		h1 <= h2,
		h2 <= 128,
	ensures
		hm(h1) & hm(h2) == hm(h1),
{
	if h2 == 128 {
		let m = hm(h1);
		assert(m & u128::MAX == m) by (bit_vector);
	} else {
		let a = h1 as u32;
		let b = h2 as u32;
		assert((sub(1u128 << a, 1) as u128) & (sub(1u128 << b, 1) as u128) == (sub(1u128 << a, 1) as u128)) by (bit_vector)
			requires
				a <= b,
				b < 128,
		;
	}
}

/// One bit.
pub open spec fn bit(k: nat) -> u128 {
	if k >= 128 { 0 } else { 1u128 << (k as u32) }
}

/// Masks nest, so the leading bits of a longer prefix decide the leading bits of a shorter one.
proof fn lemma_nested(x: u128, lead: u128, ma: u128, mb: u128)
	requires
		mb & ma == mb,
		x & !mb == lead,
	ensures
		x & !ma == lead & !ma,
{
	assert(x & !ma == (x & !mb) & !ma) by (bit_vector)
		requires
			mb & ma == mb,
	;
}

/// An address of the family has no bits outside the family mask, so masking leaves it as it is.
proof fn lemma_in_family_and(x: u128, f: u128, m: u128)
	requires
		x & !f == 0,
	ensures
		x & f == x,
		x & (f & !m) == x & !m,
{
	assert(x & f == x) by (bit_vector)
		requires
			x & !f == 0,
	;
	assert(x & (f & !m) == x & !m) by (bit_vector)
		requires
			x & !f == 0,
	;
}

/// A range whose host bits are zero starts at its address.
proof fn lemma_first_holds(r: Range)
	requires
		wf(r),
	ensures
		holds(r, r.addr, r.v6),
{
	let m = hm(host(r));
	let a = r.addr;
	assert(a & !m == a) by (bit_vector)
		requires
			a & m == 0,
	;
}

/// Two nested prefix lengths: a longer prefix has fewer host bits.
proof fn lemma_host_order(a: Range, b: Range)
	requires
		wf(a),
		wf(b),
		a.v6 == b.v6,
	ensures
		a.prefix <= b.prefix <==> host(b) <= host(a),
{
}

/// If `a` has more fixed bits than `b`, an address of `b` that differs from `b.addr` in a
/// bit `a` fixes is in `b` and not in `a`, while `b.addr` leads the same way as the witness
/// to anything in `a`.
proof fn lemma_witness(lead: u128, ha: nat, hb: nat, w: nat)
	requires
		1 <= hb <= w,
		w == 32 || w == 128,
		ha < hb,
		lead & hm(hb) == 0,
		lead & !hm(w) == 0,
	ensures
		(lead | bit((hb - 1) as nat)) & !hm(w) == 0,
		(lead | bit((hb - 1) as nat)) & !hm(hb) == lead & !hm(hb),
		(lead | bit((hb - 1) as nat)) & !hm(ha) != lead & !hm(ha),
{
	let k = (hb - 1) as u32;
	let a = ha as u32;
	let l = lead;
	if hb == 128 {
		assert(w == 128);
		assert(hm(hb) == u128::MAX);
		assert(hm(w) == u128::MAX);
		assert(a < 128);
		assert(((l | (1u128 << k)) & !u128::MAX) == 0) by (bit_vector);
		assert((l | (1u128 << k)) & !u128::MAX == l & !u128::MAX) by (bit_vector);
		let hma = sub(1u128 << a, 1) as u128;
		assert(hm(ha) == hma);
		assert(l == 0) by (bit_vector)
			requires
				l & u128::MAX == 0,
		;
		assert((0u128 | (1u128 << k)) & !hma != 0u128 & !hma) by (bit_vector)
			requires
				a <= k,
				k < 128,
				hma == sub(1u128 << a, 1) as u128,
		;
	} else {
		assert(hb < 128);
		let hbb = hb as u32;
		let hmb = sub(1u128 << hbb, 1) as u128;
		let hma = sub(1u128 << a, 1) as u128;
		assert(hm(hb) == hmb);
		assert(hm(ha) == hma);
		assert((l | (1u128 << k)) & !hmb == l & !hmb) by (bit_vector)
			requires
				k < hbb,
				hbb < 128,
				hmb == sub(1u128 << hbb, 1) as u128,
		;
		assert((l | (1u128 << k)) & !hma != l & !hma) by (bit_vector)
			requires
				a <= k,
				k < hbb,
				hbb < 128,
				l & hmb == 0,
				hmb == sub(1u128 << hbb, 1) as u128,
				hma == sub(1u128 << a, 1) as u128,
		;
		if w == 128 {
			assert(hm(w) == u128::MAX);
			assert(((l | (1u128 << k)) & !u128::MAX) == 0) by (bit_vector);
		} else {
			assert(w == 32);
			let hmw = sub(1u128 << 32u32, 1) as u128;
			assert(hm(w) == hmw);
			assert(((l | (1u128 << k)) & !hmw) == 0) by (bit_vector)
				requires
					l & !hmw == 0,
					k < 32u32,
					hmw == sub(1u128 << 32u32, 1) as u128,
			;
		}
	}
}

/// The low `h` bits set.
pub fn host_mask(h: u32) -> (m: u128)
	requires
		h <= 128,
	ensures
		m == hm(h as nat),
{
	if h >= 128 {
		u128::MAX
	} else {
		proof {
			lemma_hm_small(h);
		}
		(1u128 << h) - 1
	}
}

/// The leading `prefix` bits of a `bits`-wide address.
pub fn mask(bits: u8, prefix: u8) -> (m: u128)
	requires
		prefix <= bits,
		bits <= 128,
	ensures
		m == hm(bits as nat) & !hm((bits - prefix) as nat),
{
	host_mask(bits as u32) & !host_mask((bits - prefix) as u32)
}

/// P1: the test `contains` makes is exactly "every address of `b` is in `a`".
proof fn lemma_contains_iff(a: Range, b: Range)
	requires
		wf(a),
		wf(b),
		a.v6 == b.v6,
	ensures
		(a.prefix <= b.prefix && (b.addr & (fam(a.v6) & !hm(host(a)))) == a.addr) <==> subset(b, a),
{
	let v = a.v6;
	let w = width(v);
	let ma = hm(host(a));
	let mb = hm(host(b));
	lemma_first_holds(b);
	lemma_in_family_and(b.addr, fam(v), ma);
	if a.prefix <= b.prefix && (b.addr & (fam(v) & !ma)) == a.addr {
		lemma_hm_mono(host(b), host(a));
		assert forall|x: u128| holds(b, x, v) implies holds(a, x, v) by {
			lemma_nested(x, b.addr, ma, mb);
		}
	}
	if subset(b, a) {
		assert(holds(a, b.addr, v));
		if a.prefix > b.prefix {
			lemma_witness(b.addr, host(a), host(b), w);
			let x2 = b.addr | bit((host(b) - 1) as nat);
			assert(holds(b, x2, v));
			assert(holds(a, x2, v));
			assert(false);
		}
	}
}

impl Range {
	/// Bits in an address of the family.
	pub fn bits(self) -> (b: u8)
		ensures
			b as nat == width(self.v6),
	{
		if self.v6 { 128 } else { 32 }
	}

	/// Whether every address of `other` is in `self`.
	pub fn contains(self, other: Range) -> (r: bool)
		requires
			wf(self),
			wf(other),
		ensures
			r == (self.v6 == other.v6 && subset(other, self)),
	{
		if self.v6 != other.v6 {
			proof {
				lemma_first_holds(other);
				assert(holds(other, other.addr, other.v6));
				assert(!subset(other, self));
			}
			return false;
		}
		proof {
			lemma_contains_iff(self, other);
		}
		self.prefix <= other.prefix
			&& (other.addr & mask(self.bits(), self.prefix)) == self.addr
	}
}

/// The two ways a range splits: the mask of one more host bit is the mask plus that bit.
proof fn lemma_split_mask(k: u32)
	requires
		k < 128,
	ensures
		hm((k + 1) as nat) == (hm(k as nat) | bit(k as nat)),
		hm(k as nat) & bit(k as nat) == 0,
		bit(k as nat) != 0,
{
	if k == 127 {
		let m = sub(1u128 << 127u32, 1) as u128;
		assert(u128::MAX == (m | (1u128 << 127u32))) by (bit_vector)
			requires
				m == sub(1u128 << 127u32, 1) as u128,
		;
		assert(m & (1u128 << 127u32) == 0) by (bit_vector)
			requires
				m == sub(1u128 << 127u32, 1) as u128,
		;
		assert((1u128 << 127u32) != 0) by (bit_vector);
	} else {
		let m = sub(1u128 << k, 1) as u128;
		let n = sub(1u128 << (k + 1), 1) as u128;
		assert(n == (m | (1u128 << k))) by (bit_vector)
			requires
				k < 127,
				m == sub(1u128 << k, 1) as u128,
				n == sub(1u128 << (k + 1), 1) as u128,
		;
		assert(m & (1u128 << k) == 0) by (bit_vector)
			requires
				k < 127,
				m == sub(1u128 << k, 1) as u128,
		;
		assert((1u128 << k) != 0) by (bit_vector)
			requires
				k < 127,
		;
	}
}

/// The bit arithmetic of splitting: `x` leads like `r` exactly when it leads like one of the halves.
proof fn lemma_halves_bits(x: u128, addr: u128, k: u32, m: u128, t: u128, mh: u128)
	requires
		k < 128,
		m == sub(1u128 << k, 1) as u128,
		t == 1u128 << k,
		mh == (m | t),
		addr & mh == 0,
	ensures
		(x & !mh == addr) <==> ((x & !m == addr) || (x & !m == (addr | t))),
		!((x & !m == addr) && (x & !m == (addr | t))),
{
	assert((x & !mh == addr) ==> ((x & !m == addr) || (x & !m == (addr | t)))) by (bit_vector)
		requires
			k < 128,
			m == sub(1u128 << k, 1) as u128,
			t == 1u128 << k,
			mh == (m | t),
			addr & mh == 0,
	;
	assert(((x & !m == addr) || (x & !m == (addr | t))) ==> (x & !mh == addr)) by (bit_vector)
		requires
			k < 128,
			m == sub(1u128 << k, 1) as u128,
			t == 1u128 << k,
			mh == (m | t),
			addr & mh == 0,
	;
	assert(!((x & !m == addr) && (x & !m == (addr | t)))) by (bit_vector)
		requires
			k < 128,
			m == sub(1u128 << k, 1) as u128,
			t == 1u128 << k,
			mh == (m | t),
			addr & mh == 0,
	;
}

/// A bit below the width keeps an address of the family in the family.
proof fn lemma_bit_in_family(addr: u128, k: nat, w: nat)
	requires
		k < w,
		w == 32 || w == 128,
		addr & !hm(w) == 0,
	ensures
		(addr | bit(k)) & !hm(w) == 0,
{
	let kk = k as u32;
	if w == 128 {
		assert((addr | (1u128 << kk)) & !u128::MAX == 0) by (bit_vector);
	} else {
		let hmw = sub(1u128 << 32u32, 1) as u128;
		assert(hm(w) == hmw);
		assert((addr | (1u128 << kk)) & !hmw == 0) by (bit_vector)
			requires
				addr & !hmw == 0,
				kk < 32u32,
				hmw == sub(1u128 << 32u32, 1) as u128,
		;
	}
}

/// Splitting a range in two halves: both are ranges, and every address of the range is in exactly one.
proof fn lemma_halves(r: Range, a: Range, b: Range)
	requires
		wf(r),
		r.prefix < width(r.v6),
		a == (Range { addr: r.addr, prefix: (r.prefix + 1) as u8, v6: r.v6 }),
		b == (Range { addr: r.addr | bit((host(r) - 1) as nat), prefix: (r.prefix + 1) as u8, v6: r.v6 }),
	ensures
		wf(a),
		wf(b),
		forall|x: u128| holds(r, x, r.v6) <==> (holds(a, x, r.v6) || holds(b, x, r.v6)),
		forall|x: u128| !(holds(a, x, r.v6) && holds(b, x, r.v6)),
{
	let k = (host(r) - 1) as u32;
	lemma_split_mask(k);
	lemma_hm_small(k);
	let m = hm(k as nat);
	let t = bit(k as nat);
	let mh = hm(host(r));
	let ad = r.addr;
	assert(host(a) == k as nat);
	assert(host(b) == k as nat);
	assert(t == 1u128 << k);
	assert(ad & m == 0) by (bit_vector)
		requires
			ad & mh == 0,
			mh == (m | t),
	;
	lemma_bit_in_family(ad, k as nat, width(r.v6));
	assert((ad | t) & m == 0) by (bit_vector)
		requires
			ad & m == 0,
			m & t == 0,
	;
	assert forall|x: u128| holds(r, x, r.v6) <==> (holds(a, x, r.v6) || holds(b, x, r.v6)) by {
		lemma_halves_bits(x, ad, k, m, t, mh);
	}
	assert forall|x: u128| !(holds(a, x, r.v6) && holds(b, x, r.v6)) by {
		lemma_halves_bits(x, ad, k, m, t, mh);
	}
}

/// Two ranges of one family overlap only when one holds the other (P1 tells which).
proof fn lemma_laminar(a: Range, b: Range, x: u128)
	requires
		wf(a),
		wf(b),
		a.v6 == b.v6,
		holds(a, x, a.v6),
		holds(b, x, a.v6),
	ensures
		subset(b, a) || subset(a, b),
{
	let v = a.v6;
	let ma = hm(host(a));
	let mb = hm(host(b));
	lemma_in_family_and(a.addr, fam(v), mb);
	lemma_in_family_and(b.addr, fam(v), ma);
	if host(b) <= host(a) {
		lemma_hm_mono(host(b), host(a));
		lemma_nested(x, b.addr, ma, mb);
		lemma_contains_iff(a, b);
	} else {
		lemma_hm_mono(host(a), host(b));
		lemma_nested(x, a.addr, mb, ma);
		lemma_contains_iff(b, a);
	}
}

/// Some range among `s[lo..hi]` holds `x`.
pub open spec fn covers(s: Seq<Range>, lo: int, hi: int, x: u128, v6: bool) -> bool {
	exists|i: int| lo <= i < hi && #[trigger] holds(s[i], x, v6)
}

impl Range {
	/// The range of the leading `prefix` bits of `addr`: host bits below the prefix are cleared
	/// (`10.0.0.7/24` is `10.0.0.0/24`).
	pub fn first(addr: u128, prefix: u8, v6: bool) -> (r: Range)
		requires
			prefix <= width(v6),
			in_family(addr, v6),
		ensures
			wf(r),
			r.prefix == prefix,
			r.v6 == v6,
	{
		let r = Range { addr: addr & mask(if v6 { 128 } else { 32 }, prefix), prefix, v6 };
		proof {
			let f = fam(v6);
			let ma = hm((width(v6) - prefix) as nat);
			let ad = addr;
			let a2 = r.addr;
			assert(a2 == ad & (f & !ma));
			assert(a2 & !f == 0) by (bit_vector)
				requires
					a2 == ad & (f & !ma),
			;
			assert(a2 & ma == 0) by (bit_vector)
				requires
					a2 == ad & (f & !ma),
			;
		}
		r
	}

	/// The two halves of the range, `None` for a single address.
	pub fn halves(self) -> (r: Option<(Range, Range)>)
		requires
			wf(self),
		ensures
			r is None <==> self.prefix as nat == width(self.v6),
			r is Some ==> ({
				let (a, b) = r->Some_0;
				&&& self.prefix < width(self.v6)
				&&& a == (Range { addr: self.addr, prefix: (self.prefix + 1) as u8, v6: self.v6 })
				&&& b == (Range { addr: self.addr | bit((host(self) - 1) as nat), prefix: (self.prefix + 1) as u8, v6: self.v6 })
			}),
	{
		if self.prefix >= self.bits() {
			None
		} else {
			let prefix = self.prefix + 1;
			let high = 1u128 << (self.bits() - prefix);
			Some((Range { prefix, ..self }, Range { addr: self.addr | high, prefix, v6: self.v6 }))
		}
	}

	/// Pushes what is left of `self` once `cut` is taken out, as ranges that do not overlap.
	pub fn minus(self, cut: Range, out: &mut Vec<Range>)
		requires
			wf(self),
			wf(cut),
		ensures
			old(out)@.len() <= final(out)@.len(),
			forall|i: int| 0 <= i < old(out)@.len() ==> final(out)@[i] == old(out)@[i],
			forall|i: int|
				old(out)@.len() <= i < final(out)@.len()
					==> wf(final(out)@[i]) && final(out)@[i].v6 == self.v6,
			forall|x: u128|
				covers(final(out)@, old(out)@.len() as int, final(out)@.len() as int, x, self.v6)
					<==> (holds(self, x, self.v6) && !holds(cut, x, self.v6)),
			forall|i: int, j: int, x: u128|
				old(out)@.len() <= i < j < final(out)@.len()
					==> !(holds(final(out)@[i], x, self.v6) && holds(final(out)@[j], x, self.v6)),
		decreases width(self.v6) - self.prefix,
	{
		let ghost start = out@.len() as int;
		if cut.contains(self) {
			assert forall|x: u128| holds(self, x, self.v6) implies holds(cut, x, self.v6) by {}
			proof {
				assert forall|x: u128| !covers(out@, start, start, x, self.v6) by {}
			}
			return;
		}
		if !self.contains(cut) {
			proof {
				assert forall|x: u128| !(holds(self, x, self.v6) && holds(cut, x, self.v6)) by {
					if cut.v6 == self.v6 && holds(self, x, self.v6) && holds(cut, x, self.v6) {
						lemma_laminar(self, cut, x);
					}
				}
			}
			out.push(self);
			proof {
				assert forall|x: u128|
					covers(out@, start, start + 1, x, self.v6)
						<==> (holds(self, x, self.v6) && !holds(cut, x, self.v6)) by {
					if holds(self, x, self.v6) {
						assert(holds(out@[start], x, self.v6));
					}
				}
			}
			return;
		}
		match self.halves() {
			None => {
				proof {
					lemma_first_holds(cut);
					assert(self.prefix as nat == width(self.v6));
					assert(host(self) == 0nat);
					assert(sub(1u128 << 0u32, 1) as u128 == 0u128) by (bit_vector);
					assert(hm(0nat) == 0u128);
					lemma_contains_iff(self, cut);
					let ma = hm(0nat);
					let ca = cut.addr;
					let sa = self.addr;
					let f = fam(self.v6);
					assert(ca == sa) by (bit_vector)
						requires
							(ca & (f & !ma)) == sa,
							ca & !f == 0,
							ma == 0u128,
					;
					assert(cut == self);
					assert(false);
				}
			},
			Some((a, b)) => {
				proof {
					lemma_halves(self, a, b);
				}
				let ghost mid;
				let ghost out1;
				a.minus(cut, out);
				proof {
					mid = out@.len() as int;
					out1 = out@;
				}
				b.minus(cut, out);
				proof {
					let end = out@.len() as int;
					assert forall|x: u128|
						covers(out@, start, end, x, self.v6)
							<==> (holds(self, x, self.v6) && !holds(cut, x, self.v6)) by {
						if covers(out@, start, end, x, self.v6) {
							let i = choose|i: int| start <= i < end && holds(out@[i], x, self.v6);
							if i < mid {
								assert(covers(out@, start, mid, x, self.v6));
							} else {
								assert(covers(out@, mid, end, x, self.v6));
							}
						}
						if holds(self, x, self.v6) && !holds(cut, x, self.v6) {
							if holds(a, x, self.v6) {
								assert(covers(out@, start, mid, x, self.v6));
							} else {
								assert(holds(b, x, self.v6));
								assert(covers(out@, mid, end, x, self.v6));
							}
						}
					}
					assert forall|i: int, j: int, x: u128|
						start <= i < j < end
							implies !(holds(out@[i], x, self.v6) && holds(out@[j], x, self.v6)) by {
						if holds(out@[i], x, self.v6) && holds(out@[j], x, self.v6) {
							if j < mid {
								assert(out@[i] == out1[i]);
								assert(out@[j] == out1[j]);
								assert(!(holds(out1[i], x, self.v6) && holds(out1[j], x, self.v6)));
							} else if i >= mid {
								assert(!(holds(out@[i], x, self.v6) && holds(out@[j], x, self.v6)));
							} else {
								assert(out@[i] == out1[i]);
								assert(holds(out1[i], x, self.v6));
								assert(covers(out1, start, mid, x, self.v6));
								assert(holds(a, x, self.v6) && !holds(cut, x, self.v6));
								assert(covers(out@, mid, end, x, self.v6));
								assert(holds(b, x, self.v6) && !holds(cut, x, self.v6));
								assert(!(holds(a, x, self.v6) && holds(b, x, self.v6)));
							}
						}
					}
				}
			},
		}
	}
}

} // verus!
