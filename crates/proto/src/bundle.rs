//! Project bundles: the files of an export or an import staged on an agent's disk. The
//! dumps themselves are the ones backups take; these calls move them over the agent
//! connection instead of through a bucket.

use serde::{Deserialize, Serialize};

use crate::Engine;

/// The agent serves `/v1/bundle/*`.
pub const FEATURE_BUNDLE: &str = "project-bundle";

/// A file in the agent's backup directory.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StagedFile {
	/// Where it is on the server.
	pub path: String,
	/// Bytes of the file.
	pub size: u64,
	/// Hex SHA-256 of the file.
	pub sha256: String,
	/// Bytes the gzip inside it inflates to.
	pub raw_bytes: u64,
}

/// `POST /v1/bundle/measure` and `DELETE /v1/bundle/file` name a file this way.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StagedPath {
	/// A [`StagedFile::path`].
	pub path: String,
}

/// `POST /v1/bundle/restore-volume`: empties the volume and extracts the staged archive
/// into it. Streams [`crate::Event::Log`], then `Done` or `Failed`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestoreStagedVolume {
	/// Podman volume to fill; created when missing.
	pub volume: String,
	/// The staged archive.
	pub path: String,
}

/// `POST /v1/bundle/restore-database`: feeds the staged dump to the engine's restore
/// command in `container`. Streams as [`RestoreStagedVolume`] does.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestoreStagedDatabase {
	/// The database's container on this server.
	pub container: String,
	/// Its engine.
	pub engine: Engine,
	/// The staged dump.
	pub path: String,
}
