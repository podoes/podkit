//! The stages a deployment goes through, as the pages name them. The application's page, the
//! environment's banner and the sidebar's card all read this, so they cannot disagree about
//! how many steps there are or which one is running.

use std::ops::RangeInclusive;

use sqlx::PgExecutor;

use super::DeploymentStatus;
use crate::health_gate::State as GateState;
use crate::ids::ApplicationId;

const HEALTH: &str = "Health check";
const SWITCH: &str = "Switch traffic";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stages {
	/// A git source is cloned and built, a ready-made image is pulled. The health check is
	/// there only for an application that waits for one.
	pub names: Vec<&'static str>,
	/// The stages being worked on, as indexes into `names`; `None` while it waits in the
	/// queue. Cloning and building are one job to the worker, so the two are current
	/// together rather than guessed apart.
	pub at: Option<RangeInclusive<usize>>,
}

impl Stages {
	/// `gated` is whether the application is set to wait for a health check; a deployment
	/// that already has a verdict from one (`gate`) counts too.
	#[must_use]
	pub fn new(git: bool, gated: bool, status: DeploymentStatus, gate: Option<GateState>) -> Self {
		let mut names = if git {
			vec!["Clone", "Build", "Start"]
		} else {
			vec!["Pull", "Start"]
		};
		let start = names.len() - 1;
		if gated || gate.is_some() {
			names.push(HEALTH);
		}
		names.push(SWITCH);
		let at = match (status, gate) {
			(DeploymentStatus::Queued, _) => None,
			(DeploymentStatus::Building, _) => Some(0..=start - 1),
			(_, Some(GateState::Waiting)) => Some(start + 1..=start + 1),
			(_, Some(GateState::Healthy)) => Some(names.len() - 1..=names.len() - 1),
			_ => Some(start..=start),
		};
		Self { names, at }
	}

	/// The number of the running step, from 1; 0 while it waits in the queue.
	#[must_use]
	pub fn number(&self) -> usize {
		self.at.as_ref().map_or(0, |at| at.end() + 1)
	}

	/// What is happening, in a word or two.
	#[must_use]
	pub fn doing(&self) -> &'static str {
		match self.at.as_ref().map(|at| self.names[*at.end()]) {
			None => "Waiting to start",
			Some("Pull") => "Pulling",
			Some("Clone" | "Build") => "Building",
			Some("Start") => "Starting",
			Some(SWITCH) => "Switching traffic",
			Some(other) => other,
		}
	}
}

/// What of an application decides its stages: whether it is built from git, and whether it
/// waits for a health check.
///
/// # Errors
/// The database rejects the read.
pub async fn shape(
	db: impl PgExecutor<'_>,
	application: ApplicationId,
) -> Result<(bool, bool), sqlx::Error> {
	sqlx::query_as(
		"SELECT source_kind = 'git',
			EXISTS (SELECT 1 FROM application_health h WHERE h.application_id = a.id)
		FROM applications a WHERE a.id = $1",
	)
	.bind(application)
	.fetch_one(db)
	.await
}

#[cfg(test)]
mod tests {
	use super::DeploymentStatus::{Building, Deploying, Queued};
	use super::*;

	#[test]
	fn an_image_is_pulled_and_a_git_source_is_built() {
		let image = Stages::new(false, false, Building, None);
		assert_eq!(image.names, ["Pull", "Start", "Switch traffic"]);
		assert_eq!((image.number(), image.doing()), (1, "Pulling"));
		let git = Stages::new(true, false, Building, None);
		assert_eq!(git.names, ["Clone", "Build", "Start", "Switch traffic"]);
		assert_eq!(git.at, Some(0..=1));
		assert_eq!((git.number(), git.doing()), (2, "Building"));
	}

	#[test]
	fn the_health_check_is_a_step_only_for_an_application_that_has_one() {
		let waiting = Stages::new(false, true, Deploying, Some(GateState::Waiting));
		assert_eq!(
			waiting.names,
			["Pull", "Start", "Health check", "Switch traffic"]
		);
		assert_eq!((waiting.number(), waiting.doing()), (3, "Health check"));
		let healthy = Stages::new(true, false, Deploying, Some(GateState::Healthy));
		assert_eq!(healthy.names.len(), 5);
		assert_eq!(
			(healthy.number(), healthy.doing()),
			(5, "Switching traffic")
		);
		let starting = Stages::new(true, true, Deploying, None);
		assert_eq!((starting.number(), starting.doing()), (3, "Starting"));
		let queued = Stages::new(false, false, Queued, None);
		assert_eq!((queued.number(), queued.doing()), (0, "Waiting to start"));
	}
}
