//! IP ranges for a route's access rules.
//!
//! Traefik has an IP allow list but no deny list (see the middleware overview,
//! <https://doc.traefik.io/traefik/master/reference/routing-configuration/http/middlewares/overview/>),
//! so a deny list is turned into the ranges that remain: [`effective_allow`] subtracts the
//! denied ranges from what is allowed (everything when nothing is), and the result is the
//! allow list Traefik gets.
//!
//! The range arithmetic (`contains`, `minus`, the masks) lives in `verified::cidr`, where
//! `scripts/verus.sh` proves it correct for every input (`verification/README.md`).

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use verified::cidr::Range;

/// An IPv4 or IPv6 range. The address is always the first one of the range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cidr(Range);

impl Cidr {
	/// Parses `a.b.c.d`, `a.b.c.d/n`, an IPv6 address or `addr/n`. A bare address is a range
	/// of one; host bits below the prefix are cleared (`10.0.0.7/24` is `10.0.0.0/24`).
	///
	/// # Errors
	/// A message naming `raw` when it is not an address, or the prefix is out of range.
	pub fn parse(raw: &str) -> Result<Self, String> {
		let raw = raw.trim();
		let bad = || format!("{raw:?} is not an IP address or a range like 10.0.0.0/24");
		let (ip, prefix) = match raw.split_once('/') {
			Some((ip, prefix)) => (ip, Some(prefix)),
			None => (raw, None),
		};
		let ip: IpAddr = ip.parse().map_err(|_| bad())?;
		let (bits, v6, addr) = match ip {
			IpAddr::V4(a) => (32u8, false, u128::from(u32::from(a))),
			IpAddr::V6(a) => (128u8, true, u128::from(a)),
		};
		let prefix = match prefix {
			None => bits,
			Some(p) => {
				if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
					return Err(bad());
				}
				p.parse::<u8>().map_err(|_| bad())?
			}
		};
		if prefix > bits {
			return Err(bad());
		}
		Ok(Self(Range::first(addr, prefix, v6)))
	}

	/// Whether every address of `other` is in `self`.
	#[must_use]
	pub fn contains(self, other: Self) -> bool {
		self.0.contains(other.0)
	}

	/// Whether `ip` is in the range.
	#[must_use]
	pub fn contains_ip(self, ip: IpAddr) -> bool {
		let other = match ip {
			IpAddr::V4(a) => Range {
				addr: u128::from(u32::from(a)),
				prefix: 32,
				v6: false,
			},
			IpAddr::V6(a) => Range {
				addr: u128::from(a),
				prefix: 128,
				v6: true,
			},
		};
		self.0.contains(other)
	}
}

impl fmt::Display for Cidr {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		let Range { addr, prefix, v6 } = self.0;
		if v6 {
			write!(f, "{}/{}", Ipv6Addr::from(addr), prefix)
		} else {
			// A valid IPv4 range always fits in 32 bits.
			write!(
				f,
				"{}/{}",
				Ipv4Addr::from(u32::try_from(addr).unwrap_or(0)),
				prefix
			)
		}
	}
}

/// Whether `ranges` together hold every address of IPv4, or every address of IPv6: an allow
/// list like that keeps nobody of that family out.
#[must_use]
pub fn covers_all(ranges: &[Cidr]) -> bool {
	[(false, 32u8), (true, 128)].into_iter().any(|(v6, bits)| {
		let last = u128::MAX >> (128 - bits);
		let mut spans: Vec<(u128, u128)> = ranges
			.iter()
			.filter(|r| r.0.v6 == v6)
			.map(|r| {
				let host = last.checked_shr(u32::from(r.0.prefix)).unwrap_or(0);
				(r.0.addr, r.0.addr | host)
			})
			.collect();
		spans.sort_unstable();
		// The first address no span seen so far holds.
		let mut next = 0;
		for (first, end) in spans {
			if first > next {
				return false;
			}
			if end == last {
				return true;
			}
			next = next.max(end + 1);
		}
		false
	})
}

