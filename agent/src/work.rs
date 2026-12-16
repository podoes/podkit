//! The build workspaces under `<data_dir>/work`. A build takes one (`deploy-*`) and removes it
//! when it ends; an agent that is killed in the middle (out of memory, a restart, a power cut)
//! leaves it, with up to a context's worth of files in it.
//!
//! Which workspace is a leftover is not told by its age: a directory's own modification time
//! does not move while files inside it change, and how long a build may run is the control
//! plane's setting. This process knows exactly which workspaces it handed out and has not
//! dropped, so every other `deploy-*` is a leftover, whatever its age.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

/// Prefix of the directory a build works in.
pub const PREFIX: &str = "deploy-";

/// The workspaces of the builds running in this process.
static ACTIVE: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);

fn active() -> std::sync::MutexGuard<'static, Option<HashSet<PathBuf>>> {
	ACTIVE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A build's directory: removed, and no longer protected from the sweep, when dropped.
#[derive(Debug)]
pub struct Workspace {
	dir: tempfile::TempDir,
}

impl Workspace {
	/// The directory.
	#[must_use]
	pub fn path(&self) -> &Path {
		self.dir.path()
	}
}

impl Drop for Workspace {
	fn drop(&mut self) {
		if let Some(set) = active().as_mut() {
			set.remove(self.dir.path());
		}
	}
}

/// Removes the leftovers in `root`, then makes a workspace there. Sweeping and registering
/// happen under one lock, so the sweep never sees a workspace that is not registered yet.
///
/// # Errors
/// The directory cannot be made.
pub async fn create(root: &Path) -> io::Result<Workspace> {
	// Absolute, so the owned set and the listing of the directory name a path the same way
	// whatever the agent's `--data-dir` looks like.
	let root = std::path::absolute(root)?;
	tokio::task::spawn_blocking(move || {
		let mut guard = active();
		let set = guard.get_or_insert_with(HashSet::new);
		sweep_locked(&root, set);
		let dir = tempfile::Builder::new().prefix(PREFIX).tempdir_in(&root)?;
		set.insert(dir.path().to_owned());
		Ok(Workspace { dir })
	})
	.await
	.map_err(io::Error::other)?
}

/// Removes every `deploy-*` in `root` that no running build owns. At agent start none does.
pub async fn sweep(root: &Path) {
	let Ok(root) = std::path::absolute(root) else {
		return;
	};
	let done = tokio::task::spawn_blocking(move || {
		let mut guard = active();
		sweep_locked(&root, guard.get_or_insert_with(HashSet::new));
	})
	.await;
	if let Err(e) = done {
		tracing::warn!(error = %e, "sweeping the build workspaces failed");
	}
}

fn sweep_locked(root: &Path, owned: &HashSet<PathBuf>) {
	let Ok(entries) = std::fs::read_dir(root) else {
		return;
	};
	for entry in entries.flatten() {
		let path = entry.path();
		if !entry.file_name().to_string_lossy().starts_with(PREFIX) || owned.contains(&path) {
			continue;
		}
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
	use std::time::{Duration, SystemTime};

	use super::*;

	fn leftover(root: &Path, name: &str, age: Duration) {
		let dir = root.join(name);
		std::fs::create_dir_all(dir.join("src/deep")).unwrap();
		std::fs::write(dir.join("src/deep/context.tar"), b"x").unwrap();
		File::open(&dir)
			.unwrap()
			.set_times(FileTimes::new().set_modified(SystemTime::now() - age))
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
	async fn a_sweep_removes_every_leftover_workspace_and_nothing_else() {
		let root = tempfile::tempdir().unwrap();
		leftover(root.path(), "deploy-old", Duration::from_hours(3));
		leftover(root.path(), "deploy-new", Duration::from_secs(1));
		leftover(root.path(), "keep-me", Duration::from_hours(9));
		std::fs::write(root.path().join("deploy-file"), b"x").unwrap();

		sweep(root.path()).await;
		assert_eq!(names(root.path()), ["keep-me"]);
	}

	#[tokio::test]
	async fn a_relative_data_dir_does_not_make_a_second_build_remove_the_first() {
		let dir = tempfile::tempdir_in(".").unwrap();
		let relative = dir
			.path()
			.strip_prefix(std::env::current_dir().unwrap())
			.unwrap()
			.to_owned();
		assert!(relative.is_relative());
		let root = &relative;
		let first = create(root).await.unwrap();
		std::fs::write(first.path().join("context.tar"), b"first").unwrap();
		let second = create(root).await.unwrap();
		assert_eq!(
			std::fs::read(first.path().join("context.tar")).unwrap(),
			b"first",
			"the second workspace removed the first one's live directory"
		);
		sweep(root).await;
		assert!(first.path().exists() && second.path().exists());
	}

	#[tokio::test]
	async fn a_running_builds_workspace_survives_any_sweep_however_old_it_looks() {
		let root = tempfile::tempdir().unwrap();
		leftover(root.path(), "deploy-orphan", Duration::from_secs(1));
		let running = create(root.path()).await.unwrap();
		// The directory's own time says three hours ago while a file inside is being written.
		std::fs::write(running.path().join("context.tar"), b"fresh").unwrap();
		File::open(running.path())
			.unwrap()
			.set_times(FileTimes::new().set_modified(SystemTime::now() - Duration::from_hours(3)))
			.unwrap();
		let ours = running
			.path()
			.file_name()
			.unwrap()
			.to_string_lossy()
			.into_owned();
		// Creating the workspace already swept the orphan.
		assert_eq!(names(root.path()), std::slice::from_ref(&ours));

		leftover(root.path(), "deploy-orphan-2", Duration::from_hours(5));
		sweep(root.path()).await;
		assert_eq!(names(root.path()), [ours]);
		assert_eq!(
			std::fs::read(running.path().join("context.tar")).unwrap(),
			b"fresh"
		);

		let path = running.path().to_owned();
		drop(running);
		assert!(!path.exists(), "dropping the workspace removes it");
		leftover(root.path(), "deploy-after", Duration::from_secs(1));
		sweep(root.path()).await;
		assert!(names(root.path()).is_empty());
	}
}
