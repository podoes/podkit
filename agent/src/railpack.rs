//! Builds with Railpack, which writes no Dockerfile: it plans the build (`railpack prepare`)
//! and a `BuildKit` frontend turns the plan into an image. Both steps run as throwaway
//! containers through the Podman socket, so the agent needs no Railpack or `BuildKit` of its
//! own, only the two images (pulled on first use).
//!
//! `BuildKit` runs in a privileged container (`buildctl-daemonless.sh`, one daemon per build)
//! and writes the image to a tar that the agent loads into Podman, so the image ends up where
//! a Dockerfile build puts it. Its layers and the package caches of Railpack's steps live in
//! the volume [`CACHE_VOLUME`], which a build with the cache off ignores.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bollard::query_parameters::WaitContainerOptionsBuilder;
use futures_util::StreamExt;
use proto::{BuildOptions, Event, Stream};
use tokio::sync::mpsc;
use tokio_util::io::ReaderStream;

use crate::deploy::log;
use crate::podman::{ContainerSpec, Podman, PodmanError};

/// Pinned: an upgrade is a code change, built against a real app first. The planner and the
/// frontend are the same binary, and must be the same version.
pub const RAILPACK_IMAGE: &str = "ghcr.io/railwayapp/railpack-frontend:v0.45.0";
/// The `BuildKit` that runs the plan.
pub const BUILDKIT_IMAGE: &str = "docker.io/moby/buildkit:v0.35.1";
/// Holds `BuildKit`'s layers and caches between builds.
pub const CACHE_VOLUME: &str = "podkit-railpack-cache";
/// Name prefix of the containers a build starts; [`sweep`] removes what a crash left.
pub const NAME_PREFIX: &str = "podkit-build-";
/// How long one step may run.
const STEP_TIMEOUT: Duration = Duration::from_mins(30);
/// `railpack prepare` exits with this when the failure says nothing about the app (a download
/// failed), so trying again is worth it.
const EX_TEMPFAIL: i64 = 75;
const PREPARE_TRIES: u32 = 3;
static COUNTER: AtomicU64 = AtomicU64::new(0);
/// One `BuildKit` at a time: each takes an exclusive lock on its state directory, which is the
/// shared [`CACHE_VOLUME`], and a second one exits instead of waiting. Planning does not take
/// the lock.
static BUILDKIT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Plans and builds the repository at `src` into the image `tag` (`podkit-<service>:<sha>`),
/// with the logs of both steps sent to the deployment log. `work` holds the plan and the image
/// tar until the caller drops it.
///
/// # Errors
/// Podman cannot run a step, Railpack cannot plan the app, the build fails, or the image
/// cannot be loaded. The message is safe to show.
pub async fn build(
	podman: &Podman,
	work: &Path,
	src: &Path,
	tag: &str,
	options: &BuildOptions,
	tx: &mpsc::Sender<Event>,
) -> Result<(), String> {
	for image in [RAILPACK_IMAGE, BUILDKIT_IMAGE] {
		ensure_image(podman, image, tx).await?;
	}
	podman
		.ensure_volume(CACHE_VOLUME)
		.await
		.map_err(|e| format!("cannot create the build cache volume: {e}"))?;
	let (plan, out) = (work.join("plan"), work.join("out"));
	for dir in [&plan, &out] {
		tokio::fs::create_dir_all(dir)
			.await
			.map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
	}

	log(tx, Stream::System, "planning the build with railpack").await?;
	let spec = prepare_spec(src, &plan);
	let mut tries = 0;
	loop {
		tries += 1;
		let step = run_step(podman, spec.clone(), tx).await?;
		if step.code == 0 {
			break;
		}
		if step.code == EX_TEMPFAIL && tries < PREPARE_TRIES {
			log(
				tx,
				Stream::System,
				"railpack could not reach what it needs, trying again",
			)
			.await?;
			continue;
		}
		return Err(format!(
			"railpack could not plan this app (exit {}): {}",
			step.code, step.tail
		));
	}

	let turn = if let Ok(turn) = BUILDKIT.try_lock() {
		turn
	} else {
		log(
			tx,
			Stream::System,
			"waiting for another Railpack build on this server to finish",
		)
		.await?;
		BUILDKIT.lock().await
	};
	log(tx, Stream::System, "building the plan with buildkit").await?;
	let step = run_step(podman, build_spec(src, &plan, &out, tag, options), tx).await;
	drop(turn);
	let step = step?;
	if step.code != 0 {
		return Err(if step.oom {
			"the build ran out of memory; raise the build memory limit in Settings → Builds"
				.to_owned()
		} else {
			format!("image build failed (exit {}): {}", step.code, step.tail)
		});
	}

	log(tx, Stream::System, "loading the image into podman").await?;
	let archive = out.join("image.tar");
	let file = tokio::fs::File::open(&archive)
		.await
		.map_err(|_| "buildkit reported success but wrote no image".to_owned())?;
	podman
		.import_image(ReaderStream::new(file))
		.await
		.map_err(|e| format!("loading the image failed: {e}"))?;
	match podman.inspect_image(tag).await {
		Ok(Some(_)) => Ok(()),
		Ok(None) => Err(format!("the image {tag} was not loaded")),
		Err(e) => Err(format!("image inspect failed: {e}")),
	}
}

