use super::{
	BuildImageOptions, ContainerSpec, CreateImageInfo, CreateImageOptions, DockerCredentials,
	ExportImageOptions, HashMap, ImageInspect, ImageSummary, InspectImageOptions,
	ListImagesOptions, Path, Podman, PodmanError, RegistryAuth, RemoveImageOptions, Stream,
	StreamExt, stream,
};
use proto::names;

/// The CPU period the build's quota is measured against, in microseconds (the cgroup default).
const BUILD_CPU_PERIOD: i64 = 100_000;

/// The query of `POST /build` for one build: tag, Dockerfile and what `build` allows.
///
/// A cap goes to Podman's Docker-compatible build endpoint as `memory`, `memswap`,
/// `cpuperiod` and `cpuquota` (the query parameters of `ImageBuild` in
/// <https://docs.podman.io/en/latest/_static/api.html#tag/images/operation/ImageBuildLibpod>).
/// Swap is the same size as memory, i.e. none on top of it.
#[must_use]
#[allow(
	clippy::cast_possible_truncation,
	reason = "the quota is a positive float far below i64::MAX"
)]
pub fn build_query(tag: &str, dockerfile: &str, build: &proto::BuildOptions) -> BuildImageOptions {
	let memory = build.memory_bytes.filter(|b| *b > 0);
	let cpuquota = build
		.cpu_cores
		.filter(|c| *c > 0.0)
		.map(|c| (c * BUILD_CPU_PERIOD as f64).round().max(1000.0) as i64);
	BuildImageOptions {
		dockerfile: dockerfile.to_string(),
		t: Some(tag.to_string()),
		rm: true,
		forcerm: true,
		nocache: !build.cache,
		memory,
		memswap: memory,
		cpuperiod: cpuquota.map(|_| BUILD_CPU_PERIOD),
		cpuquota,
		..Default::default()
	}
}

/// The registry host of an image reference: the first path segment when it
/// looks like a host (has a `.` or `:`, or is `localhost`), else Docker Hub.
pub(super) fn registry_host(reference: &str) -> &str {
	match reference.split_once('/') {
		Some((first, _)) if first.contains('.') || first.contains(':') || first == "localhost" => {
			first
		}
		_ => "docker.io",
	}
}

/// Splits `registry:5000/img:tag` into `(image, Some(tag))`. Digest
/// references and untagged names keep the whole string; untagged names pull `latest`.
pub(super) fn split_reference(reference: &str) -> (String, Option<String>) {
	if reference.contains('@') {
		return (reference.to_string(), None);
	}
	match reference.rsplit_once(':') {
		Some((image, tag)) if !tag.contains('/') => (image.to_string(), Some(tag.to_string())),
		_ => (reference.to_string(), Some("latest".to_string())),
	}
}

