//! Limits a resource must carry when its team has a CPU or memory limit.
//!
//! CPU and memory are counted as what a team *reserves*: the limits set on its applications,
//! databases and models. A resource with no limit reserves nothing, so without this a team
//! could run what it likes under a quota. A team with a CPU or a memory limit is *limited*:
//! [`required`] says every container of it carries both a CPU and a memory limit, and its
//! methods fill in the instance's default container limit (see [`super::defaults`]) where a
//! request names none, and refuse a request that takes a limit away. Any other team gets
//! [`Required::NONE`], which changes nothing.

use sqlx::PgPool;

use super::QuotaKind;
use super::defaults::{self, Container};
use super::service::limits;
use crate::error::{AppResult, ServerError};
use crate::ids::TeamId;

/// What a team's quota demands of each resource. `None` is not demanded.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Required {
	/// The CPU limit to fill in, in cores, when the team has a CPU limit.
	pub cpu_cores: Option<f64>,
	/// The memory limit to fill in, in MB, when the team has a memory limit.
	pub memory_mb: Option<i32>,
}

/// What the limits of the team that owns `project` demand.
///
/// # Errors
/// Database failures only.
pub async fn required_in_project(
	db: &PgPool,
	project: crate::ids::ProjectId,
) -> Result<Required, sqlx::Error> {
	match crate::quotas::service::team_of_project(db, project).await? {
		Some(team) => required(db, team).await,
		None => Ok(Required::NONE),
	}
}

/// The most a build of a limited team may use.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BuildCap {
	/// Cores.
	pub cpu_cores: f64,
	/// Megabytes.
	pub memory_mb: i64,
}

/// Whether `team` has a CPU or memory limit: what makes it "limited" for everything that
/// asks of a limited team more than of the rest.
///
/// # Errors
/// Database failures only.
pub async fn is_limited(db: &PgPool, team: TeamId) -> Result<bool, sqlx::Error> {
	let limits = limits(db, team).await?;
	Ok(limits.contains_key(&QuotaKind::CpuMillis) || limits.contains_key(&QuotaKind::MemoryMb))
}

/// The instance's build cap when `team` has a CPU or memory limit, else `None`: a team with
/// no such limit builds as it always did.
///
/// # Errors
/// Database failures only.
pub async fn build_cap(db: &PgPool, team: TeamId) -> Result<Option<BuildCap>, sqlx::Error> {
	if !is_limited(db, team).await? {
		return Ok(None);
	}
	let container = defaults::load(db).await?.container;
	#[allow(clippy::cast_precision_loss, reason = "a few thousand millicores")]
	Ok(Some(BuildCap {
		cpu_cores: container.build_cpu_millis as f64 / 1000.0,
		memory_mb: container.build_memory_mb,
	}))
}

/// What `team`'s CPU and memory limits demand.
///
/// # Errors
/// Database failures only.
pub async fn required(db: &PgPool, team: TeamId) -> Result<Required, sqlx::Error> {
	if !is_limited(db, team).await? {
		return Ok(Required::NONE);
	}
	Ok(Required::of(
		defaults::load(db).await?.container,
		true,
		true,
	))
}

impl Required {
	/// A team without a CPU or memory limit.
	pub const NONE: Self = Self {
		cpu_cores: None,
		memory_mb: None,
	};

	fn of(container: Container, cpu: bool, memory: bool) -> Self {
		Self {
			#[allow(clippy::cast_precision_loss, reason = "a few thousand millicores")]
			cpu_cores: cpu.then(|| container.cpu_millis as f64 / 1000.0),
			memory_mb: memory.then(|| i32::try_from(container.memory_mb).unwrap_or(i32::MAX)),
		}
	}

	/// For a resource being made: a limit that was not given becomes the default.
	pub fn fill(&self, memory: &mut Option<i32>, cpu: &mut Option<f64>) {
		if let Some(default) = self.memory_mb {
			memory.get_or_insert(default);
		}
		if let Some(default) = self.cpu_cores {
			cpu.get_or_insert(default);
		}
	}

