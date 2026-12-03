//! A static site as a build: the repository is built in the site's builder image, and the
//! output directory is copied into a Caddy image that serves it. Nothing here needs more than
//! Podman's own build, so it works wherever a Dockerfile does.

use std::fmt::Write as _;
use std::path::Path;

use proto::StaticSite;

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
/// # Errors
/// [`StaticSite::check`] fails, or the files cannot be written.
pub async fn write_context(src: &Path, site: &StaticSite) -> Result<String, String> {
	site.check()?;
	tokio::fs::create_dir_all(src.join(".podkit"))
		.await
		.map_err(|e| format!("cannot prepare the build: {e}"))?;
	for (path, content) in [
		(DOCKERFILE_PATH, dockerfile(site)),
		(CADDYFILE_PATH, caddyfile(site.spa)),
	] {
		tokio::fs::write(src.join(path), content)
			.await
			.map_err(|e| format!("cannot prepare the build: {e}"))?;
	}
	Ok(DOCKERFILE_PATH.to_owned())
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
