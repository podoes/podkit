//! The dialogs of the Keys page: generate, import, rotate, delete, and one read-only public
//! key per key. Rotate and delete are one dialog each, filled from the signals the row menu
//! sets (`_k_id`, `_k_name`, `_k_uses`); nothing in them is a stored private key.

use chadcn::{Attributes, Id, Label};
use chadcn_components::button::{Button, Variant};
use chadcn_components::dialog::Dialog;
use chadcn_components::field::{Input, SelectField, TextArea};
use maud::{Markup, Render, html};

use super::keys_url;
use crate::act;
use crate::components::{Confirm, copy_field};
use crate::layout::form_error;
use crate::sse::js_string;
use podkit_core::ids::TeamId;
use podkit_core::ssh_keys::service::KeyView;

pub(super) const GENERATE: Id<'static> = Id::new("generate-key");
pub(super) const IMPORT: Id<'static> = Id::new("import-key");
pub(super) const ROTATE: Id<'static> = Id::new("rotate-key");
pub(super) const DELETE: Id<'static> = Id::new("delete-key");

/// The id of a key's public-key dialog.
pub(super) fn public_id(key: &KeyView) -> String {
	format!("public-key-{}", key.id.0)
}

const FOOT: &str = "flex flex-col-reverse gap-2 sm:flex-row sm:justify-end";

/// The public half of one key, to copy.
pub(super) fn public_dialog(key: &KeyView) -> Markup {
	let id = public_id(key);
	Dialog::new(Id::new(&id), &format!("Public key of {}", key.name))
		.description("Add it to ~/.ssh/authorized_keys on a server, or as a deploy key at your git provider. It is safe to share.")
		.body(html! {
			div class="flex flex-col gap-3" {
				@if key.public_key.is_empty() {
					p class="text-sm text-muted-foreground" { "Its public key has not been derived yet. Reload in a moment." }
				} @else {
					(copy_field(&format!("{id}-value"), "Public key", &key.public_key))
					p class="text-xs text-muted-foreground" {
						(key.algorithm_label()) " \u{b7} " span class="ui-key-fp" { (key.fingerprint) }
					}
				}
			}
		})
		.footer(html! { (Button::new("Close").closes(Id::new(&id))) })
		.render()
}

/// The name of a key being generated or imported.
fn name_field<'a>(signal: &'a str, placeholder: &'a str) -> Input<'a> {
	Input::new(Label("Name"), signal)
		.autocomplete("off")
		.placeholder(placeholder)
		.required()
		.attr("maxlength", 60)
		.flag("autofocus")
}

/// Cancel and submit, then Done once the key is there.
fn made_footer(dialog: Id<'static>, done: &str, form: &str, submit: &str) -> Markup {
	let done_signal = format!("!${done}");
	html! {
		div class=(FOOT) "data-show"=(done_signal) {
			(Button::new("Cancel").closes(dialog))
			(Button::new(submit)
				.variant(Variant::Primary)
				.submit()
				.attr("form", form)
				.attr("data-attr:disabled", "$_busy"))
		}
		div class=(FOOT) "data-show"={ "$" (done) } style="display: none" {
			(Button::new("Done").variant(Variant::Primary).closes(dialog))
		}
	}
}

pub(super) fn generate_dialog(team: TeamId) -> Markup {
	let post = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{}/generate", keys_url(team)))
	);
	let body = html! {
		form id="generate-form" class="flex flex-col gap-4" "data-show"="!$_gen_done" method="post" "data-on:submit"=(post) "data-indicator:_busy" {
			(name_field("gen_name", "deploy-box").flag("data-bind:gen_name"))
			(SelectField::new(Label("Type"), "gen_algorithm")
				.option("ed25519", "Ed25519 (recommended)")
				.option("rsa", "RSA 4096")
				.help("Use RSA only for a server or git host that does not accept Ed25519. Making one takes a few seconds.")
				.flag("data-bind:gen_algorithm"))
			(form_error())
		}
		div id="generate-made" class="flex flex-col gap-3" "data-show"="$_gen_done" style="display: none" {}
	};
	Dialog::new(GENERATE, "Generate a key")
		.description("podkit makes the key pair here and keeps the private half, encrypted. You only ever see the public half.")
		.body(body)
		.footer(made_footer(GENERATE, "_gen_done", "generate-form", "Generate key"))
		.render()
}

