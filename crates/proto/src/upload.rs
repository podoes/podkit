//! `podkit up`: a source archive the control plane stages on the building server with the
//! bundle routes (`/v1/bundle/file`), which the agent unpacks and builds.

/// The agent builds [`crate::Source::Upload`] and a [`crate::BuildRequest::upload`]. An older
/// agent would fail on the unknown variant, so the control plane checks this first.
pub const FEATURE_UPLOAD: &str = "upload-build";

/// Most bytes the files of an archive may unpack to; the size of the build context limit.
pub const MAX_UNPACKED_BYTES: u64 = 1 << 30;

/// Most entries (files, directories, links) an archive may hold.
pub const MAX_ENTRIES: u64 = 100_000;

/// Most bytes the tar inside the gzip may be: the files, and each entry's headers, padding
/// and long name.
pub const MAX_TAR_BYTES: u64 = MAX_UNPACKED_BYTES + MAX_ENTRIES * 2048;
