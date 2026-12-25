//! Stepper: where the person is in a short sequence (model, server, recipe, ...). An
//! ordered list, so the order is announced; the current step carries `aria-current="step"`.
//! Steps before it read as done through CSS (`:has(~ [aria-current])`), so state is a
//! number fill and weight, and the labels stay real text in the DOM.
//!
//! The current step is either fixed by the server (`Current::At`) or follows a Datastar
//! signal that holds the 1-based step (`Current::Signal`), for a dialog that moves
//! between its steps without a page load.

use chadcn::Label;
use chadcn_components::steps::Steps;
use maud::{Markup, Render};

pub enum Current<'a> {
	/// 1-based index of the current step, rendered by the server.
	At(usize),
	/// Name of a signal holding the 1-based current step (without the `$`).
	Signal(&'a str),
}

pub fn stepper(label: &str, steps: &[&str], current: &Current<'_>) -> Markup {
	let list = steps
		.iter()
		.fold(Steps::new(Label(label)), |list, step| list.step(step));
	match current {
		Current::At(at) => list.now(*at).render(),
		Current::Signal(signal) => list.now_signal(signal).render(),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn exactly_the_current_step_is_marked_and_the_list_is_named() {
		let steps = ["Model", "Server", "Run"];
		let html = stepper("Create a model", &steps, &Current::At(2)).into_string();
		assert!(html.contains("aria-label=\"Create a model\""), "{html}");
		assert_eq!(html.matches("aria-current=\"step\"").count(), 1, "{html}");
		let live = stepper("Create a model", &steps, &Current::Signal("step")).into_string();
		assert!(live.contains("$step == 3 ? "), "{live}");
	}

	#[test]
	fn a_signal_driven_stepper_binds_each_step_and_escapes_labels() {
		let html = stepper("x", &["<i>a</i>", "b"], &Current::Signal("step")).into_string();
		assert!(
			html.contains("data-attr:aria-current=\"$step == 1 ? 'step' : null\""),
			"{html}"
		);
		assert!(
			html.contains("data-attr:aria-current=\"$step == 2 ? 'step' : null\""),
			"{html}"
		);
		assert!(!html.contains("<i>"), "{html}");
	}
}
