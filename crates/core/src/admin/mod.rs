//! The instance administrator's console (#296): who the people and teams of this podkit are,
//! what they use, and the few things only the administrator may do to them: suspend, delete,
//! and hand the role to someone else.
//!
//! Everything here is for the instance administrator, the one account the
//! database marks as such, and nobody else. [`service`] asks [`is_instance_admin`] first in
//! every function and answers 404 to anyone else, so a route or a page that forgot to check
//! still shows nothing. The API is session-only: an API token belongs to a team, and the
//! token gate refuses these paths for every token.
//!
//! The console never reads a secret: no environment value, password hash, 2FA secret or
//! token reaches a response. There is no impersonation and no password reset.
//!
//! [`is_instance_admin`]: crate::quotas::service::is_instance_admin

mod routes;
pub mod service;
pub(crate) mod stop;
#[cfg(test)]
mod tests;

pub use routes::{admin_router, teams_router, users_router};
