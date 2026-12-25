//! Members page: who is in the team and with which role, adding an existing
//! user by email, inviting an address by email (with the open invites, resend and
//! revoke), changing a role and removing a member. An Owner also sees the API tokens the
//! members made in the team and revokes them here. The roles themselves are on the Roles
//! page.

use crate::fmt;
use std::collections::HashMap;

use axum::Router;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::json;

use crate::components::{
	BUTTON, BUTTON_OUTLINE, BannerKind, INPUT, LABEL, MENU_ITEM, MENU_ITEM_DANGER, SELECT, Size,
	Tone, Variant, badge, banner, button_class, card, card_content, card_section, copy_field,
	dialog, dialog_cancel, dialog_open_button, icon, row_menu, user_avatar,
};
use crate::error;
use crate::extract::TeamCtx;
use crate::layout::{app_page, form_error};
use crate::sse::{self, js_string};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::auth::tokens::PREFIX;
use podkit_core::auth::tokens::service::{self as tokens, MemberToken};
use podkit_core::error::AppResult;
use podkit_core::ids::{ApiTokenId, RoleId, TeamId, TeamInviteId, UserId};
use podkit_core::members::invites::{self, Invite, Issued};
use podkit_core::members::roles::{self, Grant};
use podkit_core::members::service::{self, MemberDetail, Role, SignIn};
use podkit_core::state::AppState;
use podkit_core::throttle;

use super::frame::{head, settings_body_with, settings_crumbs};
use super::tokens::{expires_cell, last_used};

const ADD_DIALOG: &str = "add-member-dialog";
const INVITE_DIALOG: &str = "invite-dialog";

pub fn router() -> Router<AppState> {
	Router::new()
		.route("/teams/{team_id}/members", get(page).post(add))
		.route(
			"/teams/{team_id}/members/role",
			axum::routing::post(change_role),
		)
		.route(
			"/teams/{team_id}/members/unlock",
			axum::routing::post(unlock),
		)
		.route(
			"/teams/{team_id}/members/remove",
			axum::routing::post(remove),
		)
		.route(
			"/teams/{team_id}/members/tokens/revoke",
			axum::routing::post(revoke_token),
		)
		.route(
			"/teams/{team_id}/members/tokens/revoke-all",
			axum::routing::post(revoke_all_tokens),
		)
		.route(
			"/teams/{team_id}/members/invites",
			axum::routing::post(invite),
		)
		.route(
			"/teams/{team_id}/members/invites/resend",
			axum::routing::post(resend),
		)
		.route(
			"/teams/{team_id}/members/invites/revoke",
			axum::routing::post(revoke),
		)
}

fn base(team: TeamId) -> String {
	format!("/teams/{team}/members")
}

/// Members and the roles on offer, as the page needs them. The roles list is
/// empty for someone who may not read roles.
struct Data {
	members: Vec<MemberDetail>,
	roles: Vec<Role>,
	/// Members locked out of signing in, with the seconds left. Empty for someone who
	/// may not read memberships (they could not see the page anyway).
	locked: HashMap<UserId, u64>,
	/// Open invites, expired ones included.
	invites: Vec<Invite>,
	/// The members' API tokens in this team. Empty for someone who may not read them.
	tokens: Vec<MemberToken>,
	/// Second factor and last sign-in. Empty for someone who may not manage memberships.
	signins: HashMap<UserId, SignIn>,
	/// What each role allows. Empty for someone who may not read roles.
	grants: HashMap<RoleId, Vec<Grant>>,
}

async fn load(s: &AppState, ctx: &TeamCtx) -> AppResult<Data> {
	let members = service::list(&s.db, ctx.user.id, ctx.team.id).await?;
	let roles = if ctx.perms.can(Action::Read, Resource::Role) {
		service::roles(&s.db, ctx.user.id, ctx.team.id).await?
	} else {
		Vec::new()
	};
	let grants = if ctx.perms.can(Action::Read, Resource::Role) {
		roles::list(&s.db, ctx.user.id, ctx.team.id)
			.await?
			.into_iter()
			.map(|r| (r.id, r.permissions))
			.collect()
	} else {
		HashMap::new()
	};
	let locked = service::locked(&s.db, ctx.user.id, ctx.team.id).await?;
	let invites = invites::list(&s.db, ctx.user.id, ctx.team.id).await?;
	let tokens = if ctx.perms.can(Action::Read, Resource::ApiToken) {
		tokens::list_of_members(&s.db, ctx.user.id, ctx.team.id, None).await?
	} else {
		Vec::new()
	};
	let signins = if ctx.perms.can(Action::Update, Resource::Membership) {
		service::sign_ins(&s.db, ctx.user.id, ctx.team.id)
			.await?
			.into_iter()
			.map(|x| (x.user_id, x))
			.collect()
	} else {
		HashMap::new()
	};
	Ok(Data {
		members,
		roles,
		locked,
		invites,
		tokens,
		signins,
		grants,
	})
}

/// Active, locked out (with the way out) or suspended.
fn member_status(ctx: &TeamCtx, data: &Data, member: UserId) -> Markup {
	let unlock = format!(
		"$target = el.dataset.user; @post('{}/unlock')",
		base(ctx.team.id)
	);
	html! {
		@if let Some(left) = data.locked.get(&member) {
			span class="ui-tag ui-tag-warning" { "Locked, " (throttle::describe(*left)) " left" }
			@if ctx.perms.can(Action::Update, Resource::Membership) {
				" "
				button type="button" class=(BUTTON_OUTLINE) data-user=(member.0)
					"data-on:click"=(unlock) "data-indicator:_busy" "data-attr:disabled"="$_busy" {
					"Unlock"
				}
			}
		} @else if let Some(signin) = data.signins.get(&member) {
			@if signin.suspended {
				(badge(Tone::Danger, "Suspended"))
			} @else {
				span class="ui-badge" data-status="running" {
					span class="ui-dot" aria-hidden="true" {}
					span { "Active" }
				}
			}
		}
	}
}

fn two_factor(signin: &SignIn) -> Markup {
	match (signin.passkey, signin.totp) {
		(true, _) => badge(Tone::Neutral, "Passkey"),
		(false, true) => badge(Tone::Neutral, "Authenticator app"),
		(false, false) => badge(Tone::Warning, "Off"),
	}
}