pub(super) fn import_dialog(team: TeamId) -> Markup {
	let post = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{}/import", keys_url(team)))
	);
	let body = html! {
		// `method="post"` keeps the private key out of the address bar if the form is sent
		// before the scripts run.
		form id="import-form" class="flex flex-col gap-4" method="post" "data-show"="!$_imp_done" "data-on:submit"=(post) "data-indicator:_busy" {
			(name_field("imp_name", "ci-runner").flag("data-bind:imp_name"))
			(TextArea::new(Label("Private key"), "imp_key")
				.rows(7)
				.required()
				.help("Stored encrypted and never shown again, here or in the API. A key with a passphrase is refused: remove the passphrase first.")
				.class("font-mono text-sm")
				.attr("spellcheck", "false")
				.attr("autocomplete", "off")
				.attr("autocapitalize", "off")
				.attr("placeholder", "Paste an OpenSSH or PEM private key")
				.flag("data-bind:imp_key"))
			(form_error())
		}
		div id="import-made" class="flex flex-col gap-3" "data-show"="$_imp_done" style="display: none" {}
	};
	Dialog::new(IMPORT, "Import a key")
		.description("Bring a key you already use. podkit derives the public half from it.")
		.body(body)
		.footer(made_footer(
			IMPORT,
			"_imp_done",
			"import-form",
			"Import key",
		))
		.render()
}

pub(super) fn rotate_dialog(team: TeamId) -> Markup {
	let post = format!(
		"@post({} + $_k_id + '/rotate')",
		js_string(&format!("{}/", keys_url(team)))
	);
	let body = html! {
		div class="flex flex-col gap-3" {
			div "data-show"="!$_rotated" class="flex flex-col gap-3" {
				p { "Rotate " strong class="break-all" "data-text"="$_k_name" {} "?" }
				p class="text-sm text-muted-foreground" "data-show"="$_k_uses !== ''" style="display: none" {
					"In use by " span "data-text"="$_k_uses" {} "."
				}
				p class="text-sm text-muted-foreground" "data-show"="$_k_uses === ''" style="display: none" {
					"Nothing uses this key, so there is nothing to rotate."
				}
				p class="text-sm text-muted-foreground" {
					"podkit makes a new Ed25519 key. On each server that uses this one it adds the new public key to authorized_keys, checks that it logs in, switches the server over, then removes the old one. A server that fails keeps its old key."
				}
				p class="text-sm text-muted-foreground" {
					"A git deploy key can't be rotated for you: you will get the new public key to add at your git provider."
				}
			}
			div id="rotate-result" class="flex flex-col gap-3" {}
			p class="text-sm text-destructive" role="alert" "data-show"="$_rotate_error" "data-text"="$_rotate_error" style="display: none" {}
		}
	};
	let footer = html! {
		div class=(FOOT) "data-show"="!$_rotated" {
			(Button::new("Cancel").closes(ROTATE))
			(Button::new("Rotate key")
				.variant(Variant::Primary)
				.attr("data-on:click", &post)
				.flag("data-indicator:_rotating")
				.attr("data-attr:disabled", "$_rotating || $_k_uses === ''"))
		}
		div class=(FOOT) "data-show"="$_rotated" style="display: none" {
			(Button::new("Done").variant(Variant::Primary).closes(ROTATE))
		}
	};
	Dialog::new(ROTATE, "Rotate this key?")
		.description("Replaces the key on every server that uses it.")
		.body(body)
		.footer(footer)
		.render()
}

pub(super) fn delete_dialog(team: TeamId) -> Markup {
	Confirm::new(
		DELETE.as_str(),
		"Delete this key?",
		"Delete key",
		act::post_row(&keys_url(team), "_k_id", "delete"),
	)
	.description(
		"The private key is deleted for good. Anything that still needs it must be given another.",
	)
	.stacked()
	.body(html! {
		p { "Delete " strong class="break-all" "data-text"="$_k_name" {} "?" }
		p class="text-sm text-destructive" "data-show"="$_k_uses !== ''" style="display: none" {
			"It is in use by " span "data-text"="$_k_uses" {} ". Switch them to another key first."
		}
	})
	.error("_delete_error")
	.disabled_when(act::fixed("$_k_uses !== ''"))
	.render()
}