	/// For a container that is about to run, as a deploy spec states its limits: stack services
	/// and scheduled tasks have no stored limit to fill in earlier.
	pub fn fill_container(&self, memory_bytes: &mut Option<i64>, cpu_cores: &mut Option<f64>) {
		if let Some(mb) = self.memory_mb
			&& memory_bytes.is_none_or(|b| b <= 0)
		{
			*memory_bytes = Some(i64::from(mb) * 1024 * 1024);
		}
		if let Some(cores) = self.cpu_cores
			&& cpu_cores.is_none_or(|c| !c.is_finite() || c <= 0.0)
		{
			*cpu_cores = Some(cores);
		}
	}

	/// For a resource being changed: a limit it has cannot be taken away, and one it never
	/// had becomes the default. `what` names it in the refusal: "application".
	///
	/// # Errors
	/// `Validation` saying which limit to set.
	pub fn keep(
		&self,
		what: &str,
		was: (Option<i32>, Option<f32>),
		memory: &mut Option<i32>,
		cpu: &mut Option<f64>,
	) -> AppResult<()> {
		if self.cpu_cores.is_some() && cpu.is_none() && was.1.is_some() {
			return Err(missing("CPU", what));
		}
		if self.memory_mb.is_some() && memory.is_none() && was.0.is_some() {
			return Err(missing("memory", what));
		}
		self.fill(memory, cpu);
		Ok(())
	}

	/// For something about to run: it must carry the limits the team's quota asks of it.
	///
	/// # Errors
	/// `Validation` saying which limit to set.
	pub fn check_set(&self, what: &str, memory: Option<i32>, cpu: Option<f32>) -> AppResult<()> {
		if self.cpu_cores.is_some() && cpu.is_none_or(|c| !(c.is_finite() && c > 0.0)) {
			return Err(missing("CPU", what));
		}
		if self.memory_mb.is_some() && memory.is_none_or(|m| m < 1) {
			return Err(missing("memory", what));
		}
		Ok(())
	}

	/// For a resource that has no sensible default, such as a model: a missing memory limit is
	/// refused.
	///
	/// # Errors
	/// `Validation` saying to set it.
	pub fn need_memory(&self, what: &str, memory: Option<i32>) -> AppResult<()> {
		if self.memory_mb.is_some() && memory.is_none() {
			return Err(missing("memory", what));
		}
		Ok(())
	}

	/// For a copy of a resource: the limits it had, or the default where it had none.
	#[must_use]
	pub fn inherit(&self, memory: Option<i32>, cpu: Option<f32>) -> (Option<i32>, Option<f32>) {
		let memory = memory.filter(|m| *m > 0);
		let cpu = cpu.filter(|c| c.is_finite() && *c > 0.0);
		#[allow(clippy::cast_possible_truncation, reason = "the column is a REAL")]
		let default = self.cpu_cores.map(|c| c as f32);
		(memory.or(self.memory_mb), cpu.or(default))
	}
}

fn missing(which: &str, what: &str) -> ServerError {
	ServerError::Validation(format!(
		"This team has a CPU or memory limit, so set a {which} limit on the {what}."
	))
}

#[cfg(test)]
mod tests {
	use super::*;

	const BOTH: Required = Required {
		cpu_cores: Some(0.5),
		memory_mb: Some(512),
	};

	#[test]
	fn fill_gives_only_what_is_missing() {
		let (mut memory, mut cpu) = (Some(1024), None);
		BOTH.fill(&mut memory, &mut cpu);
		assert_eq!((memory, cpu), (Some(1024), Some(0.5)));
		let (mut memory, mut cpu) = (None, None);
		Required::NONE.fill(&mut memory, &mut cpu);
		assert_eq!((memory, cpu), (None, None));
	}

	#[test]
	fn keep_refuses_a_removed_limit_and_fills_one_that_never_was() {
		let (mut memory, mut cpu) = (Some(256), None);
		let refused = BOTH.keep("application", (Some(256), Some(1.0)), &mut memory, &mut cpu);
		assert!(matches!(
			refused,
			Err(ServerError::Validation(m))
				if m == "This team has a CPU or memory limit, so set a CPU limit on the application."
		));
		let (mut memory, mut cpu) = (None, None);
		BOTH.keep("database", (None, None), &mut memory, &mut cpu)
			.unwrap();
		assert_eq!((memory, cpu), (Some(512), Some(0.5)));
	}
}
