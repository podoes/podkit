//! Sourced mounts: a folder under a root an administrator registered, or a tmpfs.
//!
//! Podman resolves a bind source again at every start, long after it was checked. A path
//! stays what was checked only while no container can change one of its components, so the
//! folders podman containers mount are kept from nesting: a folder is never mounted inside one
//! that another container can write to. Every component on the way is then out of reach of
//! all of them, and what a container can change is inside its own folder.

use std::os::fd::OwnedFd;
use std::path::{Component, Path, PathBuf};

use proto::{VolumeMount, VolumeSource};
use rustix::fs::{CWD, Mode, OFlags, mkdirat, openat};
use rustix::io::Errno;

use crate::podman::{ContainerSpec, Podman, summary_name};
use crate::runtimes::ClassSpec;

/// Held from the check of a sourced mount until its container exists.
static CREATING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A directory a container mounts.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Folder {
	path: PathBuf,
	writable: bool,
}

/// Refuses a source the agent cannot mount safely, before anything touches the disk.
///
/// # Errors
/// What is wrong with it.
pub fn validate(volume: &VolumeMount) -> Result<(), String> {
	match &volume.source {
		VolumeSource::Tmpfs { size_mb: 0 } => Err("a tmpfs needs a size".to_owned()),
		VolumeSource::Named | VolumeSource::Tmpfs { .. } => Ok(()),
		VolumeSource::HostPath { root, subpath, .. } => {
			if !valid_root(root) {
				return Err("the root of a volume source is not an absolute folder".to_owned());
			}
			let plain = subpath.is_empty()
				|| subpath
					.split('/')
					.all(|part| !matches!(part, "" | "." | ".."));
			if !plain || !printable(subpath) {
				return Err(format!("invalid subpath {subpath:?}"));
			}
			Ok(())
		}
	}
}

fn printable(path: &str) -> bool {
	!path.chars().any(|c| c == ':' || c.is_control())
}

fn valid_root(root: &str) -> bool {
	let path = Path::new(root);
	printable(root)
		&& path.is_absolute()
		&& path != Path::new("/")
		&& path
			.components()
			.all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
}

const DIRECTORY: OFlags = OFlags::PATH
	.union(OFlags::DIRECTORY)
	.union(OFlags::NOFOLLOW)
	.union(OFlags::CLOEXEC);

/// Opens `name` in `dir` if it is a directory and not a symlink to one.
fn step(dir: &OwnedFd, name: &std::ffi::OsStr) -> Result<OwnedFd, Errno> {
	openat(dir, name, DIRECTORY, Mode::empty())
}

/// `root/subpath`, reached from `/` without following a symlink, so it is exactly the folder
/// Podman is given. Missing folders below the root are made when `create`, as the agent's user.
/// Messages name the subpath only: the root is the administrator's.
fn resolve(root: &str, subpath: &str, create: bool) -> Result<PathBuf, String> {
	let gone = |e: Errno| match e {
		Errno::NOENT => "does not exist".to_owned(),
		Errno::NOTDIR | Errno::LOOP => {
			"is not a folder, or is reached through a symlink".to_owned()
		}
		e => e.to_string(),
	};
	let mut dir = openat(CWD, "/", DIRECTORY, Mode::empty()).map_err(|e| e.to_string())?;
	for part in Path::new(root).components().skip(1) {
		dir = step(&dir, part.as_os_str())
			.map_err(|e| format!("the root of the volume source {}", gone(e)))?;
	}
	for part in Path::new(subpath).components() {
		let name = part.as_os_str();
		let mut next = step(&dir, name);
		if create && matches!(next, Err(Errno::NOENT)) {
			match mkdirat(&dir, name, Mode::from_raw_mode(0o755)) {
				Ok(()) | Err(Errno::EXIST) => next = step(&dir, name),
				Err(e) => return Err(format!("cannot create the folder {subpath}: {e}")),
			}
		}
		dir = next.map_err(|e| format!("the folder {subpath} {}", gone(e)))?;
	}
	Ok(Path::new(root).join(subpath))
}

/// Whether the agent's user can list `root`, with no symlink on the way.
///
/// # Errors
/// It cannot.
pub fn probe(root: &str) -> Result<(), String> {
	if !valid_root(root) {
		return Err("the root must be an absolute folder other than /".to_owned());
	}
	let path = resolve(root, "", false)?;
	std::fs::read_dir(path)
		.map(drop)
		.map_err(|e| format!("the agent's user cannot read the root: {e}"))
}

