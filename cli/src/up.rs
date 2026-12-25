//! `podkit up`: packs a directory as git and docker would read it, sends it, and creates the
//! application the first time.

use std::fs::File;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use globset::{GlobBuilder, GlobMatcher};
use ignore::WalkBuilder;
use serde_json::{Value, json};

use crate::api::{Fail, Result};
use crate::args::{Place, Wait};
use crate::commands::{AppRef, Ctx, id_of, names, pick, started, text};

/// What `podkit up` was asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Up {
	/// The application's slug or id; the directory's name when not given.
	pub app: Option<String>,
	/// `--dir`; the current directory when not given.
	pub dir: Option<String>,
	/// `--server`, for a new application.
	pub server: Option<String>,
	/// `--port`, for a new application.
	pub port: Option<u16>,
	/// `--build`, for a new application.
	pub build: Option<String>,
	/// Send `.env` files too.
	pub include_env: bool,
	/// Send `.git` too.
	pub include_git: bool,
}

/// The port a new application listens on unless `--port` says otherwise.
const DEFAULT_PORT: u16 = 3000;

/// One line of `.dockerignore`.
struct Rule {
	keep: bool,
	matcher: GlobMatcher,
}

/// The rules of `.containerignore` or `.dockerignore`, read as docker does: patterns are
/// relative to the directory, the last one that matches a path or a parent of it wins.
struct DockerIgnore(Vec<Rule>);

impl DockerIgnore {
	fn read(dir: &Path) -> Result<Self> {
		let Some(text) = [".containerignore", ".dockerignore"]
			.iter()
			.find_map(|name| std::fs::read_to_string(dir.join(name)).ok())
		else {
			return Ok(Self(Vec::new()));
		};
		Self::parse(&text)
	}

	fn parse(text: &str) -> Result<Self> {
		let mut rules = Vec::new();
		for line in text.lines().map(str::trim) {
			if line.is_empty() || line.starts_with('#') {
				continue;
			}
			let (keep, pattern) = match line.strip_prefix('!') {
				Some(rest) => (true, rest.trim()),
				None => (false, line),
			};
			let pattern = pattern.trim_start_matches("./").trim_matches('/');
			if pattern.is_empty() || pattern == "." {
				continue;
			}
			let matcher = GlobBuilder::new(pattern)
				.literal_separator(true)
				.backslash_escape(true)
				.build()
				.map_err(|e| Fail::usage(format!("bad .dockerignore pattern {line}: {e}")))?
				.compile_matcher();
			rules.push(Rule { keep, matcher });
		}
		Ok(Self(rules))
	}

	fn excludes(&self, path: &Path) -> bool {
		let mut out = false;
		for rule in &self.0 {
			if path
				.ancestors()
				.take_while(|p| !p.as_os_str().is_empty())
				.any(|p| rule.matcher.is_match(p))
			{
				out = !rule.keep;
			}
		}
		out
	}
}

fn is_env_file(name: &str) -> bool {
	name == ".env"
		|| name.starts_with(".env.")
		|| Path::new(name)
			.extension()
			.is_some_and(|e| e.eq_ignore_ascii_case("env"))
}

/// The files and links of `dir` to send, relative to it, sorted; and the `.env` files left out.
///
/// # Errors
/// The directory cannot be read, or `.dockerignore` has a bad pattern.
pub fn select(
	dir: &Path,
	include_env: bool,
	include_git: bool,
) -> Result<(Vec<PathBuf>, Vec<PathBuf>)> {
	let dockerignore = DockerIgnore::read(dir)?;
	let absolute = std::path::absolute(dir).map_err(|e| Fail::new(e.to_string()))?;
	// Inside a repository git also reads the parents' rules; outside, nobody else's apply.
	let in_repo = absolute.ancestors().any(|a| a.join(".git").exists());
	let walk = WalkBuilder::new(dir)
		.standard_filters(false)
		.git_ignore(true)
		.git_exclude(in_repo)
		.git_global(in_repo)
		.parents(in_repo)
		.require_git(false)
		.follow_links(false)
		.filter_entry(move |e| include_git || e.file_name() != ".git")
		.build();
	let (mut send, mut env) = (Vec::new(), Vec::new());
	for entry in walk {
		let entry = entry.map_err(|e| Fail::new(format!("cannot read the directory: {e}")))?;
		// Directories come with their files; opening a pipe would wait for ever.
		if !entry
			.file_type()
			.is_some_and(|t| t.is_file() || t.is_symlink())
		{
			continue;
		}
		let Ok(path) = entry.path().strip_prefix(dir) else {
			continue;
		};
		// docker sends these whatever .dockerignore says.
		let always = matches!(
			path.to_str(),
			Some("Dockerfile" | ".dockerignore" | ".containerignore")
		);
		if !always && dockerignore.excludes(path) {
			continue;
		}
		if !include_env && is_env_file(&entry.file_name().to_string_lossy()) {
			env.push(path.to_owned());
		} else {
			send.push(path.to_owned());
		}
	}
	send.sort();
	Ok((send, env))
}

