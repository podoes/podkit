//! Badge and status: chadcn's `badge`. A tag labels a fact (`Tone`); a status shows the state
//! of a thing that runs (`Status`). Neither relies on color alone: both always carry text, and
//! a status also has its own shape, kept on `data-status` for what hooks on it.

use chadcn::Attributes;
use chadcn_components::badge::{Badge, Tone as Mark};
use maud::{Markup, Render};

/// How a tag reads at a glance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
	/// Idle or finished without a verdict: queued, stopped, cancelled.
	Neutral,
	/// Work in progress.
	Progress,
	/// Healthy or completed.
	Success,
	/// Needs attention but is not broken.
	Warning,
	/// Failed.
	Danger,
}

impl Tone {
	/// The classes of a tag of this tone, for markup that adds its own attributes.
	pub const fn badge_class(self) -> &'static str {
		match self {
			Self::Neutral => "cn-badge cn-badge-plain",
			Self::Progress | Self::Warning => "cn-badge cn-badge-warning cn-badge-plain",
			Self::Success => "cn-badge cn-badge-success cn-badge-plain",
			Self::Danger => "cn-badge cn-badge-danger cn-badge-plain",
		}
	}

	const fn mark(self) -> Mark {
		match self {
			Self::Neutral => Mark::Neutral,
			Self::Progress | Self::Warning => Mark::Warning,
			Self::Success => Mark::Success,
			Self::Danger => Mark::Danger,
		}
	}
}

pub fn badge(tone: Tone, text: &str) -> Markup {
	Badge::new(text).tone(tone.mark()).plain().render()
}

/// The state of something that runs. `Pending` is waiting on something outside podkit
/// (a DNS record, a host key to confirm); `Unreachable` is a host podkit cannot talk to;
/// `Building` and `Deploying` are podkit's own work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
	Running,
	Building,
	Deploying,
	Failed,
	Stopped,
	Pending,
	Unreachable,
}

impl Status {
	pub const ALL: [Self; 7] = [
		Self::Running,
		Self::Building,
		Self::Deploying,
		Self::Failed,
		Self::Stopped,
		Self::Pending,
		Self::Unreachable,
	];

	pub const fn label(self) -> &'static str {
		match self {
			Self::Running => "Running",
			Self::Building => "Building",
			Self::Deploying => "Deploying",
			Self::Failed => "Failed",
			Self::Stopped => "Stopped",
			Self::Pending => "Pending",
			Self::Unreachable => "Unreachable",
		}
	}

	/// The value of `data-status`, which the stylesheet keys its color and shape on.
	pub const fn key(self) -> &'static str {
		match self {
			Self::Running => "running",
			Self::Building => "building",
			Self::Deploying => "deploying",
			Self::Failed => "failed",
			Self::Stopped => "stopped",
			Self::Pending => "pending",
			Self::Unreachable => "unreachable",
		}
	}
}

/// A shaped mark and the status word: for a row, a card or a page header.
pub fn status_badge(status: Status) -> Markup {
	state_mark(status, status.label())
}

/// The same, under its older name: a mark and the word.
pub fn status_dot(status: Status) -> Markup {
	status_badge(status)
}

/// The mark of `status` with a word of the page's own: "Live" or "Online" (`Running`),
/// "Draining" (`Unreachable`), "Replaced" (`Stopped`), "Down" (`Failed`).
pub fn state_mark(status: Status, word: &str) -> Markup {
	let tone = match status {
		Status::Running => Mark::Success,
		Status::Building | Status::Deploying => Mark::Warning,
		Status::Failed => Mark::Danger,
		Status::Stopped => Mark::Neutral,
		Status::Pending => Mark::Waiting,
		Status::Unreachable => Mark::Unreachable,
	};
	let badge = Badge::new(word)
		.tone(tone)
		.attr("data-status", status.key());
	match status {
		Status::Building | Status::Deploying => badge.busy().render(),
		_ => badge.render(),
	}
}

/// The mark for a `data-status` key, for a page that keeps its states as keys: any key that
/// is not a [`Status`] is something nobody has looked at.
pub fn keyed_mark(key: &str, word: &str) -> Markup {
	Status::ALL
		.into_iter()
		.find(|status| status.key() == key)
		.map_or_else(|| unchecked_mark(word), |status| state_mark(status, word))
}

/// Something nobody has looked at: a dash and the word ("Not checked", "Unknown").
pub fn unchecked_mark(word: &str) -> Markup {
	Badge::new(word).attr("data-status", "unchecked").render()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_status_says_its_word_and_keeps_its_hook() {
		for status in Status::ALL {
			let html = status_badge(status).into_string();
			assert!(html.contains(status.label()), "{html}");
			let hook = format!("data-status=\"{}\"", status.key());
			assert_eq!(html.matches(&hook).count(), 1, "{html}");
		}
	}
}