/// The member rows; patched in place after an add or a role change. Someone
/// with `update membership` gets a role picker per row, others plain text.
fn member_list(ctx: &TeamCtx, data: &Data) -> Markup {
	let can_update = ctx.perms.can(Action::Update, Resource::Membership) && !data.roles.is_empty();
	let post = format!(
		"$target = el.dataset.user; $role = el.value; @post('{}/role')",
		base(ctx.team.id)
	);
	let can_remove = ctx.perms.can(Action::Delete, Resource::Membership);
	let manage = !data.signins.is_empty();
	let status = manage || !data.locked.is_empty();
	html! {
		div id="member-list" {
			table class="ui-table" {
				caption class="ui-visually-hidden" { "Team members" }
				thead {
					tr {
						th scope="col" { "Person" }
						th scope="col" { "Role" }
						@if status { th scope="col" { "Status" } }
						@if manage {
							th scope="col" { "Two-factor" }
							th scope="col" { "Last sign-in" }
						}
						@if can_remove {
							th scope="col" { span class="ui-visually-hidden" { "Actions" } }
						}
					}
				}
				tbody {
					@for m in &data.members {
						tr {
							th scope="row" {
								div class="ui-who" {
									(user_avatar(&m.display_name, m.user_id, m.avatar.as_deref()))
									div {
										b {
											a class="ui-link" href={ (base(ctx.team.id)) "?member=" (m.user_id) } { (m.display_name) }
											@if m.user_id == ctx.user.id { " (you)" }
										}
										small { (m.email) }
									}
								}
							}
							td data-label="Role" {
								@if can_update {
									div class="ui-select-wrap ui-select-sm" {
										select class=(SELECT) aria-label={ "Role of " (m.display_name) }
											data-user=(m.user_id.0) "data-on:change"=(post) {
											button { selectedcontent {} }
											@for r in &data.roles {
												option value=(r.id.0) selected[r.id == m.role_id] { (r.name) }
											}
										}
										(icon("chevron-down"))
									}
								} @else {
									span class="ui-role-fixed" { (m.role_name) }
								}
							}
							@if status {
								td data-label="Status" { (member_status(ctx, data, m.user_id)) }
							}
							@if manage {
								@let signin = data.signins.get(&m.user_id);
								td data-label="Two-factor" { @if let Some(x) = signin { (two_factor(x)) } }
								td data-label="Last sign-in" {
									@match signin.and_then(|x| x.last_sign_in_at) {
										Some(at) => { (fmt::utc(at)) }
										None => { "Never" }
									}
								}
							}
							@if can_remove {
								td class="ui-table-act" { (row_actions(ctx, data, m)) }
							}
						}
					}
				}
			}
		}
	}
}

/// The dots menu of a member row. Removing oneself is not offered: the service refuses it.
fn row_actions(ctx: &TeamCtx, data: &Data, m: &MemberDetail) -> Markup {
	let tokens = data
		.tokens
		.iter()
		.filter(|t| t.user_id == m.user_id)
		.count();
	let open = format!(
		"$target = {}; $_rm_name = {}; $_rm_email = {}; $_rm_tokens = {}; $confirm = ''; $_rm_error = ''",
		js_string(&m.user_id.0.to_string()),
		js_string(&m.display_name),
		js_string(&m.email),
		js_string(&tokens_lost(ctx, tokens)),
	);
	row_menu(
		&format!("member-menu-{}", m.user_id),
		&format!("Actions for {}", m.display_name),
		&html! {
			a class=(MENU_ITEM) href={ (base(ctx.team.id)) "?member=" (m.user_id) } { (icon("eye")) "View access" }
			@if m.user_id != ctx.user.id {
				button type="button" class=(MENU_ITEM_DANGER)
					aria-label={ "Remove " (m.display_name) " from the team" }
					command="show-modal" commandfor="remove-member-dialog"
					aria-haspopup="dialog" "data-on:click"=(open) {
					(icon("trash-2")) "Remove from team\u{2026}"
				}
			}
		},
	)
}

/// What the removal dialog says about tokens. Someone who may not see tokens is not told a
/// number.
fn tokens_lost(ctx: &TeamCtx, count: usize) -> String {
	if !ctx.perms.can(Action::Read, Resource::ApiToken) {
		return "Their API tokens in this team are revoked.".to_owned();
	}
	match count {
		0 => "They have no API tokens in this team.".to_owned(),
		1 => "Their 1 API token in this team is revoked.".to_owned(),
		n => format!("Their {n} API tokens in this team are revoked."),
	}
}

/// Removing someone: what they lose, and their email typed to confirm it. The handler checks
/// the typed text again.
fn remove_dialog(ctx: &TeamCtx) -> Markup {
	let action = format!("@post('{}/remove')", base(ctx.team.id));
	dialog(
		"remove-member-dialog",
		"Remove this member?",
		None,
		&html! {
			div class="flex flex-col gap-3" {
				p { "Remove " strong class="break-all" "data-text"="$_rm_name" {} " from " (ctx.team.name) "?" }
				p class="text-sm" {
					"They lose access at once. " span "data-text"="$_rm_tokens" {}
					" Open invites to their address are dropped. Applications they deployed keep running and the audit log keeps their actions."
				}
				p class="text-sm text-muted-foreground" {
					"Log streams they already have open keep running until they close them, and secrets they saw stay known to them: rotate those. Their account and other teams stay as they are."
				}
				label class=(LABEL) {
					span { "Type " strong class="break-all" "data-text"="$_rm_email" {} " to confirm" }
					input class=(INPUT) type="text" autocomplete="off" spellcheck="false" "data-bind:confirm";
				}
				p class="text-sm text-destructive" role="alert" "data-show"="$_rm_error" "data-text"="$_rm_error" style="display: none" {}
			}
		},
		&html! {
			form method="dialog" {
				button class=(button_class(Variant::Outline, Size::Md)) autofocus { "Cancel" }
			}
			button type="button" class=(button_class(Variant::Destructive, Size::Md)) "data-on:click"=(action)
				"data-indicator:_removing" "data-attr:disabled"="$_removing || $confirm.trim() !== $_rm_email" { "Remove member" }
		},
	)
}

/// One person's access: their role, what it allows and their API tokens in this team.
fn access_card(ctx: &TeamCtx, data: &Data, m: &MemberDetail) -> Markup {
	let grants = data.grants.get(&m.role_id);
	let mut by_resource: Vec<(&str, Vec<&str>)> = Vec::new();
	for g in grants.into_iter().flatten() {
		match by_resource.iter_mut().find(|(r, _)| *r == g.resource) {
			Some((_, actions)) => actions.push(&g.action),
			None => by_resource.push((&g.resource, vec![&g.action])),
		}
	}
	let tokens: Vec<&MemberToken> = data
		.tokens
		.iter()
		.filter(|t| t.user_id == m.user_id)
		.collect();
	let can_revoke = ctx.perms.can(Action::Delete, Resource::ApiToken);
	card(&html! {
		(card_section(
			&format!("{}'s access", first_name(&m.display_name)),
			Some("What their role allows, and the API tokens they made in this team."),
			Some(&html! { a class=(BUTTON_OUTLINE) href=(base(ctx.team.id)) { "Close" } }),
		))
		(card_content(&html! {
			div class="ui-who" {
				(user_avatar(&m.display_name, m.user_id, m.avatar.as_deref()))
				div {
					b { (m.display_name) }
					small { (m.role_name) " · member since " (fmt::utc(m.joined_at)) }
				}
			}
			@if !by_resource.is_empty() {
				div class="ui-access-grants" {
					@for (resource, actions) in &by_resource {
						span class="ui-tag ui-tag-neutral" { (resource.replace('_', " ")) ": " (actions.join(", ")) }
					}
				}
			}
		}))
		@if ctx.perms.can(Action::Read, Resource::ApiToken) {
			@if tokens.is_empty() {
				div class="ui-card-b" { p class="ui-hint" { "No API tokens in this team." } }
			} @else {
				(token_table(ctx, data, &tokens, false))
				@if can_revoke {
					div class="ui-card-b" {
						@let open = format!(
							"$target = {}; $_tk_name = {}; $_tk_error = ''",
							js_string(&m.user_id.0.to_string()),
							js_string(&m.display_name)
						);
						button type="button" class=(button_class(Variant::Destructive, Size::Md))
							command="show-modal" commandfor="revoke-all-tokens-dialog" aria-haspopup="dialog" "data-on:click"=(open) {
							"Revoke all " (tokens.len()) @if tokens.len() == 1 { " token" } @else { " tokens" }
						}
					}
				}
			}
		}
	})
}

