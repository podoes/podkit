//! The notification bell in the header: a link to the team's notification history, with a dot
//! while the signed-in person has events they have not read. A link, not a menu: it works
//! without script and the history is a page of its own.

use maud::{Markup, html};

use super::icon::icon;

/// The accessible name: it carries the count, because the dot itself only says "some".
pub fn bell_label(unread: i64) -> String {
	match unread {
		..=0 => "Notifications".to_owned(),
		1 => "Notifications, 1 unread".to_owned(),
		n => format!("Notifications, {n} unread"),
	}
}

pub fn bell(team: i64, unread: i64) -> Markup {
	html! {
		a href={ "/teams/" (team) "/notifications" } class="ui-icon-btn ui-bell" aria-label=(bell_label(unread)) {
			(icon("bell"))
			@if unread > 0 {
				span class="ui-bell-dot" aria-hidden="true" {}
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_dot_marks_unread_events_and_the_name_counts_them() {
		let none = bell(1, 0).into_string();
		assert!(!none.contains("ui-bell-dot"), "{none}");
		assert!(none.contains("aria-label=\"Notifications\""), "{none}");
		let some = bell(1, 3).into_string();
		assert!(some.contains("ui-bell-dot"), "{some}");
		assert!(some.contains("Notifications, 3 unread"), "{some}");
	}
}