/// A packed directory.
pub struct Packed {
	/// The `tar.gz`, removed when dropped.
	pub file: tempfile::NamedTempFile,
	/// Files and links in it.
	pub files: usize,
	/// Their bytes before compression.
	pub bytes: u64,
}

/// Writes the `paths` of `dir` as a `tar.gz`. Times and owners are left out, so the same files
/// make the same archive.
///
/// # Errors
/// A file cannot be read or changed while it was.
pub fn pack(dir: &Path, paths: &[PathBuf]) -> Result<Packed> {
	let io = |what: &Path, e: std::io::Error| Fail::new(format!("{}: {e}", what.display()));
	let file = tempfile::NamedTempFile::new().map_err(|e| io(dir, e))?;
	let gz = flate2::write::GzEncoder::new(
		file.reopen().map_err(|e| io(dir, e))?,
		flate2::Compression::default(),
	);
	let mut tar = tar::Builder::new(gz);
	let mut bytes = 0;
	for path in paths {
		let from = dir.join(path);
		let meta = from.symlink_metadata().map_err(|e| io(path, e))?;
		let mut header = tar::Header::new_gnu();
		header.set_mtime(0);
		if meta.is_symlink() {
			header.set_entry_type(tar::EntryType::Symlink);
			header.set_size(0);
			header.set_mode(0o777);
			let to = std::fs::read_link(&from).map_err(|e| io(path, e))?;
			tar.append_link(&mut header, path, to)
				.map_err(|e| io(path, e))?;
			continue;
		}
		#[cfg(unix)]
		let executable = std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o111 != 0;
		#[cfg(not(unix))]
		let executable = false;
		header.set_size(meta.len());
		header.set_mode(if executable { 0o755 } else { 0o644 });
		let source = File::open(&from).map_err(|e| io(path, e))?;
		let mut exact = source.take(meta.len());
		tar.append_data(&mut header, path, &mut exact)
			.map_err(|e| io(path, e))?;
		if exact.limit() != 0 {
			return Err(Fail::new(format!(
				"{} became shorter while it was read; run podkit up again",
				path.display()
			)));
		}
		bytes += meta.len();
	}
	tar.into_inner()
		.and_then(flate2::write::GzEncoder::finish)
		.and_then(|mut f| f.flush())
		.map_err(|e| io(dir, e))?;
	Ok(Packed {
		file,
		files: paths.len(),
		bytes,
	})
}

fn megabytes(n: u64) -> String {
	let tenths = n.saturating_mul(10) / 1_000_000;
	format!("{}.{} MB", tenths / 10, tenths % 10)
}

/// A slug made of a directory's name.
fn slug_of(name: &str) -> String {
	let slug: String = name
		.chars()
		.map(|c| {
			if c.is_ascii_alphanumeric() {
				c.to_ascii_lowercase()
			} else {
				'-'
			}
		})
		.collect();
	slug.split('-')
		.filter(|p| !p.is_empty())
		.collect::<Vec<_>>()
		.join("-")
}

