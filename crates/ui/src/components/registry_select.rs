//! Registry picker: the select an image application, a stack or a template deploy offers so
//! a saved login is chosen instead of typed again. It binds the signal `registry_id`; an
//! empty value means "no login" (a public image).

use chadcn::{Attributes, Label};
use chadcn_components::field::SelectField;
use maud::{Markup, Render, html};

use podkit_core::error::ServerError;
use podkit_core::ids::{RegistryId, TeamId};
use podkit_core::registries::Registry;

/// The labelled select, with a link to where registries are managed.
pub fn registry_select(registries: &[Registry], team: TeamId) -> Markup {
	let help = html! {
		@if registries.is_empty() {
			"No saved registries yet. "
		} @else {
			"The login used to pull private images. "
		}
		a class="underline underline-offset-2" href={ "/teams/" (team) "/registries" } { "Manage registries" }
		"."
	};
	let choices: Vec<(String, String)> = registries
		.iter()
		.map(|registry| {
			(
				registry.id.0.to_string(),
				format!("{} \u{b7} {}", registry.name, registry.url),
			)
		})
		.collect();
	choices
		.iter()
		.fold(
			SelectField::new(Label("Registry"), "registry_id")
				.option("", "None (public images)")
				.help(help)
				.flag("data-bind:registry_id"),
			|select, (value, text)| select.option(value, text),
		)
		.render()
}

/// The registry a form posted: `None` for an empty value, an error for anything that is not
/// a number. Whether the registry is the team's is the service's check.
pub fn registry_choice(raw: &str) -> Result<Option<RegistryId>, ServerError> {
	match raw.trim() {
		"" => Ok(None),
		raw => raw
			.parse()
			.map(|id| Some(RegistryId(id)))
			.map_err(|_| ServerError::Validation("Unknown registry.".to_owned())),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn an_empty_choice_is_none_and_junk_is_refused() {
		assert_eq!(registry_choice(" ").unwrap(), None);
		assert_eq!(registry_choice("7").unwrap(), Some(RegistryId(7)));
		assert!(registry_choice("7; drop").is_err());
	}
}