impl Podman {
	/// Builds an image from the tar at `context_tar`, streamed from disk. Items
	/// are raw build output chunks; a build error ends the stream with `Err`.
	///
	/// # Errors
	/// The tar cannot be opened.
	pub async fn build_image(
		&self,
		tag: &str,
		dockerfile: &str,
		context_tar: &Path,
		build: &proto::BuildOptions,
	) -> Result<impl Stream<Item = Result<String, PodmanError>> + '_, PodmanError> {
		let file = tokio::fs::File::open(context_tar).await?;
		let body = bollard::body_try_stream(tokio_util::io::ReaderStream::new(file));
		let options = build_query(tag, dockerfile, build);
		Ok(self
			.docker
			.build_image(options, None, Some(body))
			.filter_map(|item| async move {
				match item {
					Ok(info) => match info.error_detail {
						Some(err) => Some(Err(PodmanError::Build(
							err.message
								.unwrap_or_else(|| "image build failed".to_string()),
						))),
						None => info.stream.map(Ok),
					},
					Err(e) => Some(Err(e.into())),
				}
			}))
	}

	/// The image as a tar archive (`podman save`), streamed as Podman produces it. The stream
	/// owns its connection, so it can outlive the caller; dropping it stops the export.
	pub fn export_image_owned(
		&self,
		reference: String,
	) -> impl Stream<Item = Result<bytes::Bytes, PodmanError>> + Send + 'static {
		let docker = self.docker.clone();
		let (tx, rx) = tokio::sync::mpsc::channel(4);
		tokio::spawn(async move {
			let mut chunks =
				std::pin::pin!(docker.export_image(&reference, None::<ExportImageOptions>));
			while let Some(chunk) = chunks.next().await {
				if tx.send(chunk.map_err(PodmanError::from)).await.is_err() {
					break;
				}
			}
		});
		stream::unfold(rx, |mut rx| async move {
			rx.recv().await.map(|item| (item, rx))
		})
	}

	/// Loads an image archive (`podman load`) from a stream of its bytes.
	///
	/// # Errors
	/// The archive is not an image, or the stream fails halfway.
	pub async fn import_image<S, E>(&self, archive: S) -> Result<(), PodmanError>
	where
		S: Stream<Item = Result<bytes::Bytes, E>> + Send + 'static,
		E: Into<Box<dyn std::error::Error + Send + Sync>> + 'static,
	{
		let mut loaded = std::pin::pin!(self.docker.import_image_stream(
			bollard::query_parameters::ImportImageOptions::default(),
			archive,
			None,
		));
		while let Some(item) = loaded.next().await {
			item?;
		}
		Ok(())
	}

	/// Every image, intermediate layers included.
	///
	/// # Errors
	/// Podman is unreachable.
	pub async fn all_images(&self) -> Result<Vec<ImageSummary>, PodmanError> {
		Ok(self
			.docker
			.list_images(Some(ListImagesOptions {
				all: true,
				..Default::default()
			}))
			.await?)
	}

	/// Pulls an image, streaming Podman's progress records.
	pub fn pull_image(
		&self,
		reference: &str,
	) -> impl Stream<Item = Result<CreateImageInfo, PodmanError>> + '_ {
		self.pull_image_as(reference, None)
	}

	/// Pulls `image` unless this server has it, for a job that says nothing while it pulls.
	///
	/// # Errors
	/// A message saying whether the check or the pull failed.
	pub(crate) async fn pull_if_missing(&self, image: &str) -> Result<(), String> {
		if self
			.inspect_image(image)
			.await
			.map_err(|e| format!("image check failed: {e}"))?
			.is_some()
		{
			return Ok(());
		}
		let mut pull = std::pin::pin!(self.pull_image(image));
		while let Some(item) = pull.next().await {
			item.map_err(|e| format!("image pull failed: {e}"))?;
		}
		Ok(())
	}

	/// [`Self::pull_image`] with registry credentials, for private images.
	pub fn pull_image_as(
		&self,
		reference: &str,
		auth: Option<&RegistryAuth>,
	) -> impl Stream<Item = Result<CreateImageInfo, PodmanError>> + '_ {
		let (from_image, tag) = split_reference(reference);
		let credentials = auth.map(|a| DockerCredentials {
			username: Some(a.username.clone()),
			password: Some(a.password.clone()),
			serveraddress: Some(
				a.server
					.clone()
					.unwrap_or_else(|| registry_host(reference).to_string()),
			),
			..Default::default()
		});
		self.docker
			.create_image(
				Some(CreateImageOptions {
					from_image: Some(from_image),
					tag,
					..Default::default()
				}),
				None,
				credentials,
			)
			.map(|item| item.map_err(PodmanError::from))
	}

	/// Inspects an image; `None` when it does not exist.
	///
	/// # Errors
	/// Podman is unreachable.
	pub async fn inspect_image(
		&self,
		reference: &str,
	) -> Result<Option<ImageInspect>, PodmanError> {
		match self
			.docker
			.inspect_image(reference, None::<InspectImageOptions>)
			.await
		{
			Ok(image) => Ok(Some(image)),
			Err(bollard::errors::Error::DockerResponseServerError {
				status_code: 404, ..
			}) => Ok(None),
			Err(e) => Err(e.into()),
		}
	}

	/// Images tagged `podkit-{service}:*`, newest first.
	///
	/// # Errors
	/// Podman is unreachable.
	pub async fn service_images(&self, service: &str) -> Result<Vec<ImageSummary>, PodmanError> {
		let prefix = names::image_prefix(service);
		let filters = HashMap::from([("reference".to_string(), vec![format!("{prefix}*")])]);
		let mut images: Vec<ImageSummary> = self
			.docker
			.list_images(Some(ListImagesOptions {
				filters: Some(filters),
				..Default::default()
			}))
			.await?
			.into_iter()
			.filter(|i| i.repo_tags.iter().any(|t| names::is_image_of(t, service)))
			.collect();
		images.sort_by_key(|i| std::cmp::Reverse(i.created));
		Ok(images)
	}

	/// Removes an image reference (tag or id); a missing image is fine.
	///
	/// # Errors
	/// Podman rejects the removal, e.g. because a container uses the image.
	pub async fn remove_image(&self, reference: &str) -> Result<(), PodmanError> {
		match self
			.docker
			.remove_image(reference, None::<RemoveImageOptions>, None)
			.await
		{
			Ok(_)
			| Err(bollard::errors::Error::DockerResponseServerError {
				status_code: 404, ..
			}) => Ok(()),
			Err(e) => Err(e.into()),
		}
	}

	/// Refuses a container whose image carries labels in a reserved namespace that the spec does
	/// not set itself; see [`crate::labels`]. Returns what the create call must name as the image:
	/// the id this inspect saw, so a tag that moves between the check and the create cannot swap
	/// in an image that was never checked. An image Podman does not have keeps its name, and the
	/// create call fails on it.
	pub(crate) async fn checked_image(&self, spec: &ContainerSpec) -> Result<String, PodmanError> {
		let Some(image) = self.inspect_image(&spec.image).await? else {
			return Ok(spec.image.clone());
		};
		let labels = image.config.and_then(|c| c.labels).unwrap_or_default();
		let egress = spec.egress.is_some().then_some("podkit.egress");
		let own: Vec<&str> = spec
			.labels
			.iter()
			.chain(&spec.options.labels)
			.map(|(k, _)| k.as_str())
			.chain(egress)
			.collect();
		let keys = crate::labels::unsafe_image_keys(labels.keys(), &own);
		if !keys.is_empty() {
			return Err(PodmanError::Invalid(crate::labels::refusal(
				&spec.image,
				&keys,
			)));
		}
		Ok(image.id.unwrap_or_else(|| spec.image.clone()))
	}
}
