//! The database data view: one statement run inside a Postgres or `MySQL` container.

use serde::{Deserialize, Serialize};

use crate::Engine;

/// A [`Health::features`](crate::Health::features) entry: the agent answers
/// `POST /v1/containers/{id}/data`.
pub const FEATURE_DATA_VIEW: &str = "database-data-view";

/// The login that runs every read, in both engines.
pub const DATA_ROLE: &str = "podkit_ro";

/// Rows one answer holds at most.
pub const DATA_MAX_ROWS: usize = 1000;
/// Bytes of names and values one answer holds at most.
pub const DATA_MAX_BYTES: usize = 5 * 1024 * 1024;
/// Characters of one value before it is cut.
pub const DATA_MAX_CELL_CHARS: usize = 10_000;
/// The longest a statement may be allowed to run.
pub const DATA_MAX_TIMEOUT_S: u32 = 60;

/// `POST /v1/containers/{id}/data` body.
#[derive(Clone, Serialize, Deserialize)]
pub struct DataRequest {
	/// The container's engine: Postgres or `MySQL`.
	pub engine: Engine,
	/// A read is one statement, run as [`DATA_ROLE`]; its text never reaches the database
	/// client. A write is a script the control plane composed, run as the database's own user,
	/// which prints `pk:n <rows matched>`.
	pub sql: String,
	/// Run `sql` as the database's own user.
	pub write: bool,
	/// Seconds the statement may run, at most [`DATA_MAX_TIMEOUT_S`].
	pub timeout_s: u32,
}

impl std::fmt::Debug for DataRequest {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		// The statement holds row data.
		f.debug_struct("DataRequest")
			.field("engine", &self.engine)
			.field("write", &self.write)
			.field("timeout_s", &self.timeout_s)
			.finish_non_exhaustive()
	}
}

/// One value as the database prints it; binary values are hexadecimal.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct DataCell {
	/// `None` is SQL `NULL`.
	pub value: Option<String>,
	/// The value is longer than [`DATA_MAX_CELL_CHARS`] and only its start is here.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub cut: bool,
}

/// The answer to [`DataRequest`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct DataResult {
	/// Empty when there is no row.
	pub columns: Vec<String>,
	/// One cell per column.
	pub rows: Vec<Vec<DataCell>>,
	/// There was more than [`DATA_MAX_ROWS`] or [`DATA_MAX_BYTES`].
	pub truncated: bool,
	/// Rows a write matched.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub matched: Option<u64>,
}
