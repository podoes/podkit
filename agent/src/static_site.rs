//! A static site as a build: the repository is built in the site's builder image, and the
//! output directory is copied into a Caddy image that serves it. Nothing here needs more than
//! Podman's own build, so it works wherever a Dockerfile does.

use std::fmt::Write as _;
use std::path::Path;

use proto::StaticSite;

use crate::source::remove_entry;

/// Where [`write_context`] puts the Dockerfile, relative to the repository.
pub const DOCKERFILE_PATH: &str = ".podkit/static.Dockerfile";
const CADDYFILE_PATH: &str = ".podkit/Caddyfile";
/// What serves the site. A major version moves with Caddy's own compatibility promise.
pub const SERVER_IMAGE: &str = "docker.io/library/caddy:2-alpine";
/// The port the server listens on unless the container is given `PORT`.
pub const DEFAULT_PORT: u16 = 8080;

/// What Caddy is told. A site address with a port turns automatic HTTPS off; TLS belongs to
/// the proxy in front.
fn caddyfile(spa: bool) -> String {
	let fallback = if spa {
		"\ttry_files {path} {path}/ /index.html\n"
	} else {
		""
	};
	format!(
		"{{\n\tadmin off\n}}\n\n:{{$PORT:{DEFAULT_PORT}}} {{\n\troot * /srv\n\tencode zstd gzip\n{fallback}\tfile_server\n}}\n"
	)
}

fn json(s: &str) -> String {
	serde_json::to_string(s).expect("a string is JSON")
}

/// The Dockerfile for `site`. The command and the paths go in as JSON arrays, so a quote or
/// a newline in them cannot start another instruction.
fn dockerfile(site: &StaticSite) -> String {
	let mut text = format!(
		"FROM {} AS build\nWORKDIR /site\nCOPY . .\n",
		site.builder_image
	);
	if !site.build_command.trim().is_empty() {
		let _ = writeln!(text, "RUN [\"sh\", \"-c\", {}]", json(&site.build_command));
	}
	let _ = write!(
		text,
		"\nFROM {SERVER_IMAGE}\nCOPY --from=build [{}, \"/srv\"]\nCOPY [{}, \"/etc/caddy/Caddyfile\"]\nRUN rm -rf /srv/.podkit\nEXPOSE {DEFAULT_PORT}\n",
		json(&format!("/site/{}", site.output_dir)),
		json(CADDYFILE_PATH),
	);
	text
}

/// Writes the Dockerfile and the server's settings into the repository at `src`, and returns
/// the Dockerfile's path for the build.
///
/// The repository is not trusted: a symlink at `.podkit`, or at either file, is removed as the
/// link and replaced, and the files are created new (`O_EXCL`), so nothing is ever written
/// through a link to somewhere outside the tree.
///
/// # Errors
/// [`StaticSite::check`] fails, or the files cannot be written.
pub async fn write_context(src: &Path, site: &StaticSite) -> Result<String, String> {
	site.check()?;
	write_files(src, site)
		.await
		.map_err(|e| format!("cannot prepare the build: {e}"))?;
	Ok(DOCKERFILE_PATH.to_owned())
}

