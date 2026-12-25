//! The dialogs of the Git providers page: connect GitHub, GitLab or Gitea, and delete. Delete
//! is one dialog filled from the signals the row menu sets (`_p_id`, `_p_name`, `_p_uses`).
//! A token typed here lives in a signal until the request that stores it, then is cleared.

use chadcn::{Attributes, Id, Label};
use chadcn_components::button::{Button, Variant};
use chadcn_components::dialog::Dialog;
use chadcn_components::field::{Input, InputKind, PasswordField};
use maud::{Markup, Render, html};

use super::providers_url;
use crate::act;
use crate::components::{BannerKind, Confirm, banner};
use crate::layout::form_error;
use podkit_core::git_providers::Kind;
use podkit_core::ids::TeamId;

pub(super) const GITHUB: Id<'static> = Id::new("connect-github");
pub(super) const GITLAB: Id<'static> = Id::new("connect-gitlab");
pub(super) const GITEA: Id<'static> = Id::new("connect-gitea");
pub(super) const BITBUCKET: Id<'static> = Id::new("connect-bitbucket");
pub(super) const DELETE: Id<'static> = Id::new("delete-provider");

const FOOT: &str = "flex flex-col-reverse gap-2 sm:flex-row sm:justify-end";

/// A field bound to `signal`, with nothing corrected or suggested.
fn typed<'a>(label: &'a str, id: &'a str, signal: &'a str) -> Input<'a> {
	Input::new(Label(label), id)
		.autocomplete("off")
		.attr("spellcheck", "false")
		.attr("autocapitalize", "off")
		.attr("data-bind", signal)
}

/// Connect a GitHub App: name it, then post GitHub its manifest. Two steps in one dialog: the
/// form, then (after podkit has built the manifest) the button that goes to GitHub.
pub(super) fn github_dialog(team: TeamId, public: bool) -> Markup {
	let post = act::submit(&format!("{}/github/start", providers_url(team)));
	let body = html! {
		form id="github-form" class="flex flex-col gap-4" "data-show"="!$_gh_ready" method="post" "data-on:submit"=(post) "data-indicator:_busy" {
			(Input::new(Label("App name"), "gh-name")
				.required()
				.autocomplete("off")
				.placeholder("podkit")
				.help("GitHub app names are unique across GitHub, so make it your own.")
				.attr("maxlength", 34)
				.flag("autofocus")
				.flag("data-bind:gh_name"))
			(typed("Organization", "gh-org", "gh_org")
				.placeholder("Optional")
				.help("Create the app under an organization. Leave empty for your own account.")
				.attr("maxlength", 39))
			(typed("GitHub Enterprise address", "gh-url", "gh_url")
				.kind(InputKind::Url)
				.placeholder("Optional: https://github.example.com")
				.help("Only for GitHub Enterprise Server. Leave empty for github.com."))
			@if !public {
				(banner(
					BannerKind::Warning,
					Some("GitHub cannot call podkit."),
					"podkit has no public address, so the app is made without a webhook and pushes will not deploy by themselves. Deploy from an application's page.",
					None,
				))
			}
			(form_error())
		}
		div id="github-go" class="flex flex-col gap-3" "data-show"="$_gh_ready" style="display: none" {}
	};
	let footer = html! {
		div class=(FOOT) "data-show"="!$_gh_ready" {
			(Button::new("Cancel").closes(GITHUB))
			(Button::new("Continue")
				.variant(Variant::Primary)
				.submit()
				.attr("form", "github-form")
				.attr("data-attr:disabled", "$_busy"))
		}
		div class=(FOOT) "data-show"="$_gh_ready" style="display: none" {
			(Button::new("Cancel").closes(GITHUB))
			(Button::new("Continue to GitHub")
				.variant(Variant::Primary)
				.submit()
				.attr("form", "github-go-form"))
		}
	};
	Dialog::new(GITHUB, "Connect GitHub")
		.description("podkit creates a GitHub App that can read your repositories. GitHub shows you what it asks for before anything is made.")
		.body(body)
		.footer(footer)
		.render()
}

/// What the page patches into the dialog once the manifest is built: the form that sends the
/// browser to GitHub. The manifest is plain JSON the user is about to confirm there; it holds no
/// secret.
pub(super) fn github_go(action: &str, manifest: &str) -> Markup {
	html! {
		div id="github-go" class="flex flex-col gap-3" "data-show"="$_gh_ready" {
			form id="github-go-form" method="post" action=(action) class="flex flex-col gap-3" {
				input type="hidden" name="manifest" value=(manifest);
				p class="text-sm" {
					"Ready. GitHub opens next and asks you to confirm the app. After that you install it on the accounts and repositories podkit may read, and GitHub sends you back here."
				}
			}
		}
	}
}