fn first_name(name: &str) -> &str {
	name.split_whitespace().next().unwrap_or(name)
}

/// The members' tokens, or one member's when the page shows their access. Patched whole after
/// a removal or a revoke.
fn token_card(ctx: &TeamCtx, data: &Data, selected: Option<UserId>) -> Markup {
	let member = selected.and_then(|id| data.members.iter().find(|m| m.user_id == id));
	let all: Vec<&MemberToken> = data.tokens.iter().collect();
	html! {
		div id="member-tokens" {
			@if let Some(m) = member {
				(access_card(ctx, data, m))
			} @else if ctx.perms.can(Action::Read, Resource::ApiToken) {
				(card(&html! {
					div class="ui-card-h" {
						div {
							h2 class="ui-card-title" { "Members' API tokens" span class="ui-count" { (data.tokens.len()) } }
							p class="ui-card-sub" {
								"What each member made in this team, without the secrets. A token acts as its member and stops working when you revoke it or remove the member."
							}
						}
					}
					@if data.tokens.is_empty() {
						div class="ui-card-b" { p class="ui-hint" { "No member has an API token in this team." } }
					} @else {
						(token_table(ctx, data, &all, true))
					}
				}))
			}
		}
	}
}

fn token_table(ctx: &TeamCtx, data: &Data, tokens: &[&MemberToken], with_member: bool) -> Markup {
	let can_revoke = ctx.perms.can(Action::Delete, Resource::ApiToken);
	let who = |id: UserId| data.members.iter().find(|m| m.user_id == id);
	html! {
		table class="ui-table" {
			caption class="ui-visually-hidden" { "API tokens of the team's members" }
			thead {
				tr {
					@if with_member { th scope="col" { "Member" } }
					th scope="col" { "Token" }
					th scope="col" { "Expires" }
					th scope="col" { "Last used" }
					@if can_revoke {
						th scope="col" { span class="ui-visually-hidden" { "Actions" } }
					}
				}
			}
			tbody {
				@for t in tokens {
					tr {
						@if with_member {
							th scope="row" {
								@if let Some(m) = who(t.user_id) {
									div class="ui-who" { div { b { (m.display_name) } small { (m.email) } } }
								}
							}
						}
						td data-label="Token" {
							b { (t.token.name) }
							" "
							small class="ui-mono" { (PREFIX) (t.token.prefix) "_…" }
							div class="ui-token-scopes" {
								@for scope in &t.token.scopes {
									span class="ui-tag ui-tag-neutral" { (scope.as_str()) }
								}
							}
						}
						td data-label="Expires" { (expires_cell(&t.token)) }
						td data-label="Last used" { (last_used(&t.token)) }
						@if can_revoke {
							td class="ui-table-act" {
								@let open = format!(
									"$target = {}; $token = {}; $_tk_name = {}; $_tk_error = ''",
									js_string(&t.user_id.0.to_string()),
									js_string(&t.token.id.0.to_string()),
									js_string(&t.token.name)
								);
								button type="button" class=(button_class(Variant::Ghost, Size::Icon))
									aria-label={ "Revoke " (t.token.name) }
									command="show-modal" commandfor="revoke-member-token-dialog"
									aria-haspopup="dialog" "data-on:click"=(open) {
									(icon("trash-2"))
								}
							}
						}
					}
				}
			}
		}
	}
}

fn revoke_all_dialog(team: TeamId) -> Markup {
	let action = format!("@post('{}/tokens/revoke-all')", base(team));
	dialog(
		"revoke-all-tokens-dialog",
		"Revoke all their tokens?",
		Some("Anything that uses one stops working at once. This cannot be undone."),
		&html! {
			div class="flex flex-col gap-3" {
				p { "Revoke every API token " strong class="break-all" "data-text"="$_tk_name" {} " made in this team?" }
				p class="text-sm text-destructive" role="alert" "data-show"="$_tk_error" "data-text"="$_tk_error" style="display: none" {}
			}
		},
		&html! {
			form method="dialog" {
				button class=(button_class(Variant::Outline, Size::Md)) autofocus { "Keep them" }
			}
			button type="button" class=(button_class(Variant::Destructive, Size::Md)) "data-on:click"=(action)
				"data-indicator:_revoking" "data-attr:disabled"="$_revoking" { "Revoke all" }
		},
	)
}

fn revoke_token_dialog(team: TeamId) -> Markup {
	let action = format!("@post('{}/tokens/revoke')", base(team));
	dialog(
		"revoke-member-token-dialog",
		"Revoke this token?",
		Some("Anything that uses it stops working at once. This cannot be undone."),
		&html! {
			div class="flex flex-col gap-3" {
				p { "Revoke " strong class="break-all" "data-text"="$_tk_name" {} "?" }
				p class="text-sm text-destructive" role="alert" "data-show"="$_tk_error" "data-text"="$_tk_error" style="display: none" {}
			}
		},
		&html! {
			form method="dialog" {
				button class=(button_class(Variant::Outline, Size::Md)) autofocus { "Keep it" }
			}
			button type="button" class=(button_class(Variant::Destructive, Size::Md)) "data-on:click"=(action)
				"data-indicator:_revoking" "data-attr:disabled"="$_revoking" { "Revoke token" }
		},
	)
}

fn role_field(id: &str, signal: &str, data: &Data) -> Markup {
	html! {
		div class="ui-field-group" {
			label class=(LABEL) for=(id) { "Role" }
			div class="ui-select-wrap" {
				select id=(id) class=(SELECT) data-bind=(signal) {
					button { selectedcontent {} }
					@for r in &data.roles {
						option value=(r.id.0) { (r.name) }
					}
				}
				(icon("chevron-down"))
			}
		}
	}
}

/// The footer of a member dialog: Cancel and the button that submits `form`.
fn submit_footer(form: &str, label: &str) -> Markup {
	html! {
		(dialog_cancel(&button_class(Variant::Outline, Size::Md), &html! { "Cancel" }))
		button type="submit" form=(form) class=(BUTTON) "data-indicator:_busy" "data-attr:disabled"="$_busy" { (label) }
	}
}

fn add_dialog(ctx: &TeamCtx, data: &Data) -> Markup {
	let post = format!("evt.preventDefault(); @post('{}')", base(ctx.team.id));
	dialog(
		ADD_DIALOG,
		"Add a member",
		Some("The person needs a podkit account already. Use the email they signed up with."),
		&html! {
			form id="add-member" class="flex flex-col gap-4" "data-on:submit"=(post) {
				div class="ui-field-group" {
					label class=(LABEL) for="member-email" { "Email" }
					input id="member-email" class=(INPUT) type="email" required placeholder="name@example.com" "data-bind:email";
				}
				(role_field("member-role", "newrole", data))
				(form_error())
			}
		},
		&submit_footer("add-member", "Add member"),
	)
}

fn invite_dialog(ctx: &TeamCtx, data: &Data) -> Markup {
	let post = format!(
		"evt.preventDefault(); @post('{}/invites')",
		base(ctx.team.id)
	);
	dialog(
		INVITE_DIALOG,
		"Invite by email",
		Some(
			"For someone without a podkit account, or who should join with one. The link lets them sign up even when sign-up is closed, works once and expires in 7 days.",
		),
		&html! {
			form id="invite-member" class="flex flex-col gap-4" "data-on:submit"=(post) {
				div class="ui-field-group" {
					label class=(LABEL) for="invite-email" { "Email" }
					input id="invite-email" class=(INPUT) type="email" required maxlength="100" placeholder="name@example.com" "data-bind:invemail";
				}
				(role_field("invite-role", "invrole", data))
				(form_error())
			}
		},
		&submit_footer("invite-member", "Send invite"),
	)
}

