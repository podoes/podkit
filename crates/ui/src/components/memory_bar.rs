//! Memory bar: who is using a server's memory. One bar cut into parts, largest first, in the
//! sand ramp, with the free rest striped. The used and free figures are text above it, and
//! every part's size is read out from a list, so the bar itself is decoration.

use maud::{Markup, html};

use crate::charts::{Unit, format_value};

#[allow(clippy::cast_precision_loss, reason = "a figure to read")]
fn size(bytes: u64) -> String {
	format_value(Unit::Bytes, bytes as f64)
}

/// `parts` are `(name, bytes)` in any order, `total` the memory of the server. Five parts
/// are drawn at most: with more, the smallest become "everything else".
#[must_use]
pub fn memory_bar(parts: &[(&str, u64)], total: u64) -> Markup {
	let mut parts: Vec<(&str, u64)> = parts.iter().copied().filter(|p| p.1 > 0).collect();
	parts.sort_unstable_by_key(|p| std::cmp::Reverse(p.1));
	if parts.len() > 5 {
		let rest = parts.drain(4..).map(|p| p.1).sum();
		parts.push(("everything else", rest));
	}
	let used: u64 = parts.iter().map(|p| p.1).sum();
	let free = total.saturating_sub(used);
	html! {
		div class="ui-mem" {
			div class="ui-mem-head" {
				span { (size(used)) " of " (size(total)) " memory" }
				span { (size(free)) " free" }
			}
			div class="ui-mem-bar" aria-hidden="true" {
				@for (i, (name, bytes)) in parts.iter().enumerate() {
					span data-n=(i + 1) style={ "flex-grow:" (bytes) } title={ (name) " " (size(*bytes)) } {
						@if i < 3 { (name) }
					}
				}
				@if free > 0 {
					span class="ui-mem-free" style={ "flex-grow:" (free) } {}
				}
			}
			ul class="ui-visually-hidden" {
				@for (name, bytes) in &parts {
					li { (name) ": " (size(*bytes)) }
				}
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn parts_are_drawn_largest_first_and_the_smallest_are_folded() {
		let html = memory_bar(
			&[("a", 1), ("b", 6), ("c", 2), ("d", 5), ("e", 3), ("f", 4)],
			30,
		)
		.into_string();
		let drawn: Vec<&str> = html
			.split("<li>")
			.skip(1)
			.filter_map(|s| s.split(':').next())
			.collect();
		assert_eq!(drawn, ["b", "d", "f", "e", "everything else"], "{html}");
		assert!(html.contains("<li>everything else: 3 B</li>"), "{html}");
		assert!(html.contains("9 B free"), "{html}");
	}

	#[test]
	fn a_full_server_has_no_free_part_and_names_are_escaped() {
		let html = memory_bar(&[("<b>", 20)], 10).into_string();
		assert!(!html.contains("ui-mem-free"), "{html}");
		assert!(html.contains("0 B free"), "{html}");
		assert!(!html.contains("<b>"), "{html}");
	}
}
