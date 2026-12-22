//! Ring: a percentage as a small ring with the number beside it, for a row in a list of
//! servers ("71% Processor"). The number and the name are text; the ring is decoration. The
//! caller decides the level, so a high value takes the warning or failure color.

use maud::{Markup, html};

use super::usage_meter::MeterLevel;

/// `label` names what is measured, `percent` is 0 to 100.
#[must_use]
pub fn ring(label: &str, percent: u64, level: MeterLevel) -> Markup {
	let percent = percent.min(100);
	html! {
		span class="ui-ring" data-level=(level.key()) {
			svg viewBox="0 0 44 44" aria-hidden="true" {
				circle cx="22" cy="22" r="19" {}
				// A round cap would draw a dot at zero.
				@if percent > 0 {
					circle cx="22" cy="22" r="19" pathLength="100" stroke-dasharray={ (percent) " 100" } {}
				}
			}
			span { b { (percent) "%" } (label) }
		}
	}
}
