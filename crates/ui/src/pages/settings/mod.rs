//! Team settings: members, the team itself, registration and appearance.

use axum::Router;

use podkit_core::state::AppState;

mod administration;
mod appearance;
mod audit;
mod authentication;
mod builds;
mod egress;
mod frame;
mod instance_backup;
mod members;
mod policies;
mod registration;
mod roles;
pub(crate) mod secret_providers;
mod tailscale;
mod team;
mod tokens;
mod usage;
mod volume_sources;

/// The theme choice and browser habits, on Appearance and on Profile.
pub(crate) use appearance::{Back, appearance_card};
/// The settings frame, for pages of other areas that sit among them (the Hugging Face token).
pub use audit::activity;
pub use frame::{head, settings_body, settings_body_with, settings_crumbs};
/// Revoking a token from the team's MCP page: the same dialog and route as the tokens page.
pub(crate) use tokens::{revoke_dialog, revoke_open};

pub fn router() -> Router<AppState> {
	Router::new()
		.merge(team::router())
		.merge(members::router())
		.merge(roles::router())
		.merge(registration::router())
		.merge(instance_backup::router())
		.merge(authentication::router())
		.merge(appearance::router())
		.merge(tokens::router())
		.merge(tailscale::router())
		.merge(audit::router())
		.merge(builds::router())
		.merge(usage::router())
		.merge(administration::router())
		.merge(volume_sources::router())
		.merge(policies::router())
		.merge(secret_providers::router())
}
