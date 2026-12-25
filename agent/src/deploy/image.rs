use super::{
	Ctx, DeploySpec, Event, HashSet, ImageSummary, KEEP_IMAGES, Phase, Podman, RegistryAuth,
	Source, Stream, StreamExt, log, mpsc, phase, railpack, source, warn,
};
use proto::names;

/// Where the code of a build comes from.
pub(crate) enum Code<'a> {
	/// `repo_url` at `git_ref`, or exactly `commit`.
	Git {
		repo_url: &'a str,
		git_ref: &'a str,
		commit: Option<&'a str>,
		auth: &'a proto::GitAuth,
	},
	/// The staged archive of `podkit up`, named by its SHA-256.
	Upload { path: &'a str, sha256: &'a str },
}

/// Fetches and builds a git or upload source; returns the image tag and, for git, the commit.
pub(super) async fn build_from_code(
	ctx: &Ctx,
	podman: &Podman,
	spec: &DeploySpec,
	tx: &mpsc::Sender<Event>,
) -> Result<(String, Option<String>), String> {
	let (code, build, options) = match &spec.source {
		Source::Git {
			repo_url,
			git_ref,
			commit,
			auth,
			build,
			options,
		} => (
			Code::Git {
				repo_url,
				git_ref,
				commit: commit.as_deref(),
				auth,
			},
			build,
			options,
		),
		Source::Upload {
			path,
			sha256,
			build,
			options,
		} => (Code::Upload { path, sha256 }, build, options),
		Source::Image { .. } => return Err("not a source to build".to_string()),
	};
	let git = matches!(code, Code::Git { .. });
	let (tag, commit_sha) =
		build_image_from(ctx, podman, &spec.service, (code, build), options, tx).await?;
	Ok((tag, git.then_some(commit_sha)))
}

