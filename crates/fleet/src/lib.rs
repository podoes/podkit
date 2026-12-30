//! Talks to a podkit-agent: connect, run containers, follow what they do. No database, no
//! accounts.

mod client;
#[cfg(feature = "containers")]
mod containers;
#[cfg(any(
	feature = "containers",
	feature = "logs",
	feature = "networks",
	feature = "terminal",
	feature = "volumes"
))]
mod encode;
pub mod error;
#[cfg(feature = "full")]
mod full;
/// Installing the agent on a server.
#[cfg(feature = "install")]
pub mod install;
#[cfg(feature = "containers")]
mod launch;
#[cfg(feature = "logs")]
mod logs;
#[cfg(feature = "networks")]
mod networks;
#[cfg(feature = "stats")]
mod stats;
#[cfg(feature = "terminal")]
mod terminal;
/// Reaching another machine's agent over ssh.
#[cfg(feature = "ssh")]
pub mod tunnel;
#[cfg(feature = "volumes")]
mod volumes;

pub use client::{AgentClient, EventStream};
pub use error::FleetError;
#[cfg(feature = "full")]
pub use full::{IngressCall, MalformedEvent, PodgateEventsAnswer};
#[cfg(feature = "containers")]
pub use launch::LaunchUnguarded;
/// The types the agent speaks.
pub use proto;
#[cfg(feature = "terminal")]
pub use terminal::AgentTerminal;
/// The frames of [`AgentTerminal::socket`].
#[cfg(feature = "terminal")]
pub use tokio_tungstenite::tungstenite;