/// The sourced folders of `volumes`, checked and, where writable, created.
fn folders(volumes: &[VolumeMount]) -> Result<Vec<(Folder, String)>, String> {
	volumes
		.iter()
		.filter_map(|v| match &v.source {
			VolumeSource::HostPath { root, subpath, .. } => {
				Some(resolve(root, subpath, !v.read_only).map(|path| {
					let folder = Folder {
						path,
						writable: !v.read_only,
					};
					(folder, subpath.clone())
				}))
			}
			_ => None,
		})
		.collect()
}

/// Refuses a new folder inside one that can be written to, and a writable one around another.
fn nesting(new: &[(Folder, String)], existing: &[Folder]) -> Result<(), String> {
	let inside = |outer: &Folder, inner: &Folder| {
		outer.writable && inner.path != outer.path && inner.path.starts_with(&outer.path)
	};
	for (folder, subpath) in new {
		let mut others = existing.iter().chain(new.iter().map(|(f, _)| f));
		if others.any(|o| inside(o, folder) || inside(folder, o)) {
			let name = if subpath.is_empty() {
				"the source's root"
			} else {
				subpath
			};
			return Err(format!(
				"{name} overlaps a folder another container mounts: one of the two could redirect the other. Use folders beside each other, and redeploy applications whose mounts were removed"
			));
		}
	}
	Ok(())
}

/// What every container on the host mounts, but those `skip` names.
async fn mounted(podman: &Podman, skip: &[String]) -> Result<Vec<Folder>, String> {
	let containers = podman
		.list("")
		.await
		.map_err(|e| format!("listing containers failed: {e}"))?;
	Ok(containers
		.iter()
		.filter(|c| !summary_name(c).is_some_and(|n| skip.iter().any(|s| s == n)))
		.flat_map(|c| c.mounts.iter().flatten())
		.filter_map(|m| {
			Some(Folder {
				path: PathBuf::from(m.source.as_deref().filter(|s| !s.is_empty())?),
				writable: m.rw.unwrap_or(true),
			})
		})
		.collect())
}

/// Checks the sourced mounts before a deploy retires anything; `replaced` are the containers
/// that will be gone.
///
/// # Errors
/// A folder cannot be mounted safely.
pub async fn preflight(
	podman: &Podman,
	volumes: &[VolumeMount],
	replaced: &[String],
) -> Result<(), String> {
	let new = folders(volumes)?;
	if new.is_empty() {
		return Ok(());
	}
	nesting(&new, &mounted(podman, replaced).await?)
}

/// Creates the container of `spec`, its sourced mounts checked against every other container.
///
/// # Errors
/// A folder cannot be mounted safely, or Podman refuses the container.
pub async fn create(
	podman: &Podman,
	spec: ContainerSpec,
	volumes: &[VolumeMount],
) -> Result<String, String> {
	let _creating = CREATING.lock().await;
	let new = folders(volumes)?;
	if !new.is_empty() {
		nesting(&new, &mounted(podman, &[]).await?)?;
	}
	podman
		.create_container(spec)
		.await
		.map_err(|e| format!("container create failed: {e}"))
}

/// [`create`], for a container with a runtime class.
///
/// # Errors
/// As [`create`].
pub async fn create_in_class(
	podman: &Podman,
	spec: ClassSpec,
	volumes: &[VolumeMount],
) -> Result<String, String> {
	let _creating = CREATING.lock().await;
	let new = folders(volumes)?;
	if !new.is_empty() {
		nesting(&new, &mounted(podman, &[]).await?)?;
	}
	podman
		.create_in_class(spec)
		.await
		.map_err(|e| format!("container create failed: {e}"))
}

/// The `source:destination` bind of a volume; `None` for a tmpfs.
#[must_use]
pub fn bind(volume: &VolumeMount) -> Option<String> {
	let (from, relabel) = match &volume.source {
		VolumeSource::Named => (volume.name.clone(), false),
		VolumeSource::HostPath {
			root,
			subpath,
			relabel,
		} => {
			// Joining an empty subpath would leave a trailing slash.
			let folder = if subpath.is_empty() {
				PathBuf::from(root)
			} else {
				Path::new(root).join(subpath)
			};
			(folder.to_string_lossy().into_owned(), *relabel)
		}
		VolumeSource::Tmpfs { .. } => return None,
	};
	let mode = match (volume.read_only, relabel) {
		(false, false) => "",
		(true, false) => ":ro",
		(false, true) => ":z",
		(true, true) => ":ro,z",
	};
	Some(format!("{from}:{}{mode}", volume.path))
}