/// Closes a dialog from the server, when what it asked for is done.
fn close_script(id: &str) -> sse::Events {
	sse::script(&format!("document.getElementById('{id}')?.close()"))
}

/// What came of the last invite: nothing, or the link and why it was not emailed. The link is
/// shown this once; a resend makes a new one.
fn invite_result(issued: Option<(&Issued, String)>) -> Markup {
	html! {
		div id="invite-result" class="ui-slot" {
			@if let Some((issued, link)) = issued {
				@if let Some(note) = &issued.note {
					@let lead = format!("Invite for {} made.", issued.invite.email);
					(banner(BannerKind::Warning, Some(lead.as_str()), note, None))
				}
				(copy_field("invite-link", "Invite link", &link))
				p class="ui-hint" { "Anyone with this link can join as " (issued.invite.email) ". It is shown only now." }
			}
		}
	}
}

/// The open invites, with resend and revoke for those who may.
fn invite_list(ctx: &TeamCtx, data: &Data) -> Markup {
	let can_send = ctx.perms.can(Action::Create, Resource::Membership);
	let can_revoke = ctx.perms.can(Action::Delete, Resource::Membership);
	let resend = format!(
		"$invite = el.dataset.invite; @post('{}/invites/resend')",
		base(ctx.team.id)
	);
	let revoke = format!(
		"$invite = el.dataset.invite; @post('{}/invites/revoke')",
		base(ctx.team.id)
	);
	let now = time::OffsetDateTime::now_utc();
	html! {
		div id="invite-list" {
			@if !data.invites.is_empty() {
				(card(&html! {
					div class="ui-card-h" {
						div {
							h2 class="ui-card-title" { "Pending invites" span class="ui-count" { (data.invites.len()) } }
							p class="ui-card-sub" {
								"Sent and not accepted yet."
								@if can_send { " Resending makes a new link; the old one stops working." }
							}
						}
					}
					table class="ui-table" {
						caption class="ui-visually-hidden" { "Pending invites" }
						thead {
							tr {
								th scope="col" { "Email" }
								th scope="col" { "Role" }
								th scope="col" { "Expires" }
								th scope="col" { span class="ui-visually-hidden" { "Actions" } }
							}
						}
						tbody {
							@for i in &data.invites {
								tr {
									th scope="row" {
										div class="ui-who" {
											div {
												b { (i.email) }
												@if let Some(by) = &i.invited_by { small { "Invited by " (by) } }
											}
										}
									}
									td data-label="Role" { (i.role_name) }
									td data-label="Expires" {
										@if i.expired(now) {
											span class="ui-tag ui-tag-warning" { "Expired" }
										} @else {
											(i.expires_at.date()) " UTC"
										}
									}
									td data-label="Actions" {
										@if can_send {
											button type="button" class=(BUTTON_OUTLINE) data-invite=(i.id.0)
												"data-on:click"=(resend) "data-indicator:_busy" "data-attr:disabled"="$_busy" {
												"Resend"
											}
										}
										@if can_revoke {
											" "
											button type="button" class=(BUTTON_OUTLINE) data-invite=(i.id.0)
												aria-label={ "Revoke the invite for " (i.email) }
												"data-on:click"=(revoke) "data-indicator:_busy" "data-attr:disabled"="$_busy" {
												"Revoke"
											}
										}
									}
								}
							}
						}
					}
				}))
			}
		}
	}
}

/// The role a new member starts with: `Member` when there is one.
fn default_role(roles: &[Role]) -> String {
	roles
		.iter()
		.find(|r| r.name == "Member")
		.or_else(|| roles.first())
		.map(|r| r.id.0.to_string())
		.unwrap_or_default()
}

#[derive(Deserialize, Default)]
struct Selected {
	member: Option<i64>,
}

/// The member whose access is open, as the page's signal carries it.
fn selected(sel: &str) -> Option<UserId> {
	sel.parse().ok().map(UserId)
}

async fn page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Query(query): Query<Selected>,
) -> Result<Markup, Response> {
	let selected_member = query.member.map(UserId);
	let data = load(&s, &ctx).await.map_err(|e| error::page(&ctx, &e))?;
	let can_add = ctx.perms.can(Action::Create, Resource::Membership) && !data.roles.is_empty();

	let signals = format!(
		"{{email: '', newrole: '{0}', invemail: '', invrole: '{0}', invite: '', target: '', role: '', token: '', sel: '{1}', confirm: '', _rm_name: '', _rm_email: '', _rm_tokens: '', _rm_error: '', _tk_name: '', _tk_error: '', _error: ''}}",
		default_role(&data.roles),
		selected_member.map(|m| m.0.to_string()).unwrap_or_default()
	);
	let actions = can_add.then(|| {
		html! {
			(dialog_open_button(ADD_DIALOG, BUTTON_OUTLINE, &html! { "Add member" }))
			(dialog_open_button(INVITE_DIALOG, BUTTON, &html! { (icon("plus")) "Invite" }))
		}
	});
	let count = data.members.len();
	let body = html! {
		div class="ui-settings-members" data-signals=(signals) "data-on:close__capture"="$_error = ''" {
			(invite_result(None))
			(card(&html! {
				div class="ui-card-h" {
					div {
						h2 class="ui-card-title" { (count) @if count == 1 { " member" } @else { " members" } }
						p class="ui-card-sub" {
							"Everyone who can work in this team."
							@if ctx.perms.can(Action::Read, Resource::Role) {
								" What each role allows is under "
								a class="ui-link" href={ "/teams/" (ctx.team.id) "/settings/roles" } { "Roles" }
								"."
							}
						}
					}
				}
				(member_list(&ctx, &data))
				div class="ui-card-b" { (form_error()) }
			}))
			@if can_add { (add_dialog(&ctx, &data)) }
			@if can_add { (invite_dialog(&ctx, &data)) }
			(invite_list(&ctx, &data))
			(token_card(&ctx, &data, selected_member))
			@if ctx.perms.can(Action::Delete, Resource::Membership) { (remove_dialog(&ctx)) }
			@if ctx.perms.can(Action::Delete, Resource::ApiToken) {
				(revoke_token_dialog(ctx.team.id))
				(revoke_all_dialog(ctx.team.id))
			}
		}
	};
	let (title, lede) = head(&ctx);
	Ok(app_page(
		&ctx,
		"Members",
		&settings_crumbs(&ctx, "Members"),
		&settings_body_with(title, &lede, actions.as_ref(), &body),
	))
}

#[derive(Deserialize)]
struct AddSignals {
	email: String,
	newrole: String,
}

async fn add(
	State(s): State<AppState>,
	ctx: TeamCtx,
	ReadSignals(sig): ReadSignals<AddSignals>,
) -> Response {
	let Ok(role) = sig.newrole.parse::<i64>().map(RoleId) else {
		return sse::error("Pick a role.").into_response();
	};
	let result = async {
		service::add(&s.db, ctx.user.id, ctx.team.id, &sig.email, role).await?;
		load(&s, &ctx).await
	}
	.await;
	match result {
		Ok(data) => sse::patch(&member_list(&ctx, &data))
			.and(sse::signals(&json!({ "email": "", "_error": "" })))
			.and(close_script(ADD_DIALOG))
			.and(sse::toast("Member added"))
			.into_response(),
		Err(e) => error::action(&e),
	}
}

