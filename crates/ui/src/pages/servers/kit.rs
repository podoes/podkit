//! What the pages around servers share when they build with chadcn: a named card, and a button
//! that waits for its request.

use chadcn::Attributes;
use chadcn_components::button::Button;
use chadcn_components::card::Card;

/// A flush card that is a region named by its title.
pub(crate) fn region_card(title: &str) -> Card<'_> {
	Card::new()
		.flush()
		.title(title)
		.attr("role", "region")
		.attr("aria-label", title)
}

/// Off while the page's request (`$_busy`) runs.
pub(crate) fn while_busy(button: Button<'_>) -> Button<'_> {
	button
		.flag("data-indicator:_busy")
		.attr("data-attr:disabled", "$_busy")
}