fn container_name(role: &str) -> String {
	format!(
		"{NAME_PREFIX}{role}-{}-{}",
		std::process::id(),
		COUNTER.fetch_add(1, Ordering::Relaxed)
	)
}

/// `railpack prepare`: reads the repository, writes the plan. Root in the container is the
/// agent's own user, which is what lets it write the bind-mounted plan directory.
fn prepare_spec(src: &Path, plan: &Path) -> ContainerSpec {
	ContainerSpec {
		name: container_name("plan"),
		image: RAILPACK_IMAGE.to_owned(),
		entrypoint: Some(vec!["/railpack".to_owned()]),
		command: Some(
			[
				"prepare",
				"/src",
				"--plan-out",
				"/plan/plan.json",
				"--info-out",
				"/plan/info.json",
			]
			.map(str::to_owned)
			.to_vec(),
		),
		binds: vec![
			format!("{}:/src:ro,Z", src.display()),
			format!("{}:/plan:Z", plan.display()),
		],
		options: proto::ContainerOptions {
			user: Some("0".to_owned()),
			..Default::default()
		},
		..Default::default()
	}
}

/// What `buildctl-daemonless.sh` is run with to build `tag` from the plan.
fn build_args(tag: &str, options: &BuildOptions) -> Vec<String> {
	let mut args: Vec<String> = [
		"build",
		"--progress",
		"plain",
		"--frontend",
		"gateway.v0",
		"--opt",
		&format!("source={RAILPACK_IMAGE}"),
		"--local",
		"context=/src",
		"--local",
		"dockerfile=/plan",
		"--opt",
		"filename=plan.json",
		"--output",
		// The same name Podman gives its own builds, so the deploy finds the image by tag.
		&format!("type=docker,name=localhost/{tag},dest=/out/image.tar"),
	]
	.map(str::to_owned)
	.to_vec();
	if !options.cache {
		args.push("--no-cache".to_owned());
	}
	args
}

fn build_spec(
	src: &Path,
	plan: &Path,
	out: &Path,
	tag: &str,
	options: &BuildOptions,
) -> ContainerSpec {
	let mut env = Vec::new();
	if let Some(max) = options.cache_max_bytes {
		// BuildKit's own collector keeps the cache volume to this size.
		env.push((
			"BUILDKITD_FLAGS".to_owned(),
			format!("--oci-worker-gc-keepstorage={}", max / 1_000_000),
		));
	}
	ContainerSpec {
		name: container_name("build"),
		image: BUILDKIT_IMAGE.to_owned(),
		entrypoint: Some(vec!["buildctl-daemonless.sh".to_owned()]),
		command: Some(build_args(tag, options)),
		env,
		binds: vec![
			format!("{}:/src:ro,Z", src.display()),
			format!("{}:/plan:ro,Z", plan.display()),
			format!("{}:/out:Z", out.display()),
			format!("{CACHE_VOLUME}:/var/lib/buildkit"),
		],
		memory_bytes: options.memory_bytes,
		cpu_cores: options.cpu_cores,
		privileged: true,
		options: proto::ContainerOptions {
			user: Some("0".to_owned()),
			..Default::default()
		},
		..Default::default()
	}
}

async fn ensure_image(
	podman: &Podman,
	image: &str,
	tx: &mpsc::Sender<Event>,
) -> Result<(), String> {
	match podman.inspect_image(image).await {
		Ok(Some(_)) => return Ok(()),
		Ok(None) => {}
		Err(e) => return Err(format!("image inspect failed: {e}")),
	}
	log(tx, Stream::System, format!("pulling {image}")).await?;
	let mut pull = std::pin::pin!(podman.pull_image(image));
	while let Some(item) = pull.next().await {
		item.map_err(|e| format!("pulling {image} failed: {e}"))?;
	}
	Ok(())
}

/// How a step ended.
struct Step {
	code: i64,
	oom: bool,
	/// The last lines it printed, for an error message.
	tail: String,
}

/// Removes a step's container when the build is cancelled half way.
struct Guard {
	podman: Podman,
	name: String,
}

impl Drop for Guard {
	fn drop(&mut self) {
		let (podman, name) = (self.podman.clone(), std::mem::take(&mut self.name));
		if let Ok(handle) = tokio::runtime::Handle::try_current() {
			handle.spawn(async move {
				let _ = podman.remove(&name).await;
			});
		}
	}
}