#[derive(Deserialize)]
struct RoleSignals {
	target: String,
	role: String,
	#[serde(default)]
	sel: String,
}

async fn change_role(
	State(s): State<AppState>,
	ctx: TeamCtx,
	ReadSignals(sig): ReadSignals<RoleSignals>,
) -> Response {
	let (Ok(member), Ok(role)) = (
		sig.target.parse::<i64>().map(UserId),
		sig.role.parse::<i64>().map(RoleId),
	) else {
		return sse::error("Pick a member and a role.").into_response();
	};
	let changed = service::update_role(&s.db, ctx.user.id, ctx.team.id, member, role).await;
	// The picker already shows the new role; redraw from the database so a
	// refused change snaps back.
	let data = match load(&s, &ctx).await {
		Ok(data) => data,
		Err(e) => return error::action(&e),
	};
	let redraw = sse::patch(&member_list(&ctx, &data)).and(sse::patch(&token_card(
		&ctx,
		&data,
		selected(&sig.sel),
	)));
	match changed {
		Ok(()) => redraw
			.and(sse::signals(
				&json!({ "target": "", "role": "", "_error": "" }),
			))
			.and(sse::toast("Role updated"))
			.into_response(),
		Err(e) => redraw.and(sse::error(&error::message(&e))).into_response(),
	}
}

#[derive(Deserialize)]
struct UnlockSignals {
	target: String,
}

#[derive(Deserialize)]
struct RemoveSignals {
	target: String,
	#[serde(default)]
	confirm: String,
	#[serde(default)]
	sel: String,
}

async fn unlock(
	State(s): State<AppState>,
	ctx: TeamCtx,
	ReadSignals(sig): ReadSignals<UnlockSignals>,
) -> Response {
	let Ok(member) = sig.target.parse::<i64>().map(UserId) else {
		return sse::error("Pick a member.").into_response();
	};
	let result = async {
		service::unlock(&s.db, ctx.user.id, ctx.team.id, member).await?;
		load(&s, &ctx).await
	}
	.await;
	match result {
		Ok(data) => sse::patch(&member_list(&ctx, &data))
			.and(sse::signals(&json!({ "target": "", "_error": "" })))
			.and(sse::toast("Sign-in unlocked"))
			.into_response(),
		Err(e) => error::action(&e),
	}
}

/// Takes the member out of the team. Their tokens go with them, so the token list is redrawn
/// too. Their email must be typed again here, so a forged request does not skip the question.
/// The dialog closes on success and shows the refusal in itself otherwise.
async fn remove(
	State(s): State<AppState>,
	ctx: TeamCtx,
	ReadSignals(sig): ReadSignals<RemoveSignals>,
) -> Response {
	let Ok(member) = sig.target.parse::<i64>().map(UserId) else {
		return sse::signals(&json!({ "_rm_error": "Pick a member." })).into_response();
	};
	// The service decides who may remove whom; this only compares what was typed, and it
	// reads the list the caller is allowed to read anyway.
	let email = match service::list(&s.db, ctx.user.id, ctx.team.id).await {
		Ok(list) => list
			.into_iter()
			.find(|m| m.user_id == member)
			.map(|m| m.email),
		Err(e) => return sse::signals(&json!({ "_rm_error": error::message(&e) })).into_response(),
	};
	if let Some(email) = email
		&& member != ctx.user.id
		&& sig.confirm.trim() != email
	{
		return sse::signals(&json!({ "_rm_error": format!("Type {email} to confirm.") }))
			.into_response();
	}
	let result = async {
		service::remove(&s.db, ctx.user.id, ctx.team.id, member).await?;
		load(&s, &ctx).await
	}
	.await;
	match result {
		Ok(data) => sse::patch(&member_list(&ctx, &data))
			.and(sse::patch(&token_card(
				&ctx,
				&data,
				selected(&sig.sel).filter(|m| *m != member),
			)))
			.and(sse::signals(
				&json!({ "target": "", "_rm_error": "", "_error": "" }),
			))
			.and(sse::script(
				"document.getElementById('remove-member-dialog')?.close()",
			))
			.and(sse::toast("Member removed"))
			.into_response(),
		Err(e) => sse::signals(&json!({ "_rm_error": error::message(&e) })).into_response(),
	}
}

#[derive(Deserialize)]
struct TokenSignals {
	target: String,
	token: String,
	#[serde(default)]
	sel: String,
}

#[derive(Deserialize)]
struct RevokeAllSignals {
	target: String,
	#[serde(default)]
	sel: String,
}

/// Revokes every token a member made in the team, one by one through the same service, so
/// each is checked and written to the audit log.
async fn revoke_all_tokens(
	State(s): State<AppState>,
	ctx: TeamCtx,
	ReadSignals(sig): ReadSignals<RevokeAllSignals>,
) -> Response {
	let Ok(member) = sig.target.parse::<i64>().map(UserId) else {
		return sse::signals(&json!({ "_tk_error": "Pick a member." })).into_response();
	};
	let result = async {
		for t in tokens::list_of_members(&s.db, ctx.user.id, ctx.team.id, None).await? {
			if t.user_id == member {
				tokens::revoke_of_member(&s.db, ctx.user.id, ctx.team.id, member, t.token.id)
					.await?;
			}
		}
		load(&s, &ctx).await
	}
	.await;
	match result {
		Ok(data) => sse::patch(&token_card(&ctx, &data, selected(&sig.sel)))
			.and(sse::signals(&json!({ "target": "", "_tk_error": "" })))
			.and(sse::script(
				"document.getElementById('revoke-all-tokens-dialog')?.close()",
			))
			.and(sse::toast("Tokens revoked"))
			.into_response(),
		Err(e) => sse::signals(&json!({ "_tk_error": error::message(&e) })).into_response(),
	}
}

/// Revokes one token of a member; it stops working at once.
async fn revoke_token(
	State(s): State<AppState>,
	ctx: TeamCtx,
	ReadSignals(sig): ReadSignals<TokenSignals>,
) -> Response {
	let (Ok(member), Ok(token)) = (
		sig.target.parse::<i64>().map(UserId),
		sig.token.parse::<i64>().map(ApiTokenId),
	) else {
		return sse::signals(&json!({ "_tk_error": "Pick a token." })).into_response();
	};
	let result = async {
		tokens::revoke_of_member(&s.db, ctx.user.id, ctx.team.id, member, token).await?;
		load(&s, &ctx).await
	}
	.await;
	match result {
		Ok(data) => sse::patch(&token_card(&ctx, &data, selected(&sig.sel)))
			.and(sse::signals(
				&json!({ "target": "", "token": "", "_tk_error": "" }),
			))
			.and(sse::script(
				"document.getElementById('revoke-member-token-dialog')?.close()",
			))
			.and(sse::toast("Token revoked"))
			.into_response(),
		Err(e) => sse::signals(&json!({ "_tk_error": error::message(&e) })).into_response(),
	}
}

#[derive(Deserialize)]
struct InviteSignals {
	invemail: String,
	invrole: String,
}

/// The link as the person who invited can use it: absolute with `PUBLIC_URL`, else made
/// absolute with this request's `Origin`, which the origin guard has already matched to the
/// site. It is shown back to this same browser only; emails never use a request header.
fn shown_link(headers: &HeaderMap, link: &str) -> String {
	if !link.starts_with('/') {
		return link.to_owned();
	}
	headers
		.get(header::ORIGIN)
		.and_then(|o| o.to_str().ok())
		.filter(|o| o.starts_with("http://") || o.starts_with("https://"))
		.map_or_else(|| link.to_owned(), |o| format!("{o}{link}"))
}