/// The application `wanted` names in the team, or a new one.
async fn application(
	ctx: &Ctx,
	place: &Place,
	up: &Up,
	dir: &Path,
	wanted: &str,
) -> Result<AppRef> {
	let team = id_of(&ctx.team(place).await?);
	let projects = ctx.projects(team).await?;
	let searched: Vec<&Value> = match ctx.wanted_project(place) {
		Some(p) => vec![pick(&projects, Some(p), "project", "--project")?],
		None => projects.iter().collect(),
	};
	let mut found = Vec::new();
	for project in searched {
		let apps = ctx.apps_of(team, id_of(project)).await?;
		if let Some(app) = apps.into_iter().find(|a| names(a, wanted)) {
			found.push(AppRef {
				team,
				project: id_of(project),
				project_slug: text(project, "slug"),
				app,
			});
		}
	}
	if found.len() > 1 {
		return Err(Fail::usage(format!(
			"there is an application {wanted} in several projects; pick one with --project"
		)));
	}
	if let Some(app) = found.pop() {
		if up.server.is_some() || up.port.is_some() || up.build.is_some() {
			eprintln!(
				"podkit: note: --server, --port and --build only apply when the application is created"
			);
		}
		return Ok(app);
	}
	let project = pick(&projects, ctx.wanted_project(place), "project", "--project")?;
	let servers = ctx.api.get(&format!("/teams/{team}/servers")).await?;
	let servers = servers.as_array().cloned().unwrap_or_default();
	let server = pick_server(&servers, up.server.as_deref())?;
	let build = up.build.clone().unwrap_or_else(|| {
		if dir.join("Dockerfile").is_file() {
			"dockerfile".to_owned()
		} else {
			"nixpacks".to_owned()
		}
	});
	let port = up.port.unwrap_or(DEFAULT_PORT);
	let app = ctx
		.api
		.post(
			&format!("/teams/{team}/projects/{}/applications", id_of(project)),
			Some(&json!({
				"name": wanted,
				"slug": slug_of(wanted),
				"upload": true,
				"server_id": id_of(server),
				"container_port": port,
				"build_strategy": build,
			})),
		)
		.await?;
	eprintln!(
		"Created {} on {}, listening on port {port}, built with {build}.",
		text(&app, "slug"),
		text(server, "name")
	);
	Ok(AppRef {
		team,
		project: id_of(project),
		project_slug: text(project, "slug"),
		app,
	})
}

fn pick_server<'a>(servers: &'a [Value], wanted: Option<&str>) -> Result<&'a Value> {
	let listed = || {
		servers
			.iter()
			.map(|s| format!("{} ({})", text(s, "name"), id_of(s)))
			.collect::<Vec<_>>()
			.join(", ")
	};
	match (wanted, servers) {
		(Some(w), _) => servers
			.iter()
			.find(|s| text(s, "name") == w || id_of(s).to_string() == w)
			.ok_or_else(|| Fail::usage(format!("no server {w}; there is: {}", listed()))),
		(None, [one]) => Ok(one),
		(None, []) => Err(Fail::new("this team has no server to deploy on")),
		(None, _) => Err(Fail::usage(format!(
			"there are several; pick the server with --server: {}",
			listed()
		))),
	}
}

/// `podkit up`.
///
/// # Errors
/// The directory cannot be read, podkit refuses, or with `--wait` when the deploy does not end
/// up running.
pub async fn up(ctx: &Ctx, place: &Place, up: &Up, wait: Wait, json: bool) -> Result<()> {
	let dir = PathBuf::from(up.dir.as_deref().unwrap_or("."));
	if !dir.is_dir() {
		return Err(Fail::usage(format!("{} is not a directory", dir.display())));
	}
	let wanted = if let Some(app) = &up.app {
		app.clone()
	} else {
		let full = dir.canonicalize().map_err(|e| Fail::new(e.to_string()))?;
		let name = full.file_name().map(|n| n.to_string_lossy().into_owned());
		name.map(|n| slug_of(&n))
			.filter(|n| !n.is_empty())
			.ok_or_else(|| Fail::usage("name the application: podkit up <app>"))?
	};
	let (paths, env) = select(&dir, up.include_env, up.include_git)?;
	if paths.is_empty() {
		return Err(Fail::usage("there is nothing to send in this directory"));
	}
	if !env.is_empty() {
		let names: Vec<String> = env.iter().map(|p| p.display().to_string()).collect();
		eprintln!(
			"Not sending {} (use --include-env to send them; podkit env sets variables).",
			names.join(", ")
		);
	}
	let packed = pack(&dir, &paths)?;
	let app = application(ctx, place, up, &dir, &wanted).await?;
	let size = packed
		.file
		.as_file()
		.metadata()
		.map_err(|e| Fail::new(e.to_string()))?
		.len();
	eprintln!(
		"Sending {} files, {} ({} compressed).",
		packed.files,
		megabytes(packed.bytes),
		megabytes(size)
	);
	let body = tokio::fs::File::open(packed.file.path())
		.await
		.map_err(|e| Fail::new(e.to_string()))?;
	let d = ctx
		.api
		.upload(&format!("{}/uploads", app.path()), body, size)
		.await?;
	started(ctx, &app, &d, wait, json, "Deploying").await
}

