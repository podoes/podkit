//! Wire types shared by the control plane and `podkit-agent`.
//!
//! Streams are `application/x-ndjson` of [`Event`], one per line, ending with
//! exactly one terminal event ([`Event::Deployed`], [`Event::DumpWritten`],
//! [`Event::Done`] or [`Event::Failed`]).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub mod access;
pub mod bucket;
pub mod bundle;
pub mod cidr;
pub mod data;
pub mod egress;
pub mod host;
pub mod names;
pub mod quadlet;
pub mod requests;
pub mod sandbox;
pub mod upload;

pub use egress::{Egress, EgressRules, EgressState, EgressStatus};

mod backup;
mod build;
mod database;
mod deploy;
mod events;
mod gateway;
mod health;
mod ingress;
mod jobs;
mod logs;
mod networks;
mod scan;
mod stats;
mod terminal;

pub use backup::*;
pub use build::*;
pub use database::*;
pub use deploy::*;
pub use events::*;
pub use gateway::*;
pub use health::*;
pub use ingress::*;
pub use jobs::*;
pub use logs::*;
pub use networks::*;
pub use scan::*;
pub use stats::*;
pub use terminal::*;

/// Body of every non-2xx agent response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorBody {
	/// Error message.
	pub error: String,
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod dns_tests;

#[cfg(test)]
mod unknown_from_a_newer_agent;