/// The page's answer to a new or resent invite: the list redrawn, the link when it was not
/// emailed, and a toast.
fn issued_response(ctx: &TeamCtx, data: &Data, headers: &HeaderMap, issued: &Issued) -> Response {
	let result = issued
		.link
		.as_deref()
		.map(|link| (issued, shown_link(headers, link)));
	let toast = if issued.emailed {
		format!("Invite sent to {}", issued.invite.email)
	} else {
		"Invite made; copy the link".to_owned()
	};
	sse::patch(&invite_list(ctx, data))
		.and(sse::patch(&invite_result(
			result.as_ref().map(|(i, l)| (*i, l.clone())),
		)))
		.and(sse::signals(
			&json!({ "invemail": "", "invite": "", "_error": "" }),
		))
		.and(close_script(INVITE_DIALOG))
		.and(sse::toast(&toast))
		.into_response()
}

async fn invite(
	State(s): State<AppState>,
	ctx: TeamCtx,
	headers: HeaderMap,
	ReadSignals(sig): ReadSignals<InviteSignals>,
) -> Response {
	let Ok(role) = sig.invrole.parse::<i64>().map(RoleId) else {
		return sse::error("Pick a role.").into_response();
	};
	let result = async {
		let issued = invites::create(&s, ctx.user.id, ctx.team.id, &sig.invemail, role).await?;
		Ok::<_, podkit_core::error::ServerError>((issued, load(&s, &ctx).await?))
	}
	.await;
	match result {
		Ok((issued, data)) => issued_response(&ctx, &data, &headers, &issued),
		Err(e) => error::action(&e),
	}
}

#[derive(Deserialize)]
struct InviteTarget {
	invite: String,
}

async fn resend(
	State(s): State<AppState>,
	ctx: TeamCtx,
	headers: HeaderMap,
	ReadSignals(sig): ReadSignals<InviteTarget>,
) -> Response {
	let Ok(id) = sig.invite.parse::<i64>().map(TeamInviteId) else {
		return sse::error("Pick an invite.").into_response();
	};
	let result = async {
		let issued = invites::resend(&s, ctx.user.id, ctx.team.id, id).await?;
		Ok::<_, podkit_core::error::ServerError>((issued, load(&s, &ctx).await?))
	}
	.await;
	match result {
		Ok((issued, data)) => issued_response(&ctx, &data, &headers, &issued),
		Err(e) => error::action(&e),
	}
}

async fn revoke(
	State(s): State<AppState>,
	ctx: TeamCtx,
	ReadSignals(sig): ReadSignals<InviteTarget>,
) -> Response {
	let Ok(id) = sig.invite.parse::<i64>().map(TeamInviteId) else {
		return sse::error("Pick an invite.").into_response();
	};
	let result = async {
		invites::revoke(&s.db, ctx.user.id, ctx.team.id, id).await?;
		load(&s, &ctx).await
	}
	.await;
	match result {
		Ok(data) => sse::patch(&invite_list(&ctx, &data))
			.and(sse::patch(&invite_result(None)))
			.and(sse::signals(&json!({ "invite": "", "_error": "" })))
			.and(sse::toast("Invite revoked"))
			.into_response(),
		Err(e) => error::action(&e),
	}
}

#[cfg(test)]
mod tests {
	use axum::http::StatusCode;
	use serde_json::json;

	use crate::testing::{
		assert_contains, assert_not_contains, get_html, page_main, post_signals, ui_login,
		ui_session,
	};
	use crate::tests::{
		PgPool, app, call, count, db_test, execute, only_id, team_role, user_id, user_with_team,
	};

	const OWNER: i64 = 1;
	const MEMBER: i64 = 2;

	async fn register(app: &axum::Router, name: &str) {
		let creds = json!({
			"name": name, "email": format!("{name}@example.com"), "password": "correct horse battery",
		});
		let (s, _) = call(app, "POST", "/api/v1/auth/register", None, Some(creds)).await;
		assert!(s.is_success());
	}

	use crate::tests::member_role as role_of;

	/// alice owns a team; bob joins it as a plain member. Returns
	/// (alice cookie, bob cookie, team).
	async fn team_with_member(app: &axum::Router) -> (String, String, i64) {
		let (alice, team) = ui_session(app, "alice").await;
		register(app, "bob").await;
		let (s, _, _) = post_signals(
			app,
			&format!("/teams/{team}/members"),
			Some(&alice),
			&json!({ "email": "bob@example.com", "newrole": MEMBER.to_string() }),
		)
		.await;
		assert_eq!(s, StatusCode::OK);
		(alice, ui_login(app, "bob").await, team)
	}

	#[db_test(migrator = "podkit_core::db::MIGRATOR")]
	async fn second_factor_and_last_sign_in_show_only_to_who_manages_members(db: PgPool) {
		let app = app(db.clone()).await;
		let (alice, bob, team) = team_with_member(&app).await;
		let page = format!("/teams/{team}/members");

		let (_, _, body) = get_html(&app, &page, Some(&alice)).await;
		for column in ["Two-factor", "Last sign-in"] {
			assert_contains(page_main(&body), column);
		}
		let (s, _, body) = get_html(&app, &page, Some(&bob)).await;
		assert_eq!(s, StatusCode::OK);
		for column in ["Two-factor", "Last sign-in"] {
			assert_not_contains(page_main(&body), column);
		}
	}

	#[db_test(migrator = "podkit_core::db::MIGRATOR")]
	async fn members_page_lists_members_roles_and_the_owners_controls(db: PgPool) {
		let app = app(db.clone()).await;
		let (alice, bob, team) = team_with_member(&app).await;
		let page = format!("/teams/{team}/members");

		let (s, _, body) = get_html(&app, &page, Some(&alice)).await;
		assert_eq!(s, StatusCode::OK);
		assert_contains(&body, "alice@example.com");
		assert_contains(&body, "bob@example.com");
		assert_contains(&body, "Add a member");
		assert_contains(&body, "<select");
		assert_contains(&body, "/settings/roles");

		// A plain member sees names and roles but no controls.
		let (s, _, body) = get_html(&app, &page, Some(&bob)).await;
		assert_eq!(s, StatusCode::OK);
		assert_contains(&body, "bob@example.com");
		assert_not_contains(&body, "<select");
		assert_not_contains(&body, "Add a member");
		assert_contains(&body, "/settings/roles");
	}

	#[db_test(migrator = "podkit_core::db::MIGRATOR")]
	async fn adding_a_member_by_email(db: PgPool) {
		let app = app(db.clone()).await;
		let (alice, team) = ui_session(&app, "alice").await;
		register(&app, "carol").await;
		let url = format!("/teams/{team}/members");

		let (_, _, body) = post_signals(
			&app,
			&url,
			Some(&alice),
			&json!({ "email": "carol@example.com", "newrole": MEMBER.to_string() }),
		)
		.await;
		assert_contains(&body, "Member added");
		assert_contains(&body, "member-list");
		assert_eq!(role_of(&db, team, "carol").await, MEMBER);

		let (_, _, body) = post_signals(
			&app,
			&url,
			Some(&alice),
			&json!({ "email": "carol@example.com", "newrole": MEMBER.to_string() }),
		)
		.await;
		assert_contains(&body, "user is already a member of this team");

		let (_, _, body) = post_signals(
			&app,
			&url,
			Some(&alice),
			&json!({ "email": "nobody@example.com", "newrole": MEMBER.to_string() }),
		)
		.await;
		assert_contains(&body, "Invite them by email instead");
		assert_eq!(count(&db, "team_members").await, 2);
	}