async fn write_files(src: &Path, site: &StaticSite) -> std::io::Result<()> {
	use tokio::io::AsyncWriteExt as _;

	let dir = src.join(".podkit");
	if !tokio::fs::symlink_metadata(&dir)
		.await
		.is_ok_and(|meta| meta.is_dir())
	{
		remove_entry(&dir).await?;
	}
	tokio::fs::create_dir_all(&dir).await?;
	for (path, content) in [
		(DOCKERFILE_PATH, dockerfile(site)),
		(CADDYFILE_PATH, caddyfile(site.spa)),
	] {
		let target = src.join(path);
		remove_entry(&target).await?;
		let mut file = tokio::fs::OpenOptions::new()
			.write(true)
			.create_new(true)
			.open(&target)
			.await?;
		file.write_all(content.as_bytes()).await?;
		file.flush().await?;
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	fn site() -> StaticSite {
		StaticSite {
			builder_image: "docker.io/library/node:lts-alpine".to_owned(),
			build_command: "npm ci && npm run build".to_owned(),
			output_dir: "dist".to_owned(),
			spa: true,
		}
	}

	#[tokio::test]
	async fn a_repository_symlink_never_lets_the_static_build_write_outside_its_tree() {
		use std::os::unix::fs::symlink;

		let outside = tempfile::tempdir().unwrap();
		let state = outside.path().join("desired.json");
		std::fs::write(&state, "{\"keep\":true}").unwrap();

		// A file symlink where the Dockerfile goes.
		let tree = tempfile::tempdir().unwrap();
		std::fs::create_dir(tree.path().join(".podkit")).unwrap();
		symlink(&state, tree.path().join(DOCKERFILE_PATH)).unwrap();
		write_context(tree.path(), &site()).await.unwrap();
		assert_eq!(std::fs::read_to_string(&state).unwrap(), "{\"keep\":true}");
		let written = tree.path().join(DOCKERFILE_PATH);
		assert!(!written.symlink_metadata().unwrap().is_symlink());
		assert!(
			std::fs::read_to_string(written)
				.unwrap()
				.starts_with("FROM ")
		);

		// A directory symlink where `.podkit` goes.
		let tree = tempfile::tempdir().unwrap();
		let host_dir = outside.path().join("host-dir");
		std::fs::create_dir(&host_dir).unwrap();
		symlink(&host_dir, tree.path().join(".podkit")).unwrap();
		write_context(tree.path(), &site()).await.unwrap();
		assert_eq!(std::fs::read_dir(&host_dir).unwrap().count(), 0);
		assert!(tree.path().join(DOCKERFILE_PATH).is_file());
		assert!(tree.path().join(CADDYFILE_PATH).is_file());

		// A dangling file symlink does not create its target either.
		let tree = tempfile::tempdir().unwrap();
		std::fs::create_dir(tree.path().join(".podkit")).unwrap();
		let planted = outside.path().join("planted");
		symlink(&planted, tree.path().join(CADDYFILE_PATH)).unwrap();
		write_context(tree.path(), &site()).await.unwrap();
		assert!(!planted.exists());
	}

	#[test]
	fn static_dockerfile_builds_then_copies_only_the_output_dir() {
		assert_eq!(
			dockerfile(&site()),
			"FROM docker.io/library/node:lts-alpine AS build\nWORKDIR /site\nCOPY . .\n\
			RUN [\"sh\", \"-c\", \"npm ci && npm run build\"]\n\n\
			FROM docker.io/library/caddy:2-alpine\n\
			COPY --from=build [\"/site/dist\", \"/srv\"]\n\
			COPY [\".podkit/Caddyfile\", \"/etc/caddy/Caddyfile\"]\n\
			RUN rm -rf /srv/.podkit\nEXPOSE 8080\n"
		);
	}

	#[test]
	fn static_command_with_quotes_and_newlines_stays_one_instruction() {
		let mut s = site();
		s.build_command = "echo \"hi\"\nFROM evil\n".to_owned();
		let text = dockerfile(&s);
		assert_eq!(text.matches("\nFROM ").count(), 1, "{text}");
		assert!(text.contains(r#""echo \"hi\"\nFROM evil\n""#), "{text}");
	}

	#[test]
	fn static_without_a_build_command_only_copies() {
		let mut s = site();
		s.build_command = "  ".to_owned();
		assert!(!dockerfile(&s).contains("RUN [\"sh\""));
	}

	#[test]
	fn static_spa_falls_back_to_the_index_and_otherwise_does_not() {
		assert!(caddyfile(true).contains("try_files {path} {path}/ /index.html"));
		assert!(!caddyfile(false).contains("try_files"));
		assert!(caddyfile(false).contains(":{$PORT:8080}"));
	}

	#[test]
	fn static_check_refuses_what_could_escape_the_repository_or_the_from_line() {
		let long = "x".repeat(20_000);
		for (output_dir, image, command, wanted) in [
			("../etc", "node", "", "output directory"),
			("/etc", "node", "", "output directory"),
			("", "node", "", "output directory"),
			("dist", "node AS x\nFROM y", "", "image reference"),
			("dist", "--platform=x", "", "image reference"),
			("dist", "node", long.as_str(), "too long"),
		] {
			let s = StaticSite {
				builder_image: image.to_owned(),
				build_command: command.to_owned(),
				output_dir: output_dir.to_owned(),
				spa: false,
			};
			let err = s.check().unwrap_err();
			assert!(err.contains(wanted), "{err}");
		}
		let mut whole = site();
		whole.output_dir = ".".to_owned();
		assert!(whole.check().is_ok());
	}
}
