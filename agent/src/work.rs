//! The build workspaces under `<data_dir>/work`. A build takes one (`deploy-*`) and removes it
//! when it ends; an agent that is killed in the middle (out of memory, a restart, a power cut)
//! leaves it, with up to a context's worth of files in it.

use std::path::Path;
use std::time::{Duration, SystemTime};

/// Prefix of the directory a build works in.
pub const PREFIX: &str = "deploy-";
/// A workspace untouched this long belongs to a build that no longer runs: longer than any
/// build the control plane lets run (its job deadline is 60 minutes).
pub const MAX_AGE: Duration = Duration::from_hours(2);

/// Removes the `deploy-*` workspaces in `root` that were last changed more than `older_than`
/// ago. At start nothing runs yet, so every one of them is stale: pass [`Duration::ZERO`].
/// Anything else in `root` is left alone, and a workspace that cannot be removed is logged.
pub async fn sweep(root: &Path, older_than: Duration) {
	let root = root.to_owned();
	let removed = tokio::task::spawn_blocking(move || sweep_blocking(&root, older_than)).await;
	if let Err(e) = removed {
		tracing::warn!(error = %e, "sweeping the build workspaces failed");
	}
}

fn sweep_blocking(root: &Path, older_than: Duration) {
	let Ok(entries) = std::fs::read_dir(root) else {
		return;
	};
	let Some(cutoff) = SystemTime::now().checked_sub(older_than) else {
		return;
	};
	for entry in entries.flatten() {
		if !entry.file_name().to_string_lossy().starts_with(PREFIX) {
			continue;
		}
		let stale = entry
			.metadata()
			.and_then(|m| m.modified())
			.is_ok_and(|modified| modified <= cutoff);
		if !stale {
			continue;
		}
		let path = entry.path();
		// A symlink named like a workspace is removed as the link, never followed.
		let removed = match entry.file_type() {
			Ok(kind) if kind.is_dir() => std::fs::remove_dir_all(&path),
			_ => std::fs::remove_file(&path),
		};
		match removed {
			Ok(()) => tracing::info!(path = %path.display(), "removed a stale build workspace"),
			Err(e) => {
				tracing::warn!(path = %path.display(), error = %e, "removing a stale build workspace failed");
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use std::fs::{File, FileTimes};

	use super::*;

	fn workspace(root: &Path, name: &str, age: Duration) {
		let dir = root.join(name);
		std::fs::create_dir_all(dir.join("src/deep")).unwrap();
		std::fs::write(dir.join("src/deep/context.tar"), b"x").unwrap();
		let old = SystemTime::now() - age;
		File::open(&dir)
			.unwrap()
			.set_times(FileTimes::new().set_modified(old))
			.unwrap();
	}

	fn names(root: &Path) -> Vec<String> {
		let mut names: Vec<String> = std::fs::read_dir(root)
			.unwrap()
			.map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
			.collect();
		names.sort();
		names
	}

	#[tokio::test]
	async fn a_sweep_removes_only_old_build_workspaces() {
		let root = tempfile::tempdir().unwrap();
		workspace(root.path(), "deploy-old", Duration::from_hours(3));
		workspace(root.path(), "deploy-running", Duration::from_secs(60));
		workspace(root.path(), "keep-me", Duration::from_hours(9));
		std::fs::write(root.path().join("deploy-file"), b"x").unwrap();
		File::open(root.path().join("deploy-file"))
			.unwrap()
			.set_times(
				FileTimes::new().set_modified(SystemTime::now() - Duration::from_hours(9)),
			)
			.unwrap();

		sweep(root.path(), MAX_AGE).await;
		assert_eq!(names(root.path()), ["deploy-running", "keep-me"]);

		sweep(root.path(), Duration::ZERO).await;
		assert_eq!(names(root.path()), ["keep-me"]);
	}
}
