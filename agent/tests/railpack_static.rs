//! Builds from a git repository with no Dockerfile, against a real Podman: a Node app with
//! Railpack (planned and built in containers, `BuildKit` privileged) and a single-page site in
//! static mode. Each image is run and asked over HTTP.
//!
//! Run explicitly: `cargo test -p agent --test railpack_static -- --ignored --test-threads=1`.
//! Pulls the Railpack, `BuildKit`, Node and Caddy images on first use. Binds 18410 to 18412.

mod common;

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use agent::podman::{Podman, local_socket_path};
use agent::{railpack, source};
use common::podman_cli;
use proto::{Build, BuildOptions, GitAuth, StaticSite};

fn git(dir: &Path, args: &[&str]) {
	let status = Command::new("git")
		.arg("-C")
		.arg(dir)
		.args(args)
		.stdout(Stdio::null())
		.stderr(Stdio::null())
		.status()
		.expect("run git");
	assert!(status.success(), "git {args:?} failed");
}

/// A repository whose `main` holds `files`.
fn repo(files: &[(&str, &str)]) -> tempfile::TempDir {
	let dir = tempfile::tempdir().unwrap();
	git(dir.path(), &["init", "-q", "-b", "main"]);
	git(dir.path(), &["config", "user.email", "test@podkit.dev"]);
	git(dir.path(), &["config", "user.name", "podkit test"]);
	for (path, content) in files {
		let full = dir.path().join(path);
		std::fs::create_dir_all(full.parent().unwrap()).unwrap();
		std::fs::write(full, content).unwrap();
	}
	git(dir.path(), &["add", "-A"]);
	git(dir.path(), &["commit", "-q", "-m", "initial"]);
	dir
}

/// Clones `repo` and builds it as `tag` the way a deploy does.
async fn build(podman: &Podman, repo: &Path, strategy: &Build, tag: &str) {
	let work = tempfile::tempdir().unwrap();
	let data = tempfile::tempdir().unwrap();
	let prepared = source::prepare(
		work.path(),
		data.path(),
		&format!("file://{}", repo.display()),
		("main", None),
		&GitAuth::None,
		strategy,
		false,
	)
	.await
	.expect("prepare");
	let options = BuildOptions::default();
	if prepared.railpack {
		let (tx, mut rx) = tokio::sync::mpsc::channel(4096);
		let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
		railpack::build(podman, work.path(), &prepared.src, tag, &options, &tx)
			.await
			.expect("railpack build");
		drop(tx);
		drain.await.unwrap();
	} else {
		use futures_util::StreamExt;
		let output = podman
			.build_image(tag, &prepared.dockerfile, &prepared.context_tar, &options)
			.await
			.expect("open build context");
		let mut output = std::pin::pin!(output);
		while let Some(chunk) = output.next().await {
			chunk.expect("build output");
		}
	}
}

fn run(name: &str, image: &str, port: u16, container_port: u16) {
	let _ = Command::new("podman").args(["rm", "-f", name]).output();
	podman_cli(&[
		"run",
		"-d",
		"--name",
		name,
		"-p",
		&format!("127.0.0.1:{port}:{container_port}"),
		image,
	]);
}

/// The status and body of `GET path`, retrying while the container starts.
fn get(port: u16, path: &str) -> (u16, String) {
	for _ in 0..30 {
		let out = Command::new("curl")
			.args([
				"-s",
				"-L",
				"-w",
				"\n%{http_code}",
				&format!("http://127.0.0.1:{port}{path}"),
			])
			.output()
			.expect("run curl");
		let text = String::from_utf8_lossy(&out.stdout).to_string();
		if let Some((body, code)) = text.rsplit_once('\n')
			&& let Ok(code) = code.parse::<u16>()
			&& code != 0
		{
			return (code, body.trim_end().to_owned());
		}
		std::thread::sleep(Duration::from_millis(500));
	}
	panic!("nothing answered on {port}");
}

fn cleanup(containers: &[&str], images: &[&str]) {
	for c in containers {
		let _ = Command::new("podman").args(["rm", "-f", c]).output();
	}
	for i in images {
		let _ = Command::new("podman").args(["rmi", "-f", i]).output();
	}
}