/// Fetches `code` and builds it into `podkit-<service>:<short revision>`; returns the tag and
/// the revision (the commit, or the archive's SHA-256). Shared by a deploy and by a build on a
/// build server.
pub(crate) async fn build_image_from(
	ctx: &Ctx,
	podman: &Podman,
	service: &str,
	(code, build): (Code<'_>, &proto::Build),
	options: &proto::BuildOptions,
	tx: &mpsc::Sender<Event>,
) -> Result<(String, String), String> {
	let work_root = ctx.data_dir.join("work");
	let work = crate::work::create(&work_root)
		.await
		.map_err(|e| format!("cannot create workspace in {}: {e}", work_root.display()))?;

	phase(tx, Phase::Cloning).await?;
	let prepared = match code {
		Code::Git {
			repo_url,
			git_ref,
			commit,
			auth,
		} => {
			log(tx, Stream::System, format!("cloning {git_ref}")).await?;
			source::prepare(
				work.path(),
				&ctx.data_dir,
				repo_url,
				(git_ref, commit),
				auth,
				build,
				options.private_git_allowed(),
			)
			.await
		}
		Code::Upload { path, sha256 } => {
			log(tx, Stream::System, "unpacking the uploaded archive").await?;
			let archive = crate::bundle::staged(ctx, path)?;
			crate::bundle::touch(&archive);
			source::prepare_upload(work.path(), &archive, sha256, build).await
		}
	}
	.map_err(|e| e.to_string())?;
	let short = &prepared.commit_sha[..prepared.commit_sha.len().min(12)];
	log(tx, Stream::System, format!("source {short}")).await?;

	phase(tx, Phase::Building).await?;
	let tag = format!("{}{short}", names::image_prefix(service));
	if !options.cache {
		log(tx, Stream::System, "build cache is off for this app").await?;
	}
	if options.cpu_cores.is_some() || options.memory_bytes.is_some() {
		log(
			tx,
			Stream::System,
			format!(
				"build limits: {} CPU, {} memory",
				options
					.cpu_cores
					.map_or_else(|| "no".to_string(), |c| format!("{c}")),
				options
					.memory_bytes
					.map_or_else(|| "no".to_string(), |b| format!("{} MB", b / 1024 / 1024)),
			),
		)
		.await?;
	}
	if prepared.railpack {
		railpack::build(podman, work.path(), &prepared.src, &tag, options, tx).await?;
	} else {
		let build_output = podman
			.build_image(&tag, &prepared.dockerfile, &prepared.context_tar, options)
			.await
			.map_err(|e| format!("image build failed: {e}"))?;
		let mut build_output = std::pin::pin!(build_output);
		while let Some(chunk) = build_output.next().await {
			let chunk = chunk.map_err(|e| format!("image build failed: {e}"))?;
			for line in chunk.lines().map(str::trim_end).filter(|l| !l.is_empty()) {
				log(tx, Stream::Stdout, line).await?;
			}
		}
	}
	if let Some(max) = options.cache_max_bytes {
		match crate::build_cache::prune(podman, max).await {
			Ok(pruned) if pruned.removed > 0 => {
				log(
					tx,
					Stream::System,
					format!(
						"build cache pruned: {} layers, {} MB freed",
						pruned.removed,
						pruned.freed_bytes / 1_000_000
					),
				)
				.await?;
			}
			Ok(_) => {}
			Err(e) => warn!(error = %e, "pruning the build cache failed"),
		}
	}
	Ok((tag, prepared.commit_sha.clone()))
}

/// Makes `reference` available locally and returns the reference to run and
/// record. After a pull that is the immutable `repo@sha256:...` form when
/// podman reports one, so a later rollback runs the bytes that were
/// deployed even if the tag has moved since.
pub(super) async fn use_image(
	podman: &Podman,
	reference: &str,
	pull: bool,
	auth: Option<&RegistryAuth>,
	tx: &mpsc::Sender<Event>,
) -> Result<String, String> {
	if pull {
		log(tx, Stream::System, format!("pulling {reference}")).await?;
		let mut seen = HashSet::new();
		let mut progress = std::pin::pin!(podman.pull_image_as(reference, auth));
		while let Some(info) = progress.next().await {
			let info = info.map_err(|e| format!("image pull failed: {e}"))?;
			// Progress ticks repeat one status string; log each string once.
			if let Some(status) = info.status
				&& seen.insert(status.clone())
			{
				log(tx, Stream::System, status).await?;
			}
		}
		let digest = podman
			.inspect_image(reference)
			.await
			.ok()
			.flatten()
			.and_then(|i| i.repo_digests)
			.and_then(|d| d.into_iter().next());
		return Ok(digest.unwrap_or_else(|| reference.to_string()));
	}
	match podman.inspect_image(reference).await {
		Ok(Some(_)) => Ok(reference.to_string()),
		Ok(None) => Err(format!("image {reference} no longer exists on this server")),
		Err(e) => Err(format!("image inspect failed: {e}")),
	}
}

/// Removes old images of the service, keeping the newest [`KEEP_IMAGES`] and
/// every image a container still uses. Errors are only logged.
pub(super) async fn prune_images(podman: &Podman, service: &str) {
	let (images, containers) = match tokio::join!(podman.service_images(service), podman.list("")) {
		(Ok(images), Ok(containers)) => (images, containers),
		(Err(e), _) | (_, Err(e)) => {
			warn!(service, error = %e, "listing images for pruning failed");
			return;
		}
	};
	let used: HashSet<String> = containers
		.iter()
		.filter_map(|c| c.image_id.as_deref())
		.map(|id| strip_digest_prefix(id).to_string())
		.collect();
	for tag in prune_candidates(&images, &used, service) {
		if let Err(e) = podman.remove_image(&tag).await {
			warn!(image = %tag, error = %e, "image prune failed");
		}
	}
}

fn strip_digest_prefix(id: &str) -> &str {
	id.strip_prefix("sha256:").unwrap_or(id)
}

/// Tags to remove from `images` (newest first): everything past the first
/// [`KEEP_IMAGES`] whose id no container uses.
pub(super) fn prune_candidates(
	images: &[ImageSummary],
	used: &HashSet<String>,
	service: &str,
) -> Vec<String> {
	let prefix = names::image_prefix(service);
	images
		.iter()
		.skip(KEEP_IMAGES)
		.filter(|image| !used.contains(strip_digest_prefix(&image.id)))
		.flat_map(|image| image.repo_tags.iter())
		.filter(|tag| tag.starts_with(&prefix))
		.cloned()
		.collect()
}