/// Connect a GitLab, a Gitea or a Bitbucket workspace with an access token.
pub(super) fn token_dialog(team: TeamId, kind: Kind) -> Markup {
	let (id, prefix, slug) = match kind {
		Kind::Gitlab => (GITLAB, "gl", "gitlab"),
		Kind::Bitbucket => (BITBUCKET, "bb", "bitbucket"),
		_ => (GITEA, "ge", "gitea"),
	};
	let post = act::submit(&format!("{}/{slug}", providers_url(team)));
	let form_id = format!("{slug}-form");
	let (address_hint, scopes, placeholder) = if kind == Kind::Gitlab {
		(
			"Leave empty for gitlab.com. Self-managed: the address of your GitLab.",
			"A personal or group access token with the read_repository and api scopes. api lets podkit create the push webhook.",
			"https://gitlab.com",
		)
	} else if kind == Kind::Bitbucket {
		(
			"Leave empty for Bitbucket Cloud. Another address is taken to serve Bitbucket's 2.0 API under /2.0, like a proxy in front of it.",
			"An API token (Atlassian account settings, Security) or a workspace access token, with scopes to read repositories, read and write pull requests and webhooks, and write commit statuses.",
			"",
		)
	} else {
		(
			"The address of your Gitea or Forgejo, like https://git.example.com.",
			"An access token with read access to repositories (read:repository) and write access to repository hooks (write:repository).",
			"https://git.example.com",
		)
	};
	let name_hint = match kind {
		Kind::Gitlab => "gitlab.com",
		Kind::Bitbucket => "acme",
		_ => "home",
	};
	let signal = |field: &str| format!("{prefix}_{field}");
	let field_id = |field: &str| format!("{slug}-{field}");
	let (name_id, workspace_id, url_id, token_id) = (
		field_id("name"),
		field_id("workspace"),
		field_id("url"),
		field_id("token"),
	);
	let (name_signal, workspace_signal, url_signal, token_signal) = (
		signal("name"),
		signal("workspace"),
		signal("url"),
		signal("token"),
	);
	let mut address = typed("Address", &url_id, &url_signal)
		.kind(InputKind::Url)
		.placeholder(placeholder)
		.help(address_hint);
	if kind == Kind::Gitea {
		address = address.required();
	}
	let token_help = format!("{scopes} Stored encrypted and never shown again.");
	let body = html! {
		form id=(form_id) class="flex flex-col gap-4" method="post" "data-on:submit"=(post) "data-indicator:_busy" {
			(Input::new(Label("Name"), &name_id)
				.required()
				.autocomplete("off")
				.placeholder(name_hint)
				.attr("maxlength", 60)
				.flag("autofocus")
				.attr("data-bind", &name_signal))
			@if kind == Kind::Bitbucket {
				(typed("Workspace", &workspace_id, &workspace_signal)
					.required()
					.placeholder("acme")
					.help("The short name in your Bitbucket address: acme in bitbucket.org/acme. Applications pick repositories of this workspace.")
					.class("font-mono")
					.attr("maxlength", 100))
			}
			(address)
			(PasswordField::new(Label("Access token"), &token_id)
				.new_password()
				.required()
				.help(&token_help)
				.attr("spellcheck", "false")
				.attr("data-bind", &token_signal))
			(form_error())
		}
	};
	let connect = format!("Connect {}", kind.label());
	let footer = html! {
		div class=(FOOT) {
			(Button::new("Cancel").closes(id))
			(Button::new(&connect)
				.variant(Variant::Primary)
				.submit()
				.attr("form", &form_id)
				.attr("data-attr:disabled", "$_busy"))
		}
	};
	Dialog::new(id, &connect)
		.description("podkit checks the token against the provider before it keeps it.")
		.body(body)
		.footer(footer)
		.render()
}

pub(super) fn delete_dialog(team: TeamId) -> Markup {
	let post = act::post_row(&providers_url(team), "_p_id", "delete");
	Confirm::new(
		DELETE.as_str(),
		"Delete this provider?",
		"Delete provider",
		post,
	)
	.description(
		"podkit forgets its credentials. The GitHub App or token itself stays where you made it.",
	)
	.stacked()
	.body(html! {
		p { "Delete " strong class="break-all" "data-text"="$_p_name" {} "?" }
		p class="text-sm text-destructive" "data-show"="$_p_uses !== ''" style="display: none" {
			"It is in use by " span "data-text"="$_p_uses" {} ". Move them to another source first."
		}
	})
	.error("_delete_error")
	.disabled_when(act::differs("_p_uses", ""))
	.render()
}
