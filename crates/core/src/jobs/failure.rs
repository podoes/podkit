//! Why a job did not succeed, and the helpers the job modules make that from.

/// Why a job did not succeed.
#[derive(Debug, Clone)]
pub enum JobFailure {
	Cancelled,
	Failed(String),
}

impl JobFailure {
	/// What to record: the failure's own words, or `cancelled` for a job the user cancelled.
	#[must_use]
	pub fn message<'a>(&'a self, cancelled: &'a str) -> &'a str {
		match self {
			Self::Cancelled => cancelled,
			Self::Failed(message) => message,
		}
	}
}

pub(crate) fn failed(message: impl Into<String>) -> JobFailure {
	JobFailure::Failed(message.into())
}

/// Defines the `db_failure` of a job module: logs the error under `what` and hides it from the
/// owner. A macro so that the log line keeps the module as its target.
macro_rules! define_db_failure {
	($vis:vis $name:ident, $what:literal) => {
		$vis fn $name(e: &sqlx::Error) -> $crate::jobs::JobFailure {
			tracing::error!("{}: {e}", $what);
			$crate::jobs::failed("database error")
		}
	};
}

/// Defines the `agent_failure` of a job module: keeps the agent's own client-facing messages
/// and hides the rest. A macro for the same reason as `define_db_failure`.
macro_rules! define_agent_failure {
	() => {
		fn agent_failure(e: impl Into<$crate::error::ServerError>) -> $crate::jobs::JobFailure {
			match e.into() {
				$crate::error::ServerError::Conflict(m)
				| $crate::error::ServerError::Validation(m) => $crate::jobs::failed(m),
				e => {
					tracing::warn!("agent request failed: {e}");
					$crate::jobs::failed("server agent unavailable")
				}
			}
		}
	};
}

pub(crate) use {define_agent_failure, define_db_failure};
