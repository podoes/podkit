//! Web terminal (roadmap B5): an interactive shell in a running container (an application,
//! a database or a stack service), from the browser.
//!
//! `podkit exec` uses the same WebSocket and can name a command to run instead of the shell.
//!
//! The browser opens a WebSocket to the server, the server opens one to the container's
//! agent, and the agent runs a TTY `exec` through Podman. The server is the only place
//! decisions are made: the `terminal` permission, the API-token rule (`exec`, which `root`
//! carries), the
//! origin guard, the idle timeout, the audit trail and the team's optional transcript.
//! The agent just wires an exec to a socket.

#[cfg(test)]
mod live_tests;
mod pump;
mod routes;
pub mod service;
#[cfg(test)]
pub(crate) mod tests;

pub use routes::{router, ws_router};
