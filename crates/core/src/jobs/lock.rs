//! What a job holds while it runs: jobs with the same key never run at the same time.

use std::fmt;

use crate::ids::{
	ApplicationId, CloneId, CronRunId, CronTaskId, DatabaseId, ModelFileId, ModelId, PreviewId,
	ServerId, StackId, VolumeId,
};

/// The key of a job's lock, stored as text in `jobs.lock_key`. The claim in [`super::worker`]
/// matches the text of [`LockKey::App`] and [`LockKey::Volume`] in SQL, and database sweeps
/// match [`LockKey::Database`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockKey {
	App(ApplicationId),
	Database(DatabaseId),
	/// Also held by the jobs of the bucket that owns the volume.
	Volume(VolumeId),
	Stack(StackId),
	/// Scans of one server, one at a time.
	Scan(ServerId),
	Server(ServerId),
	Model(ModelId),
	ModelFile(ModelFileId),
	Tailscale(ApplicationId),
	Preview(PreviewId),
	EnvironmentClone(CloneId),
	Move(ApplicationId),
	Drain(ServerId),
	/// Restore drills of one database, which never wait for the database's own jobs.
	Drill(DatabaseId),
	/// The runs of a task that wait for each other.
	CronTask(CronTaskId),
	/// A run of a task that allows overlapping runs.
	CronRun(CronRunId),
	BundleRestart {
		restart: i64,
		server: ServerId,
	},
	/// One for all of them, so two backups never write at once.
	ControlPlaneBackup,
}

impl fmt::Display for LockKey {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::App(id) => write!(f, "app:{id}"),
			Self::Database(id) => write!(f, "db:{id}"),
			Self::Volume(id) => write!(f, "volume:{id}"),
			Self::Stack(id) => write!(f, "stack:{id}"),
			Self::Scan(id) => write!(f, "scan:{id}"),
			Self::Server(id) => write!(f, "server:{id}"),
			Self::Model(id) => write!(f, "model:{id}"),
			Self::ModelFile(id) => write!(f, "model-file:{id}"),
			Self::Tailscale(id) => write!(f, "tailscale:{id}"),
			Self::Preview(id) => write!(f, "preview:{id}"),
			Self::EnvironmentClone(id) => write!(f, "env-clone:{id}"),
			Self::Move(id) => write!(f, "move:{id}"),
			Self::Drain(id) => write!(f, "drain:{id}"),
			Self::Drill(id) => write!(f, "drill:{id}"),
			Self::CronTask(id) => write!(f, "cron:{id}"),
			Self::CronRun(id) => write!(f, "cron-run:{id}"),
			Self::BundleRestart { restart, server } => write!(f, "bundle:{restart}:{server}"),
			Self::ControlPlaneBackup => f.write_str("control-plane"),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn every_key_has_its_stored_text() {
		for (key, text) in [
			(LockKey::App(ApplicationId(7)), "app:7"),
			(LockKey::Database(DatabaseId(7)), "db:7"),
			(LockKey::Volume(VolumeId(7)), "volume:7"),
			(LockKey::Stack(StackId(7)), "stack:7"),
			(LockKey::Scan(ServerId(7)), "scan:7"),
			(LockKey::Server(ServerId(7)), "server:7"),
			(LockKey::Model(ModelId(7)), "model:7"),
			(LockKey::ModelFile(ModelFileId(7)), "model-file:7"),
			(LockKey::Tailscale(ApplicationId(7)), "tailscale:7"),
			(LockKey::Preview(PreviewId(7)), "preview:7"),
			(LockKey::EnvironmentClone(CloneId(7)), "env-clone:7"),
			(LockKey::Move(ApplicationId(7)), "move:7"),
			(LockKey::Drain(ServerId(7)), "drain:7"),
			(LockKey::Drill(DatabaseId(7)), "drill:7"),
			(LockKey::CronTask(CronTaskId(7)), "cron:7"),
			(LockKey::CronRun(CronRunId(7)), "cron-run:7"),
			(
				LockKey::BundleRestart {
					restart: 7,
					server: ServerId(8),
				},
				"bundle:7:8",
			),
			(LockKey::ControlPlaneBackup, "control-plane"),
		] {
			assert_eq!(key.to_string(), text);
		}
	}
}
