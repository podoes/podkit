//! Why a request to an agent failed.

/// Why a request to an agent failed. Callers print these into job logs and status messages.
#[derive(Debug, thiserror::Error)]
pub enum FleetError {
	/// The agent cannot be reached or answers badly; the cause is logged.
	#[error("server agent unavailable")]
	Unavailable,
	/// The agent's own reason for a failure.
	#[error("{0}")]
	Failed(String),
	/// What was asked does not fit the state the server is in.
	#[error("{0}")]
	Conflict(String),
	/// The agent refuses the request as written.
	#[error("{0}")]
	Invalid(String),
	/// The request or its result is over a size limit.
	#[error("{0}")]
	TooLarge(String),
	/// The agent is too old to apply limits the request requires.
	#[error("{0}")]
	Unenforced(String),
	/// A fault of this program; the cause is logged.
	#[error("internal error")]
	Internal,
}