	#[db_test(migrator = "podkit_core::db::MIGRATOR")]
	async fn changing_a_role_works_and_a_refused_role_shows_an_inline_error(db: PgPool) {
		let app = app(db.clone()).await;
		let (alice, _, team) = team_with_member(&app).await;
		let (_, other_team) = user_with_team(&app, "zed").await;
		team_role(&db, 900, other_team, "Foreign").await;
		let bob = user_id(&db, "bob").await;
		let url = format!("/teams/{team}/members/role");

		let (_, _, body) = post_signals(
			&app,
			&url,
			Some(&alice),
			&json!({ "target": bob.to_string(), "role": OWNER.to_string() }),
		)
		.await;
		assert_contains(&body, "Role updated");
		assert_eq!(role_of(&db, team, "bob").await, OWNER);

		for refused in ["900", "424242"] {
			let (s, _, body) = post_signals(
				&app,
				&url,
				Some(&alice),
				&json!({ "target": bob.to_string(), "role": refused }),
			)
			.await;
			assert_eq!(s, StatusCode::OK);
			assert_contains(&body, "that role does not belong to this team");
			assert_contains(&body, "member-list");
			assert_eq!(role_of(&db, team, "bob").await, OWNER, "role {refused}");
		}

		// Someone who is not in this team can't be given a role in it.
		let (_, _, body) = post_signals(
			&app,
			&url,
			Some(&alice),
			&json!({ "target": "7", "role": MEMBER.to_string() }),
		)
		.await;
		assert_contains(&body, "member not found");
	}

	#[db_test(migrator = "podkit_core::db::MIGRATOR")]
	async fn a_member_without_update_permission_is_refused_a_forged_post(db: PgPool) {
		let app = app(db.clone()).await;
		let (_, bob, team) = team_with_member(&app).await;
		register(&app, "carol").await;
		let bob_id = user_id(&db, "bob").await;

		let (_, _, body) = post_signals(
			&app,
			&format!("/teams/{team}/members/role"),
			Some(&bob),
			&json!({ "target": bob_id.to_string(), "role": OWNER.to_string() }),
		)
		.await;
		assert_contains(&body, "You don't have permission to do that.");
		assert_eq!(role_of(&db, team, "bob").await, MEMBER);

		let (_, _, body) = post_signals(
			&app,
			&format!("/teams/{team}/members"),
			Some(&bob),
			&json!({ "email": "carol@example.com", "newrole": MEMBER.to_string() }),
		)
		.await;
		assert_contains(&body, "You don't have permission to do that.");
		assert_eq!(count(&db, "team_members").await, 2);
	}

	#[db_test(migrator = "podkit_core::db::MIGRATOR")]
	async fn another_teams_members_page_is_a_404_and_acts_on_nothing(db: PgPool) {
		let app = app(db.clone()).await;
		let (alice, team) = ui_session(&app, "alice").await;
		let (bob, _) = ui_session(&app, "bob").await;

		let (s, _, body) = get_html(&app, &format!("/teams/{team}/members"), Some(&bob)).await;
		assert_eq!(s, StatusCode::NOT_FOUND);
		assert_not_contains(&body, "alice@example.com");

		let (_, _, body) = post_signals(
			&app,
			&format!("/teams/{team}/members"),
			Some(&bob),
			&json!({ "email": "bob@example.com", "newrole": OWNER.to_string() }),
		)
		.await;
		assert_contains(&body, "That no longer exists.");
		assert_eq!(count(&db, "team_members").await, 2);

		let (s, _, _) = get_html(&app, &format!("/teams/{team}/members"), Some(&alice)).await;
		assert_eq!(s, StatusCode::OK);
	}

	#[db_test(migrator = "podkit_core::db::MIGRATOR")]
	async fn member_names_are_escaped(db: PgPool) {
		let app = app(db.clone()).await;
		let (alice, team) = ui_session(&app, "alice").await;
		let evil = "<script>alert(1)</script>";
		let creds = json!({
			"name": evil, "email": "evil@example.com", "password": "correct horse battery",
		});
		let (s, _) = call(&app, "POST", "/api/v1/auth/register", None, Some(creds)).await;
		assert!(s.is_success());
		post_signals(
			&app,
			&format!("/teams/{team}/members"),
			Some(&alice),
			&json!({ "email": "evil@example.com", "newrole": MEMBER.to_string() }),
		)
		.await;

		let (_, _, body) = get_html(&app, &format!("/teams/{team}/members"), Some(&alice)).await;
		assert_not_contains(&body, evil);
		assert_contains(&body, "&lt;script&gt;alert(1)&lt;/script&gt;");
	}

	#[db_test(migrator = "podkit_core::db::MIGRATOR")]
	async fn inviting_by_email_shows_the_link_lists_and_revokes(db: PgPool) {
		let app = app(db.clone()).await;
		let (alice, bob, team) = team_with_member(&app).await;
		let page = format!("/teams/{team}/members");

		let (_, _, body) = get_html(&app, &page, Some(&alice)).await;
		assert_contains(&body, "Invite by email");

		let (s, _, body) = post_signals(
			&app,
			&format!("{page}/invites"),
			Some(&alice),
			&json!({ "invemail": "newbie@example.com", "invrole": MEMBER.to_string() }),
		)
		.await;
		assert_eq!(s, StatusCode::OK);
		assert_contains(&body, "invite-list");
		assert_contains(&body, "newbie@example.com");
		// No PUBLIC_URL in tests: not emailed, the link is shown once, made absolute with the
		// browser's own origin.
		assert_contains(&body, "Not emailed");
		assert_contains(&body, "http://podkit.test/invite/");
		assert_eq!(count(&db, "team_invites").await, 1);

		// The page lists it without any link.
		let (_, _, body) = get_html(&app, &page, Some(&alice)).await;
		assert_contains(&body, "Pending invites");
		assert_contains(&body, "newbie@example.com");
		assert_not_contains(&body, "/invite/");
		assert_contains(&body, "Revoke");

		// A plain member sees the list, no form and no buttons, and a forged post fails.
		let (_, _, body) = get_html(&app, &page, Some(&bob)).await;
		let main = page_main(&body);
		assert_contains(main, "newbie@example.com");
		assert_not_contains(main, "Invite by email");
		assert_not_contains(main, "Revoke");
		assert_not_contains(main, "Resend");
		let id = only_id(&db, "team_invites").await;
		let (_, _, body) = post_signals(
			&app,
			&format!("{page}/invites/revoke"),
			Some(&bob),
			&json!({ "invite": id.to_string() }),
		)
		.await;
		assert_contains(&body, "You don't have permission to do that.");
		let (_, _, body) = post_signals(
			&app,
			&format!("{page}/invites"),
			Some(&bob),
			&json!({ "invemail": "x@example.com", "invrole": MEMBER.to_string() }),
		)
		.await;
		assert_contains(&body, "You don't have permission to do that.");
		assert_eq!(count(&db, "team_invites").await, 1);

		let (_, _, body) = post_signals(
			&app,
			&format!("{page}/invites/revoke"),
			Some(&alice),
			&json!({ "invite": id.to_string() }),
		)
		.await;
		assert_contains(&body, "Invite revoked");
		assert_eq!(count(&db, "team_invites").await, 0);
	}