/// The path and size in `MiB` of a tmpfs volume.
#[must_use]
pub fn tmpfs(volume: &VolumeMount) -> Option<(String, u32)> {
	match volume.source {
		VolumeSource::Tmpfs { size_mb } => Some((volume.path.clone(), size_mb)),
		_ => None,
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn host(root: &Path, subpath: &str, read_only: bool) -> VolumeMount {
		VolumeMount {
			name: "source:1".to_owned(),
			path: "/data".to_owned(),
			read_only,
			source: VolumeSource::HostPath {
				root: root.to_str().unwrap().to_owned(),
				subpath: subpath.to_owned(),
				relabel: false,
			},
		}
	}

	/// A root with no symlink on the way, as `resolve` demands.
	fn root() -> (tempfile::TempDir, PathBuf) {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().canonicalize().unwrap();
		(dir, path)
	}

	#[test]
	fn a_symlink_inside_the_root_is_never_followed() {
		let (_dir, root) = root();
		std::os::unix::fs::symlink("/etc", root.join("out")).unwrap();
		std::fs::create_dir(root.join("team-1")).unwrap();
		std::os::unix::fs::symlink("/etc", root.join("team-1/deep")).unwrap();
		for subpath in ["out", "out/ssl", "team-1/deep", "team-1/deep/new"] {
			let refused = folders(&[host(&root, subpath, false)]).unwrap_err();
			assert!(refused.contains("symlink"), "{subpath}: {refused}");
		}
		assert!(!Path::new("/etc/new").exists());
		assert!(probe(root.join("out").to_str().unwrap()).is_err());
	}

	#[test]
	fn a_path_that_leaves_the_root_is_refused() {
		let (_dir, root) = root();
		for subpath in ["..", "../x", "a/../..", "/etc", "a//b", "./a", "a:b"] {
			assert!(validate(&host(&root, subpath, false)).is_err(), "{subpath}");
		}
		for bad in ["relative", "/", "/srv/../etc"] {
			assert!(validate(&host(Path::new(bad), "", false)).is_err(), "{bad}");
		}
	}

	#[test]
	fn missing_folders_are_made_for_writers_only() {
		let (_dir, root) = root();
		assert!(folders(&[host(&root, "team-1/web", true)]).is_err());
		assert!(!root.join("team-1").exists());
		let made = folders(&[host(&root, "team-1/web", false)]).unwrap();
		assert_eq!(made[0].0.path, root.join("team-1/web"));
		assert!(root.join("team-1/web").is_dir());
	}

	#[test]
	fn no_folder_is_mounted_inside_one_that_can_be_written() {
		let at = |path: &str, writable| Folder {
			path: PathBuf::from(path),
			writable,
		};
		let new = |path: &str, writable| vec![(at(path, writable), "s".to_owned())];
		// Below a writable folder, which could swap a symlink in; and around one.
		assert!(nesting(&new("/srv/a/b", true), &[at("/srv/a", true)]).is_err());
		assert!(nesting(&new("/srv/a/b", false), &[at("/srv/a", true)]).is_err());
		assert!(nesting(&new("/srv/a", true), &[at("/srv/a/b", false)]).is_err());
		// The same folder, a neighbour, and anything below a read-only one are safe.
		assert!(nesting(&new("/srv/a", true), &[at("/srv/a", true)]).is_ok());
		assert!(nesting(&new("/srv/ab", true), &[at("/srv/a", true)]).is_ok());
		assert!(nesting(&new("/srv/a/b", true), &[at("/srv/a", false)]).is_ok());
		// Two mounts of one container count too.
		let both = [new("/srv/a", true), new("/srv/a/b", true)].concat();
		assert!(nesting(&both, &[]).is_err());
	}

	#[test]
	fn a_bind_carries_the_mode_and_relabel_that_were_chosen() {
		let mut volume = host(Path::new("/srv/media"), "", true);
		assert_eq!(bind(&volume).unwrap(), "/srv/media:/data:ro");
		volume.read_only = false;
		assert_eq!(bind(&volume).unwrap(), "/srv/media:/data");
		if let VolumeSource::HostPath {
			relabel, subpath, ..
		} = &mut volume.source
		{
			*relabel = true;
			"a/b".clone_into(subpath);
		}
		assert_eq!(bind(&volume).unwrap(), "/srv/media/a/b:/data:z");
	}
}
