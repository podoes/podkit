//! What the tests of the pages share: everything `podkit_core::tests` has (a test
//! `AppState`, requests, the SQL a page test may not write itself), with [`app`] and its
//! variants over the whole router, pages included.

mod access_rules;
mod action_snapshots;
mod administration;
mod api_tokens;
mod assets;
mod avatars;
mod clicks;
mod cross_origin;
mod design;
mod edge;
mod egress;
mod failover;
mod firewall;
mod foreign_team_404;
mod log_ui;
mod mcp_servers;
mod page_snapshots;
mod password;
mod placement;
mod quota_defaults;
mod routes;
mod session_cookie;
mod shared_env;
mod sso;
mod stream_access;
mod suspended;
mod tailscale;
mod throttle;
mod trusted_proxies;
mod two_factor;
mod ui;
mod volume_backups;

use axum::Router;
use podkit_core::state::{Registration, TeamCreation};
pub use podkit_core::tests::*;

/// The whole application over a test [`state`]: the API and the web UI.
pub async fn app(db: PgPool) -> Router {
	crate::routes(state(db)).await.unwrap()
}

/// Like [`app`], with another registration policy (tests default to `Open`). On `first-user`
/// the first account needs [`SETUP_TOKEN`], as on a freshly started instance.
pub async fn app_with_registration(db: PgPool, registration: Registration) -> Router {
	crate::routes(state_with_registration(db, registration))
		.await
		.unwrap()
}

/// Like [`app`], with another team creation policy (tests default to `Anyone`).
pub async fn app_with_team_creation(db: PgPool, team_creation: TeamCreation) -> Router {
	crate::routes(state_with_team_creation(db, team_creation))
		.await
		.unwrap()
}

/// [`app`] on a policy with the setup token armed as [`SETUP_TOKEN`], whatever the policy.
pub async fn app_with_setup_token(db: PgPool, registration: Registration) -> Router {
	crate::routes(state_with_setup_token(db, registration))
		.await
		.unwrap()
}