/// Runs one container to its end, sending what it prints to the deployment log.
async fn run_step(
	podman: &Podman,
	spec: ContainerSpec,
	tx: &mpsc::Sender<Event>,
) -> Result<Step, String> {
	let name = spec.name.clone();
	let _guard = Guard {
		podman: podman.clone(),
		name: name.clone(),
	};
	let run = async {
		podman
			.create_container(spec)
			.await
			.map_err(|e| format!("cannot start a build step: {e}"))?;
		podman
			.start(&name)
			.await
			.map_err(|e| format!("cannot start a build step: {e}"))?;
		let forward = forward_logs(podman, &name, tx);
		let wait = wait_exit(podman, &name);
		let (tail, code) = tokio::join!(forward, wait);
		let oom = podman
			.inspect(&name)
			.await
			.ok()
			.flatten()
			.and_then(|i| i.state)
			.and_then(|s| s.oom_killed)
			.unwrap_or(false);
		Ok::<_, String>(Step {
			code: code?,
			oom,
			tail: tail?,
		})
	};
	let result = tokio::time::timeout(STEP_TIMEOUT, run)
		.await
		.unwrap_or_else(|_| Err("a build step took too long".to_owned()));
	let _ = podman.remove(&name).await;
	result
}

async fn wait_exit(podman: &Podman, name: &str) -> Result<i64, String> {
	let options = WaitContainerOptionsBuilder::default()
		.condition("not-running")
		.build();
	match podman
		.docker()
		.wait_container(name, Some(options))
		.next()
		.await
	{
		Some(Ok(done)) => Ok(done.status_code),
		Some(Err(bollard::errors::Error::DockerContainerWaitError { code, .. })) => Ok(code),
		Some(Err(e)) => Err(PodmanError::from(e).to_string()),
		None => Ok(0),
	}
}

const TAIL_LINES: usize = 12;

/// Follows the container's output into the log, a line at a time, and returns its last lines.
async fn forward_logs(
	podman: &Podman,
	name: &str,
	tx: &mpsc::Sender<Event>,
) -> Result<String, String> {
	let mut tail = std::collections::VecDeque::with_capacity(TAIL_LINES);
	let mut pending = String::new();
	let mut logs = std::pin::pin!(podman.logs(name, None, true));
	while let Some(chunk) = logs.next().await {
		let Ok(chunk) = chunk else { break };
		pending.push_str(&String::from_utf8_lossy(chunk.as_ref()));
		while let Some(end) = pending.find('\n') {
			let line: String = pending.drain(..=end).collect();
			emit_line(tx, line.trim_end(), &mut tail).await?;
		}
	}
	emit_line(tx, pending.trim_end(), &mut tail).await?;
	Ok(Vec::from(tail).join("\n"))
}

async fn emit_line(
	tx: &mpsc::Sender<Event>,
	line: &str,
	tail: &mut std::collections::VecDeque<String>,
) -> Result<(), String> {
	if line.is_empty() {
		return Ok(());
	}
	if tail.len() == TAIL_LINES {
		tail.pop_front();
	}
	tail.push_back(line.to_owned());
	log(tx, Stream::Stdout, line).await
}

/// Removes the containers a build left behind when the agent stopped. Run once at start-up.
pub async fn sweep(podman: &Podman) {
	match podman.list(NAME_PREFIX).await {
		Ok(containers) => {
			for c in containers {
				if let Some(name) = crate::podman::summary_name(&c) {
					let _ = podman.remove(name).await;
				}
			}
		}
		Err(e) => tracing::warn!(error = %e, "listing build containers failed"),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn railpack_build_names_the_image_the_way_podman_does() {
		let args = build_args("podkit-app-1:abc123", &BuildOptions::default());
		assert!(args.contains(
			&"type=docker,name=localhost/podkit-app-1:abc123,dest=/out/image.tar".to_owned()
		));
		assert!(!args.contains(&"--no-cache".to_owned()));
	}

	#[test]
	fn railpack_build_with_the_cache_off_asks_buildkit_for_a_clean_build() {
		let options = BuildOptions {
			cache: false,
			..BuildOptions::default()
		};
		assert!(build_args("podkit-a:b", &options).contains(&"--no-cache".to_owned()));
	}

	#[test]
	fn railpack_build_container_carries_the_caps_and_the_cache_budget() {
		let options = BuildOptions {
			cache: true,
			cpu_cores: Some(1.5),
			memory_bytes: Some(2 << 30),
			cache_max_bytes: Some(5_000_000_000),
			allow_private_git: false,
		};
		let spec = build_spec(
			Path::new("/s"),
			Path::new("/p"),
			Path::new("/o"),
			"podkit-a:b",
			&options,
		);
		assert!(spec.privileged);
		assert_eq!(spec.memory_bytes, Some(2 << 30));
		assert_eq!(spec.cpu_cores, Some(1.5));
		assert_eq!(
			spec.env,
			vec![(
				"BUILDKITD_FLAGS".to_owned(),
				"--oci-worker-gc-keepstorage=5000".to_owned()
			)]
		);
		assert!(
			spec.binds
				.contains(&"podkit-railpack-cache:/var/lib/buildkit".to_owned())
		);
		assert!(!prepare_spec(Path::new("/s"), Path::new("/p")).privileged);
	}
}