#[tokio::test]
#[ignore = "pulls the Railpack, BuildKit and Node images; runs a privileged BuildKit; binds 18410"]
async fn railpack_builds_a_node_app_from_git_without_a_dockerfile() {
	let podman = Podman::connect(&local_socket_path()).expect("connect to podman.sock");
	let repo = repo(&[
		(
			"package.json",
			r#"{"name":"app","version":"1.0.0","scripts":{"start":"node server.js"}}"#,
		),
		(
			"server.js",
			"require('http').createServer((q,r)=>r.end('railpack-ok')).listen(process.env.PORT||3000)\n",
		),
	]);
	let tag = "podkit-t219-railpack:test";
	build(&podman, repo.path(), &Build::Railpack, tag).await;
	run("podkit-t219-railpack", tag, 18410, 3000);
	let answer = get(18410, "/");
	cleanup(&["podkit-t219-railpack"], &[&format!("localhost/{tag}")]);
	assert_eq!(answer, (200, "railpack-ok".to_owned()));
}

#[tokio::test]
#[ignore = "pulls the Railpack, `BuildKit` and Node images; runs two privileged BuildKits at once"]
async fn railpack_two_builds_at_once_both_succeed() {
	let podman = Podman::connect(&local_socket_path()).expect("connect to podman.sock");
	let app = |word: &str| {
		repo(&[
			(
				"package.json",
				r#"{"name":"app","version":"1.0.0","scripts":{"start":"node server.js"}}"#,
			),
			(
				"server.js",
				&format!(
					"require('http').createServer((q,r)=>r.end('{word}')).listen(process.env.PORT||3000)\n"
				),
			),
		])
	};
	let (one, two) = (app("one"), app("two"));
	let (tag_one, tag_two) = ("podkit-t219-twin-a:test", "podkit-t219-twin-b:test");
	tokio::join!(
		build(&podman, one.path(), &Build::Railpack, tag_one),
		build(&podman, two.path(), &Build::Railpack, tag_two),
	);
	let found = (
		podman.inspect_image(tag_one).await.unwrap().is_some(),
		podman.inspect_image(tag_two).await.unwrap().is_some(),
	);
	cleanup(
		&[],
		&[
			&format!("localhost/{tag_one}"),
			&format!("localhost/{tag_two}"),
		],
	);
	assert_eq!(found, (true, true));
}

fn spa(command: &str, spa: bool) -> Build {
	Build::Static(StaticSite {
		builder_image: "docker.io/library/node:lts-alpine".to_owned(),
		build_command: command.to_owned(),
		output_dir: "dist".to_owned(),
		spa,
	})
}

#[tokio::test]
#[ignore = "pulls the Node and Caddy images; binds 18411 and 18412"]
async fn static_site_serves_the_output_dir_and_falls_back_only_when_asked() {
	let podman = Podman::connect(&local_socket_path()).expect("connect to podman.sock");
	let repo = repo(&[
		("src/index.html", "<h1>single page</h1>\n"),
		("secret.txt", "not in dist\n"),
	]);
	let command = "mkdir dist && cp src/index.html dist/ && echo about > dist/about.html && mkdir dist/docs && echo docs > dist/docs/index.html";
	let (with, without) = ("podkit-t219-spa:on", "podkit-t219-spa:off");
	build(&podman, repo.path(), &spa(command, true), with).await;
	build(&podman, repo.path(), &spa(command, false), without).await;
	run("podkit-t219-spa-on", with, 18411, 8080);
	run("podkit-t219-spa-off", without, 18412, 8080);
	let seen = (
		get(18411, "/"),
		get(18411, "/about.html"),
		get(18411, "/deep/route"),
		get(18411, "/secret.txt"),
		get(18411, "/docs"),
		get(18412, "/deep/route").0,
	);
	cleanup(
		&["podkit-t219-spa-on", "podkit-t219-spa-off"],
		&[
			&format!("localhost/{with}"),
			&format!("localhost/{without}"),
		],
	);
	assert_eq!(seen.0, (200, "<h1>single page</h1>".to_owned()));
	assert_eq!(seen.1, (200, "about".to_owned()));
	assert_eq!(
		seen.2,
		(200, "<h1>single page</h1>".to_owned()),
		"spa fallback"
	);
	assert_eq!(
		seen.3.0, 200,
		"the router's own page answers, not the repository's file"
	);
	assert_eq!(seen.3.1, "<h1>single page</h1>");
	assert_eq!(
		seen.4,
		(200, "docs".to_owned()),
		"a pre-rendered page beats the fallback"
	);
	assert_eq!(seen.5, 404, "without the fallback an unknown path is a 404");
}
