//! The request log: one line per request the proxy served an application that asked for it.
//!
//! The lines are written and kept by the agent of the application's server (`agent::requestlog`);
//! this slice holds the switch and its settings, tells each agent which applications log
//! ([`sync`]), and asks it to search. The proxy records an application's routers from the next
//! deploy on, by the label [`proto::Routing::request_log`] asks for; switching off stops the
//! agent storing lines at once, and keeps the stored ones until their retention.

mod routes;
pub mod service;
pub mod sync;
#[cfg(test)]
mod tests;

pub use routes::router;

/// How long lines are kept unless the application says otherwise.
pub const DEFAULT_RETENTION_HOURS: i32 = 24;
/// The longest retention.
pub const MAX_RETENTION_HOURS: i32 = 168;
/// What the request logs of one server may take, in MB, unless the team says otherwise.
pub const DEFAULT_MAX_MB: i32 = 256;
/// Lines a search returns when it does not say.
pub const DEFAULT_LIMIT: u32 = 200;
/// The most lines a search returns (the agent's own cap).
pub const MAX_LIMIT: u32 = 2000;