/// The ranges Traefik's allow list gets for `allow` minus `deny`: with an empty `allow`,
/// every address. Ranges are merged away when another one holds them.
///
/// # Errors
/// A message naming the entry that does not parse.
pub fn effective_allow(allow: &[String], deny: &[String]) -> Result<Vec<Cidr>, String> {
	let parse = |list: &[String]| {
		list.iter()
			.map(|c| Cidr::parse(c))
			.collect::<Result<Vec<_>, _>>()
	};
	let allow = parse(allow)?;
	let deny = parse(deny)?;
	let mut ranges = if allow.is_empty() {
		vec![
			Cidr(Range {
				addr: 0,
				prefix: 0,
				v6: false,
			}),
			Cidr(Range {
				addr: 0,
				prefix: 0,
				v6: true,
			}),
		]
	} else {
		allow
	};
	for cut in deny {
		let mut next = Vec::new();
		for range in ranges {
			range.0.minus(cut.0, &mut next);
		}
		ranges = next.into_iter().map(Cidr).collect();
	}
	let held: Vec<Cidr> = ranges.clone();
	ranges.retain(|r| !held.iter().any(|o| o != r && o.contains(*r)));
	ranges.dedup();
	Ok(ranges)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn strings(list: &[&str]) -> Vec<String> {
		list.iter().map(ToString::to_string).collect()
	}

	fn shown(list: &[Cidr]) -> Vec<String> {
		list.iter().map(ToString::to_string).collect()
	}

	#[test]
	fn parse_accepts_ranges_and_single_addresses() {
		assert_eq!(Cidr::parse("10.0.0.0/8").unwrap().to_string(), "10.0.0.0/8");
		assert_eq!(
			Cidr::parse("192.168.1.7").unwrap().to_string(),
			"192.168.1.7/32"
		);
		assert_eq!(
			Cidr::parse("10.0.0.7/24").unwrap().to_string(),
			"10.0.0.0/24"
		);
		assert_eq!(Cidr::parse("::1").unwrap().to_string(), "::1/128");
		assert_eq!(
			Cidr::parse("2001:db8::/32").unwrap().to_string(),
			"2001:db8::/32"
		);
		assert_eq!(Cidr::parse("0.0.0.0/0").unwrap().to_string(), "0.0.0.0/0");
	}

	#[test]
	fn parse_refuses_what_is_not_a_range() {
		for bad in [
			"",
			"abc",
			"10.0.0.0/33",
			"10.0.0.0/",
			"10.0.0.0/-1",
			"::1/129",
			"10.0.0/8",
			"10.0.0.0/8/8",
			"1.1.1.1, 2.2.2.2",
			"10.0.0.0/ 8",
		] {
			assert!(Cidr::parse(bad).is_err(), "{bad}");
		}
	}

	#[test]
	fn allow_without_deny_is_unchanged_and_empty_means_everyone() {
		let allow = effective_allow(&strings(&["10.0.0.0/8", "192.168.0.0/16"]), &[]).unwrap();
		assert_eq!(shown(&allow), ["10.0.0.0/8", "192.168.0.0/16"]);
		let all = effective_allow(&[], &[]).unwrap();
		assert_eq!(shown(&all), ["0.0.0.0/0", "::/0"]);
	}

	#[test]
	fn deny_is_cut_out_of_everything() {
		let ranges = effective_allow(&[], &strings(&["203.0.113.7"])).unwrap();
		let ip = |s: &str| s.parse::<IpAddr>().unwrap();
		assert!(!ranges.iter().any(|r| r.contains_ip(ip("203.0.113.7"))));
		for ok in [
			"203.0.113.6",
			"203.0.113.8",
			"8.8.8.8",
			"0.0.0.0",
			"255.255.255.255",
			"::1",
			"2001:db8::1",
		] {
			assert!(ranges.iter().any(|r| r.contains_ip(ip(ok))), "{ok}");
		}
		// One split per bit of the denied address, plus the whole IPv6 space.
		assert_eq!(ranges.len(), 33);
	}

	#[test]
	fn deny_inside_allow_and_whole_range_denied() {
		let ranges =
			effective_allow(&strings(&["10.0.0.0/24"]), &strings(&["10.0.0.128/25"])).unwrap();
		assert_eq!(shown(&ranges), ["10.0.0.0/25"]);
		let none = effective_allow(&strings(&["10.0.0.0/24"]), &strings(&["10.0.0.0/8"])).unwrap();
		assert!(none.is_empty());
		// A deny of one family leaves the other alone.
		let v6 = effective_allow(&strings(&["2001:db8::/32"]), &strings(&["10.0.0.0/8"])).unwrap();
		assert_eq!(shown(&v6), ["2001:db8::/32"]);
	}

	#[test]
	fn contains_checks_family_and_prefix() {
		let net = Cidr::parse("10.0.0.0/8").unwrap();
		assert!(net.contains(Cidr::parse("10.1.2.3").unwrap()));
		assert!(!net.contains(Cidr::parse("11.0.0.0/8").unwrap()));
		assert!(!net.contains(Cidr::parse("::a00:1").unwrap()));
	}
}
