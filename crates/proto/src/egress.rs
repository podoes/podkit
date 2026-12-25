//! Outbound limits for the containers of limited teams: what the control plane sends with a
//! launch request ([`Egress`]) and what the agent says it enforces ([`EgressStatus`]).

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::cidr::Cidr;

/// Most ports and most ranges a policy may name.
pub const MAX_ENTRIES: usize = 64;
/// Largest connection count or new-connection rate a policy may name.
pub const MAX_RATE: u32 = 1_000_000;

/// A launch request's egress limits: present for a limited team, absent for any other.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Egress {
	/// The agent refuses to start the container when it cannot apply [`Egress::rules`]; when
	/// false it starts it and reports the server as not enforced.
	pub required: bool,
	/// What a limited container may not do.
	pub rules: EgressRules,
}

/// What a limited container may not do. Destinations in the subnets of the server's own Podman
/// networks stay reachable, whatever the ranges say.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct EgressRules {
	/// Destination ports, TCP and UDP, refused.
	#[serde(default)]
	pub blocked_ports: Vec<u16>,
	/// Destination ranges refused (`169.254.0.0/16`, `fc00::/7`).
	#[serde(default)]
	pub blocked_cidrs: Vec<String>,
	/// Most simultaneous connections one container may have; 0 is no limit.
	#[serde(default)]
	pub max_connections: u32,
	/// Most new connections per second one container may open; 0 is no limit.
	#[serde(default)]
	pub new_per_second: u32,
}

impl EgressRules {
	/// Checks what serde cannot and puts ports and ranges in one order without repeats.
	///
	/// # Errors
	/// A message naming the first thing wrong.
	pub fn normalized(&self) -> Result<Self, String> {
		if self.blocked_ports.contains(&0) {
			return Err("a port must be between 1 and 65535".to_owned());
		}
		let ports: BTreeSet<u16> = self.blocked_ports.iter().copied().collect();
		let mut cidrs = BTreeSet::new();
		for raw in &self.blocked_cidrs {
			let cidr = Cidr::parse(raw)?;
			cidrs.insert(cidr.to_string());
		}
		if ports.len() > MAX_ENTRIES || cidrs.len() > MAX_ENTRIES {
			return Err(format!(
				"at most {MAX_ENTRIES} ports and {MAX_ENTRIES} ranges"
			));
		}
		if self.max_connections > MAX_RATE || self.new_per_second > MAX_RATE {
			return Err(format!("a connection limit is at most {MAX_RATE}"));
		}
		Ok(Self {
			blocked_ports: ports.into_iter().collect(),
			blocked_cidrs: cidrs.into_iter().collect(),
			max_connections: self.max_connections,
			new_per_second: self.new_per_second,
		})
	}
}

/// Whether a server enforces the limits it was given.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EgressState {
	/// The rules are in force: the agent applied them and read them back.
	Enforced,
	/// The limits cannot be applied here, or the last attempt failed; see the reason.
	NotEnforced,
	/// No team that is limited uses this server: nothing needs enforcing, whether or not the
	/// tools to limit are there.
	Idle,
	/// A state a newer agent reports and this build does not know. Never counts as enforced.
	#[serde(other)]
	Unknown,
}

/// What the agent says about egress limits (`GET /v1/health`). An older agent says nothing, which
/// the control plane shows as unknown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EgressStatus {
	/// See [`EgressState`].
	pub state: EgressState,
	/// How it is done: `rootless nft`, `nft`, or `none`.
	pub backend: String,
	/// Why it is not enforced.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub reason: Option<String>,
	/// The limited containers that run now (the first fifty).
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub containers: Vec<String>,
	/// The rules in force, when any.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub rules: Option<EgressRules>,
	/// Whether a container of a limited team is refused when the limits cannot be applied.
	#[serde(default)]
	pub required: bool,
	/// Whether the builds of a limited team are limited. Never: rootless Podman cannot put a
	/// build step on a bridge network, so a build's own network is out of reach of the table.
	#[serde(default)]
	pub builds: bool,
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn rules_are_sorted_deduplicated_and_bounded() {
		let rules = EgressRules {
			blocked_ports: vec![3334, 25, 25],
			blocked_cidrs: vec!["10.1.2.3/8".to_owned(), "10.0.0.0/8".to_owned()],
			max_connections: 5,
			new_per_second: 0,
		};
		let n = rules.normalized().unwrap();
		assert_eq!(n.blocked_ports, [25, 3334]);
		assert_eq!(n.blocked_cidrs, ["10.0.0.0/8"]);
		for bad in [
			EgressRules {
				blocked_ports: vec![0],
				..EgressRules::default()
			},
			EgressRules {
				blocked_cidrs: vec!["10.0.0.0/33".to_owned()],
				..EgressRules::default()
			},
			EgressRules {
				blocked_cidrs: vec!["not an address".to_owned()],
				..EgressRules::default()
			},
			EgressRules {
				max_connections: MAX_RATE + 1,
				..EgressRules::default()
			},
			EgressRules {
				blocked_ports: (1..=65).collect(),
				..EgressRules::default()
			},
		] {
			assert!(bad.normalized().is_err(), "{bad:?}");
		}
	}
}
