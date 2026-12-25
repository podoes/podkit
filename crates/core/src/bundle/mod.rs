//! Project bundles: a project's `podkit.toml`, its secret values and the data of its
//! volumes and databases as one sealed, streamed archive, to move it to another podkit.
//!
//! - [`format`] is the archive.
//! - [`data`] finds where each piece of data lives and keeps the files staged on agents.
//! - [`export`] captures and writes one; [`import`] plans and applies one.
//!
//! The control plane never holds a data file: dumps and archives stay on the server they
//! were taken on until the download reaches them, and an upload is staged on the server it
//! is restored on.

pub mod data;
pub mod export;
pub mod format;
pub mod import;
mod lease;
pub(crate) mod restart;
mod routes;

pub use routes::{MIN_PASSPHRASE, download, export_router, import_router, seal_of};

#[cfg(test)]
mod tests;
