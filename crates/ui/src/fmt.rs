//! How figures and times are written on the pages. Two ways of writing a size live here
//! under two names, because pages show both and each keeps the one it had.

use time::{OffsetDateTime, UtcOffset};

/// `2026-11-17 20:03 UTC`: no locale, no script, the same everywhere.
#[must_use]
pub fn utc(t: OffsetDateTime) -> String {
	let t = t.to_offset(UtcOffset::UTC);
	format!(
		"{:04}-{:02}-{:02} {:02}:{:02} UTC",
		t.year(),
		u8::from(t.month()),
		t.day(),
		t.hour(),
		t.minute()
	)
}

/// `03:00 UTC` today, `Nov 18` earlier this year, `2025-11-18` before that.
#[must_use]
pub fn recent(t: OffsetDateTime) -> String {
	let now = OffsetDateTime::now_utc();
	if t.date() == now.date() {
		format!("{:02}:{:02} UTC", t.hour(), t.minute())
	} else if t.year() == now.year() {
		format!("{} {}", &t.month().to_string()[..3], t.day())
	} else {
		t.date().to_string()
	}
}

/// `11-22 14:03:01` in UTC, from milliseconds: a stored line may be days old, so the day is
/// part of it.
#[must_use]
pub fn stamp(ts_ms: i64) -> String {
	OffsetDateTime::from_unix_timestamp(ts_ms.div_euclid(1000)).map_or_else(
		|_| String::new(),
		|at| {
			format!(
				"{:02}-{:02} {:02}:{:02}:{:02}",
				u8::from(at.month()),
				at.day(),
				at.hour(),
				at.minute(),
				at.second()
			)
		},
	)
}

/// `UTC+02:00` for 120 minutes.
#[must_use]
pub fn utc_offset(minutes: impl Into<i64>) -> String {
	let minutes = minutes.into();
	let sign = if minutes < 0 { '-' } else { '+' };
	let m = minutes.abs();
	format!("UTC{sign}{:02}:{:02}", m / 60, m % 60)
}

/// `1 volume`, `3 volumes`, for a noun that only takes an `s`.
#[must_use]
pub fn counted(n: usize, noun: &str) -> String {
	format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
}

/// `1 entry`, `3 entries`.
#[must_use]
pub fn count(n: usize, one: &str, many: &str) -> String {
	format!("{n} {}", if n == 1 { one } else { many })
}

/// `1.5 MB`: binary multiples, one decimal above a kilobyte. What backups are shown in.
#[must_use]
#[allow(clippy::cast_precision_loss)]
pub fn binary_size(bytes: i64) -> String {
	const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
	if bytes < 1024 {
		return format!("{} B", bytes.max(0));
	}
	let mut value = bytes as f64 / 1024.0;
	let mut unit = 0;
	while value >= 1024.0 && unit < UNITS.len() - 1 {
		value /= 1024.0;
		unit += 1;
	}
	format!("{value:.1} {}", UNITS[unit])
}

/// Who started a run: the person's `name`, a person who is gone, or the schedule.
#[must_use]
pub fn trigger(name: Option<&str>, by_person: bool) -> String {
	match (name, by_person) {
		(Some(name), _) => format!("manual \u{b7} {name}"),
		(None, true) => "manual \u{b7} a removed user".to_owned(),
		(None, false) => "scheduled".to_owned(),
	}
}

/// `412 MB`, `1.2 GB`: base-1000 like the rest of podkit's sizes.
#[must_use]
#[allow(clippy::cast_precision_loss)]
pub fn decimal_size(n: i64) -> String {
	const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
	let mut value = n.max(0) as f64;
	let mut unit = 0;
	while value >= 1000.0 && unit < UNITS.len() - 1 {
		value /= 1000.0;
		unit += 1;
	}
	if unit == 0 || value >= 100.0 {
		format!("{value:.0} {}", UNITS[unit])
	} else {
		format!("{value:.1} {}", UNITS[unit])
	}
}