#[cfg(test)]
mod tests {
	use super::*;

	fn write(dir: &Path, name: &str, content: &str) {
		let path = dir.join(name);
		std::fs::create_dir_all(path.parent().unwrap()).unwrap();
		std::fs::write(path, content).unwrap();
	}

	fn sent(dir: &Path, include_env: bool, include_git: bool) -> Vec<String> {
		select(dir, include_env, include_git)
			.unwrap()
			.0
			.iter()
			.map(|p| p.to_string_lossy().into_owned())
			.collect()
	}

	#[cfg(unix)]
	#[test]
	fn what_is_neither_a_file_nor_a_link_is_left_out() {
		let dir = tempfile::tempdir().unwrap();
		write(dir.path(), "a", "x");
		std::os::unix::fs::symlink("a", dir.path().join("b")).unwrap();
		let _socket = std::os::unix::net::UnixListener::bind(dir.path().join("c")).unwrap();
		assert_eq!(sent(dir.path(), false, false), ["a", "b"]);
	}

	#[test]
	fn nested_gitignore_files_and_negations_are_read() {
		let dir = tempfile::tempdir().unwrap();
		let d = dir.path();
		write(d, ".gitignore", "*.log\nbuild/\n");
		write(d, "sub/.gitignore", "!keep.log\nlocal\n");
		for name in [
			"a.log",
			"build/x",
			"sub/keep.log",
			"sub/b.log",
			"sub/local",
			"local",
		] {
			write(d, name, "x");
		}
		assert_eq!(
			sent(d, false, false),
			[".gitignore", "local", "sub/.gitignore", "sub/keep.log"]
		);
	}

	#[test]
	fn dockerignore_is_anchored_and_the_last_match_wins() {
		let dir = tempfile::tempdir().unwrap();
		let d = dir.path();
		write(
			d,
			".dockerignore",
			"node_modules\ndocs\n!docs/keep.md\n**/*.tmp\nDockerfile\n",
		);
		for name in [
			"Dockerfile",
			"node_modules/a",
			"web/node_modules/b",
			"docs/keep.md",
			"docs/other.md",
			"web/x.tmp",
		] {
			write(d, name, "x");
		}
		assert_eq!(
			sent(d, false, false),
			[
				".dockerignore",
				"Dockerfile",
				"docs/keep.md",
				"web/node_modules/b"
			]
		);
	}

	#[test]
	fn env_files_and_git_are_left_out_unless_asked() {
		let dir = tempfile::tempdir().unwrap();
		let d = dir.path();
		for name in [
			".env",
			".env.local",
			"api/prod.env",
			".git/config",
			"main.rs",
		] {
			write(d, name, "x");
		}
		assert_eq!(sent(d, false, false), ["main.rs"]);
		assert_eq!(select(d, false, false).unwrap().1.len(), 3);
		assert_eq!(
			sent(d, true, true),
			[
				".env",
				".env.local",
				".git/config",
				"api/prod.env",
				"main.rs"
			]
		);
	}

	#[test]
	fn the_same_files_make_the_same_archive() {
		let dir = tempfile::tempdir().unwrap();
		write(dir.path(), "a", "hello");
		let paths = [PathBuf::from("a")];
		let one = pack(dir.path(), &paths).unwrap();
		std::thread::sleep(std::time::Duration::from_millis(1100));
		write(dir.path(), "a", "hello");
		let two = pack(dir.path(), &paths).unwrap();
		assert_eq!((one.files, one.bytes), (1, 5));
		assert_eq!(
			std::fs::read(one.file.path()).unwrap(),
			std::fs::read(two.file.path()).unwrap()
		);
	}

	#[test]
	fn a_directory_name_becomes_a_slug() {
		assert_eq!(slug_of("My App_v2"), "my-app-v2");
		assert_eq!(slug_of("..hidden.."), "hidden");
	}
}