	#[db_test(migrator = "podkit_core::db::MIGRATOR")]
	async fn nobody_hands_out_or_changes_more_than_their_own_role(db: PgPool) {
		let app = app(db.clone()).await;
		let (alice, team) = ui_session(&app, "alice").await;
		register(&app, "bob").await;
		register(&app, "carol").await;
		// A team role that manages memberships and reads, nothing else.
		crate::tests::team_role(&db, 901, team, "Recruiter").await;
		execute(
			&db,
			"INSERT INTO role_permissions (role_id, permission_id)
			SELECT 901, id FROM permissions WHERE resource = 'membership' OR action = 'read'",
		)
		.await;
		let url = format!("/teams/{team}/members");
		let (_, _, body) = post_signals(
			&app,
			&url,
			Some(&alice),
			&json!({ "email": "bob@example.com", "newrole": "901" }),
		)
		.await;
		assert_contains(&body, "Member added");
		let bob = ui_login(&app, "bob").await;

		// Adding with a wider role is refused; with one inside bob's own it works.
		let (_, _, body) = post_signals(
			&app,
			&url,
			Some(&bob),
			&json!({ "email": "carol@example.com", "newrole": OWNER.to_string() }),
		)
		.await;
		assert_contains(&body, "more than yours");
		// Bob shares no team with carol, so he invites her; alice, the instance administrator, adds.
		let (_, _, body) = post_signals(
			&app,
			&url,
			Some(&alice),
			&json!({ "email": "carol@example.com", "newrole": MEMBER.to_string() }),
		)
		.await;
		assert_contains(&body, "Member added");

		// Raising carol past bob, or touching alice (who can do more than bob), is refused.
		let carol = user_id(&db, "carol").await;
		let alice_id = user_id(&db, "alice").await;
		let role_url = format!("{url}/role");
		for (target, role, refused) in [
			(carol, OWNER, "more than yours"),
			(alice_id, MEMBER, "can do more than you"),
		] {
			let (_, _, body) = post_signals(
				&app,
				&role_url,
				Some(&bob),
				&json!({ "target": target.to_string(), "role": role.to_string() }),
			)
			.await;
			assert_contains(&body, refused);
		}
		assert_eq!(role_of(&db, team, "carol").await, MEMBER);
		assert_eq!(role_of(&db, team, "alice").await, OWNER);

		let (_, _, body) = post_signals(
			&app,
			&role_url,
			Some(&bob),
			&json!({ "target": carol.to_string(), "role": "901" }),
		)
		.await;
		assert_contains(&body, "Role updated");
		assert_eq!(role_of(&db, team, "carol").await, 901);
	}

	#[db_test(migrator = "podkit_core::db::MIGRATOR")]
	async fn an_owner_removes_a_member_and_sees_and_revokes_member_tokens(db: PgPool) {
		let app = app(db.clone()).await;
		let (alice, bob, team) = team_with_member(&app).await;
		let page = format!("/teams/{team}/members");
		let bob_id = user_id(&db, "bob").await;
		// A token of bob's, made on his own tokens page.
		let tokens = format!("/teams/{team}/settings/api-tokens");
		let form = json!({ "name": "bobs-ci", "expires": "30", "s_read": true });
		let (_, _, made) = post_signals(&app, &tokens, Some(&bob), &form).await;
		let secret = made[made.find("pk_").unwrap()..]
			.chars()
			.take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
			.collect::<String>();
		let (s, _) = call(&app, "GET", "/api/v1/teams", Some(&secret), None).await;
		assert_eq!(s, StatusCode::OK);

		// The Owner sees the token and the controls; bob sees neither.
		let (_, _, body) = get_html(&app, &page, Some(&alice)).await;
		assert_contains(&body, "Members' API tokens");
		assert_contains(&body, "bobs-ci");
		assert_contains(&body, "remove-member-dialog");
		let (_, _, body) = get_html(&app, &page, Some(&bob)).await;
		assert_not_contains(&body, "bobs-ci");
		assert_not_contains(&body, "remove-member-dialog");
		assert_not_contains(&body, "Members' API tokens");

		// Not a member with a role that holds neither permission: the actions are refused.
		let (_, _, body) = post_signals(
			&app,
			&format!("{page}/remove"),
			Some(&bob),
			&json!({ "target": bob_id.to_string() }),
		)
		.await;
		assert_contains(&body, "_rm_error");
		assert_eq!(count(&db, "team_members").await, 2);

		// Revoke the token alone: bob stays, the token stops.
		let token = only_id(&db, "api_tokens").await;
		let (_, _, body) = post_signals(
			&app,
			&format!("{page}/tokens/revoke"),
			Some(&alice),
			&json!({ "target": bob_id.to_string(), "token": token.to_string() }),
		)
		.await;
		assert_contains(&body, "Token revoked");
		assert_eq!(count(&db, "api_tokens").await, 0);
		assert_eq!(count(&db, "team_members").await, 2);
		let (s, _) = call(&app, "GET", "/api/v1/teams", Some(&secret), None).await;
		assert_eq!(s, StatusCode::UNAUTHORIZED);

		// Removing needs his email typed; a forged post without it changes nothing.
		for typed in [
			json!({ "target": bob_id.to_string() }),
			json!({ "target": bob_id.to_string(), "confirm": "BOB@example.com" }),
		] {
			let (_, _, body) =
				post_signals(&app, &format!("{page}/remove"), Some(&alice), &typed).await;
			assert_contains(&body, "Type bob@example.com to confirm.");
		}
		assert_eq!(count(&db, "team_members").await, 2);
		// His access card lists what he can do, then goes with him.
		let (_, _, body) = get_html(&app, &format!("{page}?member={bob_id}"), Some(&alice)).await;
		assert_contains(page_main(&body), "bob's access");
		assert_contains(page_main(&body), "member since");

		// Remove bob: the page redraws without him, and his own page for the team is gone.
		let (_, _, body) = post_signals(
			&app,
			&format!("{page}/remove"),
			Some(&alice),
			&json!({ "target": bob_id.to_string(), "confirm": "bob@example.com" }),
		)
		.await;
		assert_contains(&body, "Member removed");
		assert_not_contains(&body, "bob@example.com");
		assert_eq!(count(&db, "team_members").await, 1);
		let (s, _, _) = get_html(&app, &page, Some(&bob)).await;
		assert_eq!(s, StatusCode::NOT_FOUND);
	}

	#[db_test(migrator = "podkit_core::db::MIGRATOR")]
	async fn removing_the_only_owner_or_oneself_shows_the_refusal_in_the_dialog(db: PgPool) {
		let app = app(db.clone()).await;
		let (alice, _, team) = team_with_member(&app).await;
		let page = format!("/teams/{team}/members");
		let alice_id = user_id(&db, "alice").await;
		let (_, _, body) = post_signals(
			&app,
			&format!("{page}/remove"),
			Some(&alice),
			&json!({ "target": alice_id.to_string() }),
		)
		.await;
		assert_contains(&body, "can't remove yourself");
		assert_eq!(count(&db, "team_members").await, 2);
		// No remove button for oneself.
		let (_, _, body) = get_html(&app, &page, Some(&alice)).await;
		assert_not_contains(&body, "Remove alice from the team");
		assert_contains(&body, "Remove bob from the team");
	}
}
