//! The SSH key step of "Add a server": pick a key from the team's vault, import one by
//! pasting it, or have podkit make one. A made key is shown right away (its public half, to
//! copy to the server), because the bootstrap that follows needs it already installed.
//!
//! The private half is write-only: a pasted key travels in a signal once and is cleared
//! after the request; nothing here renders a stored one.

use chadcn::{Attributes, Label};
use chadcn_components::field::{SelectField, TextArea};
use maud::{Markup, html};

use crate::components::{BannerKind, banner, copy_field};
use crate::sse::js_string;
use podkit_core::ids::TeamId;
use podkit_core::ssh_keys::service::KeyView;

/// The id the generate action patches.
pub(super) const PICKER_ID: &str = "add-key-picker";

/// `/teams/{t}/servers/key`: makes a key for the dialog.
pub(super) fn generate_url(team: TeamId) -> String {
	format!("/teams/{team}/servers/key")
}

/// The picker. `keys` are the vault's, `can_create` whether the user may add to it, and
/// `made` the key just generated (selected, with its public half to copy).
pub(super) fn key_picker(
	team: TeamId,
	keys: &[KeyView],
	can_create: bool,
	made: Option<&KeyView>,
) -> Markup {
	let on_change = format!(
		"el.value === 'generate' && @post({})",
		js_string(&generate_url(team))
	);
	let options: Vec<(String, String)> = keys
		.iter()
		.map(|key| {
			(
				key.id.0.to_string(),
				format!("{} \u{b7} {}", key.name, key.algorithm_label()),
			)
		})
		.collect();
	let made_id = made.map(|m| m.id.0.to_string());
	let mut select = options.iter().fold(
		SelectField::new(Label("SSH key"), "ssh_key_id")
			.id("add-key")
			.required()
			.option("", "Choose a key"),
		|select, (value, text)| select.option(value, text),
	);
	if can_create {
		select = select
			.option("import", "Import a key\u{2026}")
			.option("generate", "Generate a new key\u{2026}");
	}
	if let Some(id) = &made_id {
		select = select.selected(id);
	}
	let select = select
		.help(html! {
			@if keys.is_empty() && !can_create {
				span class="text-destructive" { "The vault has no keys, and your role cannot add one." }
			} @else {
				"podkit logs in to the server with this key. Keys live on the Keys page; one key can serve many servers."
			}
		})
		.flag("data-bind:ssh_key_id")
		.attr("data-on:change", on_change);
	html! {
		div id=(PICKER_ID) class="flex flex-col gap-4" {
			(select)
			div "data-show"="$ssh_key_id === 'import'" style="display: none" {
				(TextArea::new(Label("Private key"), "ssh_private_key")
					.id("add-private-key")
					.rows(6)
					.class("font-mono text-sm")
					.help("Stored encrypted in the vault, under this server's name. It is never shown again, here or in the API. A key with a passphrase is refused.")
					.attr("spellcheck", "false")
					.attr("autocomplete", "off")
					.attr("autocapitalize", "off")
					.attr("data-attr:required", "$ssh_key_id === 'import'")
					.attr("placeholder", "Paste an OpenSSH or PEM private key")
					.flag("data-bind:ssh_private_key"))
			}
			@if let Some(key) = made {
				(banner(
					BannerKind::Info,
					Some("Key made."),
					"Add this public key to the server's ~/.ssh/authorized_keys for the SSH user, then continue.",
					None,
				))
				(copy_field("add-key-public", "Public key", &key.public_key))
			}
		}
	}
}
