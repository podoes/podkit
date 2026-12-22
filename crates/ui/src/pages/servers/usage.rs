//! How full a server is, as the list and a server's page draw it: rings for a percentage and
//! one bar saying who uses the memory.

use maud::Markup;

use crate::components::{MeterLevel, memory_bar, ring};
use podkit_core::ids::ServerId;
use podkit_core::infrastructure::service::Tenant;
use podkit_core::metrics::ServerPoint;

pub(crate) fn percent(used: i64, total: i64) -> Option<f64> {
	(total > 0).then(|| used as f64 * 100.0 / total as f64)
}

/// A ring that takes the warning color from 70% and the failure color from 90%.
pub(super) fn load_ring(label: &str, value: f64) -> Markup {
	#[allow(
		clippy::cast_possible_truncation,
		clippy::cast_sign_loss,
		reason = "a percentage"
	)]
	let value = value.clamp(0.0, 100.0).round() as u64;
	let level = match value {
		90.. => MeterLevel::Full,
		70.. => MeterLevel::Warn,
		_ => MeterLevel::Ok,
	};
	ring(label, value, level)
}

/// The server's memory cut by what runs on it. The rest of what is in use (the system, the
/// proxy, anything podkit did not start) is one part of its own.
pub(super) fn memory_of(point: &ServerPoint, tenants: &[Tenant], server: ServerId) -> Markup {
	let mut parts: Vec<(&str, u64)> = tenants
		.iter()
		.filter(|t| t.server_id == server)
		.filter_map(|t| Some((t.name.as_str(), t.mem?)))
		.collect();
	let known: u64 = parts.iter().map(|p| p.1).sum();
	let used = u64::try_from(point.mem_used).unwrap_or(0);
	parts.push(("system and other", used.saturating_sub(known)));
	memory_bar(&parts, u64::try_from(point.mem_total).unwrap_or(0))
}
