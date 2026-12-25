//! `podkit up`: a directory uploaded as a `tar.gz` and built like a clone.
//!
//! The control plane keeps each archive as a file in its data directory, named by its SHA-256,
//! and never opens it: the agent that builds it unpacks it ([`stage`]). The data directory
//! already survives restarts, and it is reachable whichever server builds or runs the
//! application, so a build server, a move and a failover need nothing extra. The bytes count
//! against the team's disk quota.
//!
//! A deployment names the archive it built (`deployments.upload_id`); a redeploy, a rebuild
//! and a move read it from there. The archives of the last [`KEPT`] deployments stay.

mod routes;
pub mod service;
pub mod stage;
pub mod store;

#[cfg(test)]
mod tests;

pub use routes::router;

/// Deployments whose archives are kept.
pub const KEPT: i64 = 5;
/// The size limit of an archive until the administrator sets one.
pub const DEFAULT_MAX_MB: i64 = 200;
/// The largest limit the administrator may set.
pub const MAX_MAX_MB: i64 = 2048;
/// Uploads a team may start in an hour.
pub const PER_HOUR: i64 = 30;
/// Uploads of a team that may be read at once.
pub const AT_ONCE: i64 = 2;
