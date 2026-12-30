//! Application use cases shared by the JSON API and the web UI: authorize,
//! then scope, then validate, then touch the database or the agent.
//!
//! Nothing here hands out the encrypted credentials: callers get an
//! [`ApplicationView`], which only says whether one is stored.

use axum::http::Method;
use sqlx::PgPool;

use super::{
	Application, ApplicationUpdate, BuildStrategy, NewApplication, RegistryChoice, SLUG_CONSTRAINT,
	SourceKind, StoredRegistryAuth, public_hostname,
};
use crate::audit::{self, Diff, Target};
use crate::auth::permission::{Action, Resource, authorize};
use crate::change::Change;
use crate::deployments::{self, DeploymentStatus};
use crate::error::{AppResult, ServerError};
use crate::git_providers::service as git_service;
use crate::ids::{
	ApplicationId, EnvironmentId, GitProviderId, ProjectId, RegistryId, ServerId, SshKeyId, TeamId,
	UserId,
};
use crate::jobs::LockKey;
use crate::registries;
use crate::servers::Server;
use crate::ssh_keys::service::{self as ssh_key_service, KeyChoice};
use crate::state::AppState;
use crate::uploads::store::Upload;
use crate::{db, environments, scope, servers, validate, volumes};

const MAX_NAME_LEN: usize = 60;
/// The width of the `git_ref` and `dockerfile_path` columns.
const MAX_PATH_LEN: usize = 255;

/// An application as callers may see it. Carries no secrets.
#[derive(Debug, Clone)]
pub struct ApplicationView {
	pub id: ApplicationId,
	pub project_id: ProjectId,
	pub environment_id: EnvironmentId,
	pub server_id: ServerId,
	pub server_name: String,
	pub name: String,
	pub slug: String,
	/// `None` for image applications.
	pub repo_url: Option<String>,
	pub source_kind: SourceKind,
	/// `None` for git applications.
	pub image: Option<String>,
	pub git_ref: String,
	pub build_strategy: BuildStrategy,
	pub dockerfile_path: String,
	pub container_port: i32,
	pub memory_limit_mb: Option<i32>,
	pub cpu_limit: Option<f32>,
	/// The generated public hostname.
	pub url: String,
	pub has_deploy_key: bool,
	/// The vault key used as the deploy key.
	pub deploy_key_id: Option<SshKeyId>,
	pub has_git_token: bool,
	/// The git provider the repository is cloned through, and the repository there.
	pub git_provider_id: Option<GitProviderId>,
	pub git_repo: Option<String>,
	/// Whether registry credentials are stored (their contents never leave
	/// the server).
	pub has_registry_auth: bool,
	/// The saved registry the image is pulled with.
	pub registry_id: Option<RegistryId>,
	/// Status of the newest deployment. Filled in by [`get`] only.
	pub latest: Option<DeploymentStatus>,
	/// The newest archive `podkit up` sent. Filled in by [`get`] only.
	pub upload: Option<Upload>,
}

impl ApplicationView {
	pub(crate) fn new(
		app: &Application,
		server: &Server,
		latest: Option<DeploymentStatus>,
	) -> Self {
		Self {
			id: app.id,
			project_id: app.project_id,
			environment_id: app.environment_id,
			server_id: app.server_id,
			server_name: server.name.clone(),
			name: app.name.clone(),
			slug: app.slug.clone(),
			repo_url: app.repo_url.clone(),
			source_kind: app.source_kind,
			image: app.image.clone(),
			git_ref: app.git_ref.clone(),
			build_strategy: app.build_strategy,
			dockerfile_path: app.dockerfile_path.clone(),
			container_port: app.container_port,
			memory_limit_mb: app.memory_limit_mb,
			cpu_limit: app.cpu_limit,
			url: public_hostname(&app.slug, server),
			has_deploy_key: app.deploy_key_id.is_some(),
			deploy_key_id: app.deploy_key_id,
			has_git_token: app.git_token.is_some(),
			has_registry_auth: app.registry_auth.is_some() || app.registry_id.is_some(),
			registry_id: app.registry_id,
			git_provider_id: app.git_provider_id,
			git_repo: app.git_repo.clone(),
			latest,
			upload: None,
		}
	}
}

/// What a create or an update sets. Either `repo_url` (git) or `image` is
/// set, never both. `deploy_key`, `git_token` and the registry credentials
/// are write-only: on update, `None` or empty keeps the stored value.
#[derive(Debug, Clone)]
pub struct AppInput {
	pub name: String,
	pub slug: String,
	/// Empty for image applications.
	pub repo_url: String,
	/// Registry reference; `None` or empty for git applications.
	pub image: Option<String>,
	pub registry_username: Option<String>,
	pub registry_password: Option<String>,
	/// A saved registry to pull with: `None` leaves it as it is (on update), `Some(None)`
	/// clears it, `Some(Some(id))` uses that one.
	pub registry: Change<RegistryId>,
	pub git_ref: String,
	/// A pasted SSH private key, imported into the vault under the application's name.
	pub deploy_key: Option<String>,
	/// A key from the vault.
	pub deploy_key_id: Option<SshKeyId>,
	/// A new Ed25519 key, made for this application.
	pub generate_deploy_key: bool,
	pub git_token: Option<String>,
	pub build_strategy: String,
	pub dockerfile_path: String,
	pub container_port: i32,
	pub memory_limit_mb: Option<i32>,
	pub cpu_limit: Option<f64>,
	/// Create only: the environment to put the application in. The project's first
	/// environment when `None`; ignored by update.
	pub environment_id: Option<EnvironmentId>,
	/// Create only: clone `git_repo` through this git provider. Then `repo_url`, the deploy
	/// key and the token must be empty: the provider supplies all three.
	pub git_provider_id: Option<GitProviderId>,
	/// `owner/name` at the provider.
	pub git_repo: String,
	/// The source is what `podkit up` sends: no repository, image or credential.
	pub upload: bool,
}

/// A freshly created application and the only copy of its webhook secret.
pub struct Created {
	pub app: ApplicationView,
	/// `None` for an application that has no webhook.
	pub webhook_secret: Option<String>,
	/// Set when the push webhook of a provider application is not in place: why, and what to do.
	pub notice: Option<String>,
}

/// The validated source half of an [`AppInput`].
enum ResolvedSource {
	Git {
		repo_url: String,
	},
	Image {
		image: String,
		/// `(username, password)` when both were given.
		registry: Option<(String, String)>,
	},
	Upload,
}

impl ResolvedSource {
	fn kind(&self) -> SourceKind {
		match self {
			Self::Git { .. } => SourceKind::Git,
			Self::Image { .. } => SourceKind::Image,
			Self::Upload => SourceKind::Upload,
		}
	}
}

impl AppInput {
	/// Whether any deploy key was asked for: a vault key, a pasted one, or a new one.
	fn has_key(&self) -> bool {
		self.deploy_key_id.is_some()
			|| self.generate_deploy_key
			|| given(self.deploy_key.as_deref()).is_some()
	}

	fn key_choice(&self) -> AppResult<Option<KeyChoice>> {
		KeyChoice::from_request(
			self.deploy_key_id,
			self.deploy_key.clone(),
			self.generate_deploy_key,
		)
	}
}

/// The source of an application that clones through a provider: the provider supplies the
/// URL and the credential, so none may be given as well.
fn provider_source(body: &AppInput, repo_url: String) -> AppResult<ResolvedSource> {
	if body.upload
		|| body.has_key()
		|| given(body.git_token.as_deref()).is_some()
		|| given(body.image.as_deref()).is_some()
		|| given(body.registry_username.as_deref()).is_some()
		|| given(body.registry_password.as_deref()).is_some()
	{
		return Err(ServerError::Validation(
			"An application that clones through a git provider takes no deploy key, token or image."
				.to_owned(),
		));
	}
	if !validate::rel_path(&body.dockerfile_path) {
		return Err(ServerError::Validation(
			"invalid dockerfile_path".to_string(),
		));
	}
	Ok(ResolvedSource::Git { repo_url })
}

fn given(v: Option<&str>) -> Option<&str> {
	v.map(str::trim).filter(|v| !v.is_empty())
}

/// The source of an application `podkit up` sends: nothing else may be given.
fn upload_source(body: &AppInput) -> AppResult<ResolvedSource> {
	if body.has_key()
		|| !body.repo_url.is_empty()
		|| given(body.git_token.as_deref()).is_some()
		|| given(body.image.as_deref()).is_some()
		|| given(body.registry_username.as_deref()).is_some()
		|| given(body.registry_password.as_deref()).is_some()
	{
		return Err(ServerError::Validation(
			"An application deployed with `podkit up` takes no repository, image, key, token or login."
				.to_owned(),
		));
	}
	if !validate::rel_path(&body.dockerfile_path) {
		return Err(ServerError::Validation(
			"invalid dockerfile_path".to_string(),
		));
	}
	Ok(ResolvedSource::Upload)
}

/// Picks and validates the source: exactly one of `repo_url` and `image`,
/// the same one the application already has on update, with only the
/// credentials that fit it.
fn resolve_source(body: &AppInput, existing: Option<SourceKind>) -> AppResult<ResolvedSource> {
	if body.upload || existing == Some(SourceKind::Upload) {
		if existing.is_some_and(|kind| kind != SourceKind::Upload) {
			return Err(ServerError::Validation(
				"an application's source type cannot be changed".to_string(),
			));
		}
		return upload_source(body);
	}
	let repo_url = body.repo_url.as_str();
	let image = given(body.image.as_deref());
	let resolved = match (repo_url.is_empty(), image) {
		(false, Some(_)) => {
			return Err(ServerError::Validation(
				"set either repo_url or image, not both".to_string(),
			));
		}
		(true, None) => {
			return Err(ServerError::Validation(
				"repo_url or image is required".to_string(),
			));
		}
		(false, None) => {
			validate_source(
				repo_url,
				&body.dockerfile_path,
				body.has_key(),
				body.git_token.as_deref(),
			)?;
			if given(body.registry_username.as_deref()).is_some()
				|| given(body.registry_password.as_deref()).is_some()
			{
				return Err(ServerError::Validation(
					"registry credentials only apply to image applications".to_string(),
				));
			}
			ResolvedSource::Git {
				repo_url: repo_url.to_owned(),
			}
		}
		(true, Some(image)) => {
			if !validate::image_ref(image) {
				return Err(ServerError::Validation(
					"invalid image reference".to_string(),
				));
			}
			if body.has_key() || given(body.git_token.as_deref()).is_some() {
				return Err(ServerError::Validation(
					"deploy_key and git_token only apply to git applications".to_string(),
				));
			}
			let registry = match (
				given(body.registry_username.as_deref()),
				body.registry_password.as_deref().filter(|p| !p.is_empty()),
			) {
				(Some(user), Some(password)) => Some((user.to_owned(), password.to_owned())),
				(None, None) => None,
				_ => {
					return Err(ServerError::Validation(
						"registry_username and registry_password go together".to_string(),
					));
				}
			};
			ResolvedSource::Image {
				image: image.to_owned(),
				registry,
			}
		}
	};
	if existing.is_some_and(|kind| kind != resolved.kind()) {
		return Err(ServerError::Validation(
			"an application's source type cannot be changed".to_string(),
		));
	}
	Ok(resolved)
}

/// Checks the repo URL, Dockerfile path, and that each credential matches
/// the URL scheme: deploy keys are SSH-only, tokens are HTTPS-only.
fn validate_source(
	repo_url: &str,
	dockerfile_path: &str,
	deploy_key: bool,
	git_token: Option<&str>,
) -> AppResult<()> {
	if !validate::repo_url(repo_url) {
		return Err(ServerError::Validation("invalid repo_url".to_string()));
	}
	if !validate::rel_path(dockerfile_path) {
		return Err(ServerError::Validation(
			"invalid dockerfile_path".to_string(),
		));
	}
	let https = repo_url.starts_with("https://");
	if deploy_key && https {
		return Err(ServerError::Validation(
			"deploy_key requires an ssh:// or scp-form repo_url, use git_token for https://"
				.to_string(),
		));
	}
	if git_token.is_some_and(|t| !t.is_empty()) && !https {
		return Err(ServerError::Validation(
			"git_token requires an https:// repo_url, use deploy_key for ssh".to_string(),
		));
	}
	Ok(())
}

/// A memory limit is at least 1 MB and a CPU limit more than 0 and finite, or absent. The same
/// bounds apply to a database's limits.
///
/// # Errors
/// [`ServerError::Validation`] saying which.
pub fn validate_limits(memory_mb: Option<i32>, cpu: Option<f64>) -> AppResult<()> {
	if memory_mb.is_some_and(|m| m < 1) {
		return Err(ServerError::Validation(
			"Memory limit must be at least 1 MB.".to_owned(),
		));
	}
	if memory_mb.is_some_and(|m| i64::from(m) * 1024 * 1024 > crate::quotas::guard::MAX_LIMIT_BYTES)
	{
		return Err(ServerError::Validation(
			"Memory limit must be at most 1 PiB.".to_owned(),
		));
	}
	if cpu.is_some_and(|c| !c.is_finite() || !proto::cpu_meets_floor(c)) {
		return Err(ServerError::Validation(format!(
			"CPU limit must be at least {} core.",
			proto::MIN_CPU_CORES
		)));
	}
	if cpu.is_some_and(|c| c > proto::MAX_CPU_CORES) {
		return Err(ServerError::Validation(format!(
			"CPU limit must be at most {} cores.",
			proto::MAX_CPU_CORES
		)));
	}
	Ok(())
}

fn validate_basics(body: &AppInput) -> AppResult<()> {
	let (name, slug) = (&body.name, &body.slug);
	if !(1..=65535).contains(&body.container_port) {
		return Err(ServerError::Validation(
			"Container port must be between 1 and 65535.".to_owned(),
		));
	}
	validate_limits(body.memory_limit_mb, body.cpu_limit)?;
	validate::text("Name", name.trim(), MAX_NAME_LEN)?;
	// Empty stays accepted: an image application has neither.
	for (label, value) in [
		("git_ref", &body.git_ref),
		("dockerfile_path", &body.dockerfile_path),
	] {
		if !value.is_empty() {
			validate::text(label, value, MAX_PATH_LEN)?;
		}
	}
	if !validate::slug(slug) {
		return Err(ServerError::Validation(
			"Slug must be 1 to 60 lowercase letters, digits or hyphens, and not start or end with a hyphen."
				.to_owned(),
		));
	}
	Ok(())
}

/// Encrypts a write-only credential; `None` and empty both mean "not provided".
fn seal(state: &AppState, value: Option<&str>, what: &str) -> AppResult<Option<Vec<u8>>> {
	value
		.filter(|v| !v.is_empty())
		.map(|v| state.secrets.encrypt(v))
		.transpose()
		.map_err(|e| ServerError::Validation(format!("failed to encrypt {what}: {e}")))
}

/// Splits a validated source into the columns it fills. Registry
/// credentials are sealed as JSON; `None` keeps the stored ones on update.
#[allow(clippy::type_complexity)]
fn split_source(
	state: &AppState,
	source: ResolvedSource,
) -> AppResult<(Option<String>, Option<String>, Option<Vec<u8>>)> {
	match source {
		ResolvedSource::Git { repo_url } => Ok((Some(repo_url), None, None)),
		ResolvedSource::Upload => Ok((None, None, None)),
		ResolvedSource::Image { image, registry } => {
			let sealed = registry
				.map(|(username, password)| {
					let json = serde_json::to_string(&StoredRegistryAuth { username, password })
						.map_err(|e| {
							ServerError::Validation(format!("failed to encode registry auth: {e}"))
						})?;
					state.secrets.encrypt(&json).map_err(|e| {
						ServerError::Validation(format!("failed to encrypt registry auth: {e}"))
					})
				})
				.transpose()?;
			Ok((None, Some(image), sealed))
		}
	}
}

/// What the policy rules see of where an application comes from.
fn source_facts<'a>(
	repo_url: Option<&'a str>,
	image: Option<&'a str>,
) -> Vec<crate::policies::Fact<'a>> {
	repo_url
		.map(crate::policies::Fact::GitRepo)
		.into_iter()
		.chain(image.map(crate::policies::Fact::Image))
		.collect()
}

#[allow(clippy::cast_possible_truncation)]
fn cpu_to_f32(cpu: Option<f64>) -> Option<f32> {
	cpu.map(|c| c as f32)
}

/// Settles which saved registry the application pulls with after this input. A saved
/// registry must be the team's own and the one the image comes from, so its login is never
/// sent to another host; an inline login replaces a saved registry.
async fn choose_registry(
	db: &PgPool,
	team: TeamId,
	body: &AppInput,
	image: Option<&str>,
	existing: Option<&Application>,
) -> AppResult<RegistryChoice> {
	let inline = given(body.registry_username.as_deref()).is_some()
		|| given(body.registry_password.as_deref()).is_some();
	match (body.registry, image) {
		(Change::Set(_), None) => Err(ServerError::Validation(
			"a registry only applies to image applications".to_string(),
		)),
		(Change::Set(_), _) if inline => Err(ServerError::Validation(
			"pick a saved registry or enter a login, not both".to_string(),
		)),
		(Change::Set(id), Some(image)) => {
			registries::service::pick_for_image(db, team, id, image).await?;
			Ok(RegistryChoice::Use(id))
		}
		(Change::Clear, _) => Ok(RegistryChoice::Clear),
		(Change::Keep, _) if inline => Ok(RegistryChoice::Clear),
		(Change::Keep, Some(image)) => {
			if let Some(id) = existing.and_then(|a| a.registry_id) {
				registries::service::pick_for_image(db, team, id, image).await?;
			}
			Ok(RegistryChoice::Keep)
		}
		(Change::Keep, None) => Ok(RegistryChoice::Keep),
	}
}

fn slug_conflict(e: sqlx::Error) -> ServerError {
	if db::is_unique_violation(&e, SLUG_CONSTRAINT) {
		ServerError::ApplicationSlugTaken
	} else {
		e.into()
	}
}

/// The servers the team may place on (its own and lent ones, not draining), for the create form's
/// server select; needs `create application`.
pub async fn servers_for_create(db: &PgPool, user: UserId, team: TeamId) -> AppResult<Vec<Server>> {
	authorize(db, user, team, Action::Create, Resource::Application).await?;
	crate::moves::open_servers(db, servers::list_placeable(db, team).await?).await
}

/// Creates an application under a project, deployed to one of the team's
/// own servers. Caller must hold `create application` on the team; both the
/// project and the target server must belong to that same team.
#[allow(
	clippy::too_many_lines,
	reason = "the merged cards each added a step; one flow reads better unsplit"
)]
pub async fn create(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	place: impl Into<crate::placement::Where>,
	mut body: AppInput,
) -> AppResult<Created> {
	authorize(&s.db, user, team, Action::Create, Resource::Application).await?;
	scope::project(&s.db, team, project).await?;
	let environment =
		environments::service::resolve(&s.db, team, project, body.environment_id).await?;
	validate_basics(&body)?;
	crate::quotas::required::required(&s.db, team)
		.await?
		.fill(&mut body.memory_limit_mb, &mut body.cpu_limit);
	let placed = crate::placement::service::resolve(
		&s.db,
		team,
		environment,
		place.into(),
		crate::placement::service::need(body.memory_limit_mb, body.cpu_limit),
	)
	.await?;
	let server = placed.server.clone();
	let quota_needs = crate::quotas::service::reserved(
		crate::quotas::QuotaKind::Applications,
		body.memory_limit_mb,
		body.cpu_limit,
		false,
	);
	crate::quotas::service::check_create(s, team, "application", &quota_needs).await?;
	let (source, provider) = match body.git_provider_id {
		Some(id) => {
			if !body.repo_url.trim().is_empty() {
				return Err(ServerError::Validation(
					"Set either a git provider or a repo_url, not both.".to_owned(),
				));
			}
			let resolved = git_service::resolve_repo(s, user, team, id, &body.git_repo).await?;
			(
				provider_source(&body, resolved.repo_url.clone())?,
				Some(resolved),
			)
		}
		None => (resolve_source(&body, None)?, None),
	};
	let key = match body.key_choice()? {
		Some(choice) => Some(
			ssh_key_service::resolve(
				s,
				user,
				team,
				choice,
				&format!("Deploy key for {}", body.name.trim()),
			)
			.await?,
		),
		None => None,
	};
	let git_token = seal(s, body.git_token.as_deref(), "git token")?;
	let source_kind = source.kind();
	let (repo_url, image, registry_auth) = split_source(s, source)?;
	let registry = choose_registry(&s.db, team, &body, image.as_deref(), None).await?;
	let cleared = crate::policies::check(
		&s.db,
		team,
		None,
		&source_facts(repo_url.as_deref(), image.as_deref()),
	)
	.await?;

	let webhook_secret_plain = crypto::generate_token(24);
	let webhook_secret = s
		.secrets
		.encrypt(&webhook_secret_plain)
		.map_err(|e| ServerError::Validation(format!("failed to encrypt webhook secret: {e}")))?;

	let app: AppResult<_> = async {
		let mut tx = s.db.begin().await?;
		crate::teams::hold(&mut tx, team).await?;
		crate::quotas::service::lock_and_check(s, &mut tx, team, &quota_needs).await?;
		let app = super::insert(
			&mut *tx,
			NewApplication {
				cleared,
				id: ApplicationId::generate(),
				project_id: project,
				environment_id: environment,
				server_id: server.id,
				name: body.name.trim().to_owned(),
				slug: body.slug,
				source_kind,
				repo_url,
				image,
				registry_auth,
				registry_id: match registry {
					RegistryChoice::Use(id) => Some(id),
					_ => None,
				},
				git_ref: body.git_ref,
				deploy_key_id: key.map(|k| k.id),
				git_token,
				build_strategy: BuildStrategy::parse(&body.build_strategy),
				dockerfile_path: body.dockerfile_path,
				container_port: body.container_port,
				webhook_secret: (source_kind != SourceKind::Upload).then_some(webhook_secret),
				memory_limit_mb: body.memory_limit_mb,
				cpu_limit: cpu_to_f32(body.cpu_limit),
				git_provider_id: provider.as_ref().map(|p| p.provider),
				git_repo: provider.map(|p| p.repo),
			},
		)
		.await
		.map_err(slug_conflict)?;
		tx.commit().await?;
		Ok(app)
	}
	.await;
	let app = match app {
		Ok(app) => app,
		Err(e) => {
			if let Some(key) = key {
				ssh_key_service::discard(s, team, key).await;
			}
			return Err(e);
		}
	};

	crate::placement::service::remember(
		&s.db,
		crate::placement::service::Kind::Application,
		app.id.0,
		&placed,
	)
	.await?;
	let notice = if app.git_provider_id.is_some() {
		git_service::after_app_created(s, &app, &webhook_secret_plain)
			.await
			.notice()
	} else {
		None
	};
	audit::log(
		&s.db,
		user,
		team,
		"app.create",
		Target::new("application", app.id)
			.named(&app.slug)
			.in_project(project),
		Diff::new()
			.set("name", app.name.clone())
			.set("slug", app.slug.clone())
			.set("server_id", server.id.0)
			.set("source", app.source_kind.as_str())
			.set("image", app.image.clone())
			.set("repo_url", app.repo_url.as_deref().map(audit::scrub_url))
			.set("git_ref", app.git_ref.clone())
			.secret("webhook_secret"),
	)
	.await;
	Ok(Created {
		app: ApplicationView::new(&app, &server, None),
		webhook_secret: (app.webhook_secret.is_some()).then_some(webhook_secret_plain),
		notice,
	})
}

/// Lists applications of one environment of a project, the project's first
/// when `environment` is `None`; needs `read application`. The project (and
/// the environment, if given) must belong to the team. `latest` is not filled in.
pub async fn list(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	environment: Option<EnvironmentId>,
) -> AppResult<Vec<ApplicationView>> {
	authorize(db, user, team, Action::Read, Resource::Application).await?;
	scope::project(db, team, project).await?;
	let environment = environments::service::resolve(db, team, project, environment).await?;

	let apps = super::list_by_environment(db, environment).await?;
	let servers = servers::list_by_team(db, team).await?;
	apps.iter()
		.map(|app| {
			let server = servers
				.iter()
				.find(|s| s.id == app.server_id)
				.ok_or(ServerError::ServerNotFound)?;
			Ok(ApplicationView::new(app, server, None))
		})
		.collect()
}

/// One application, with the status of its newest deployment; needs
/// `read application`. One of another team or project is `ApplicationNotFound`.
pub async fn get(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: ApplicationId,
) -> AppResult<ApplicationView> {
	authorize(db, user, team, Action::Read, Resource::Application).await?;
	let app = scope::application(db, team, project, id).await?;
	let server = scope::resource_server(db, team, app.server_id).await?;
	let latest = deployments::list(db, app.id, None, 1)
		.await?
		.first()
		.map(|d| d.status);
	let mut view = ApplicationView::new(&app, &server, latest);
	if app.source_kind == SourceKind::Upload {
		view.upload = crate::uploads::store::latest(db, app.id).await?;
	}
	Ok(view)
}

/// Updates an application's configuration (everything set at creation
/// except the server, which is immutable). Takes effect on the *next*
/// deploy: a running container isn't touched. Needs `update application`.
#[allow(
	clippy::too_many_lines,
	reason = "the audit diff lists each field that can change"
)]
pub async fn update(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: ApplicationId,
	mut body: AppInput,
) -> AppResult<ApplicationView> {
	authorize(&s.db, user, team, Action::Update, Resource::Application).await?;
	let app = scope::application(&s.db, team, project, id).await?;
	let server = scope::resource_server(&s.db, team, app.server_id).await?;

	validate_basics(&body)?;
	crate::quotas::required::required(&s.db, team).await?.keep(
		"application",
		(app.memory_limit_mb, app.cpu_limit),
		&mut body.memory_limit_mb,
		&mut body.cpu_limit,
	)?;
	let copies = crate::replicas::config(&s.db, app.id)
		.await?
		.map_or(1, |c| i64::from(c.replicas));
	let quota_needs = crate::quotas::service::growth(
		(app.memory_limit_mb, app.cpu_limit.map(f64::from)),
		(body.memory_limit_mb, body.cpu_limit),
		copies,
	);
	crate::quotas::service::check_reserved(s, team, &quota_needs).await?;
	let source = if app.git_provider_id.is_some() {
		// The provider and repository are fixed; the form's URL is only a display of them.
		provider_source(&body, app.repo_url.clone().unwrap_or_default())?
	} else {
		resolve_source(&body, Some(app.source_kind))?
	};
	let key = match body.key_choice()? {
		Some(choice) => Some(
			ssh_key_service::resolve(
				s,
				user,
				team,
				choice,
				&format!("Deploy key for {}", body.name.trim()),
			)
			.await?,
		),
		None => None,
	};
	let git_token = seal(s, body.git_token.as_deref(), "git token")?;
	let (repo_url, image, registry_auth) = split_source(s, source)?;
	let registry = choose_registry(&s.db, team, &body, image.as_deref(), Some(&app)).await?;
	let cleared = crate::policies::check_change(
		&s.db,
		team,
		crate::policies::Resource::new(crate::policies::Kind::Application, app.id.0),
		&source_facts(app.repo_url.as_deref(), app.image.as_deref()),
		&source_facts(repo_url.as_deref(), image.as_deref()),
	)
	.await?;
	// The stored git token and registry login go to the server of the repository and of the
	// image: another server needs them typed again (net::destination).
	let drop_git_token = git_token.is_none()
		&& repo_url
			.as_deref()
			.zip(app.repo_url.as_deref())
			.is_some_and(|(new, old)| {
				crate::net::destination::moved(
					Some(&crate::net::destination::origin(old)),
					Some(&crate::net::destination::origin(new)),
				)
			});
	let drop_registry_login = registry_auth.is_none()
		&& image
			.as_deref()
			.zip(app.image.as_deref())
			.is_some_and(|(new, old)| {
				registries::service::image_host(new) != registries::service::image_host(old)
			});

	let updated: AppResult<_> = async {
		let mut tx = s.db.begin().await?;
		crate::teams::hold(&mut tx, team).await?;
		crate::quotas::service::lock_and_check(s, &mut tx, team, &quota_needs).await?;
		let updated = super::update(
			&mut *tx,
			app.id,
			ApplicationUpdate {
				cleared,
				name: body.name.trim().to_owned(),
				slug: body.slug,
				repo_url,
				image,
				registry_auth,
				registry,
				git_ref: body.git_ref,
				deploy_key_id: key.map(|k| k.id),
				git_token,
				build_strategy: BuildStrategy::parse(&body.build_strategy),
				dockerfile_path: body.dockerfile_path,
				container_port: body.container_port,
				memory_limit_mb: body.memory_limit_mb,
				cpu_limit: cpu_to_f32(body.cpu_limit),
			},
		)
		.await
		.map_err(slug_conflict)?;
		let updated = if drop_git_token || drop_registry_login {
			sqlx::query(
				"UPDATE applications SET git_token = CASE WHEN $2 THEN NULL ELSE git_token END,
					registry_auth = CASE WHEN $3 THEN NULL ELSE registry_auth END WHERE id = $1",
			)
			.bind(app.id)
			.bind(drop_git_token)
			.bind(drop_registry_login)
			.execute(&mut *tx)
			.await?;
			super::find_by_id(&mut *tx, app.id)
				.await?
				.unwrap_or(updated)
		} else {
			updated
		};
		tx.commit().await?;
		Ok(updated)
	}
	.await;
	let updated = match updated {
		Ok(updated) => updated,
		Err(e) => {
			if let Some(key) = key {
				ssh_key_service::discard(s, team, key).await;
			}
			return Err(e);
		}
	};

	audit::log(
		&s.db,
		user,
		team,
		"app.update",
		Target::new("application", updated.id)
			.named(&updated.slug)
			.in_project(project),
		Diff::new()
			.changed("name", app.name.clone(), updated.name.clone())
			.changed("slug", app.slug.clone(), updated.slug.clone())
			.changed("image", app.image.clone(), updated.image.clone())
			.changed(
				"repo_url",
				app.repo_url.as_deref().map(audit::scrub_url),
				updated.repo_url.as_deref().map(audit::scrub_url),
			)
			.changed("git_ref", app.git_ref.clone(), updated.git_ref.clone())
			.changed("container_port", app.container_port, updated.container_port)
			.changed(
				"dockerfile_path",
				app.dockerfile_path.clone(),
				updated.dockerfile_path.clone(),
			)
			.changed(
				"memory_limit_mb",
				app.memory_limit_mb,
				updated.memory_limit_mb,
			)
			.changed(
				"build_strategy",
				app.build_strategy.as_str(),
				updated.build_strategy.as_str(),
			)
			.changed(
				"deploy_key_id",
				app.deploy_key_id.map(|k| k.0),
				updated.deploy_key_id.map(|k| k.0),
			)
			.changed(
				"registry_id",
				app.registry_id.map(|k| k.0),
				updated.registry_id.map(|k| k.0),
			),
	)
	.await;
	Ok(ApplicationView::new(&updated, &server, None))
}

/// Replaces the webhook secret and returns the new one in plaintext: the only time it is
/// ever shown. Whatever used the old secret stops working at once. Needs `update
/// application`; another team's application is `ApplicationNotFound`.
pub async fn rotate_webhook_secret(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: ApplicationId,
) -> AppResult<String> {
	authorize(&s.db, user, team, Action::Update, Resource::Application).await?;
	let app = scope::application(&s.db, team, project, id).await?;
	if app.source_kind == SourceKind::Upload {
		return Err(ServerError::Validation(
			"An application deployed with `podkit up` has no webhook.".to_owned(),
		));
	}
	let plain = crypto::generate_token(24);
	let sealed = s
		.secrets
		.encrypt(&plain)
		.map_err(|e| ServerError::Validation(format!("failed to encrypt webhook secret: {e}")))?;
	super::set_webhook_secret(&s.db, app.id, &sealed).await?;
	audit::log(
		&s.db,
		user,
		team,
		"app.webhook_secret.rotate",
		Target::new("application", app.id)
			.named(&app.slug)
			.in_project(project),
		Diff::new().secret("webhook_secret"),
	)
	.await;
	Ok(plain)
}

/// What a delete did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removed {
	pub id: ApplicationId,
	/// Volumes made from this application that others still mount: they stay, standalone.
	pub kept_volumes: Vec<String>,
	/// The server whose containers and volumes were not removed, for a forced delete.
	pub left_on: Option<String>,
}

/// How long a delete that did not end keeps new deploys of the application out.
const DELETE_MARK_FOR: &str = "10 minutes";

/// Deletes an application; needs `delete application`. Deploys of it are refused from now on,
/// its queued and running ones are cancelled, then its containers and volumes on the server are
/// removed, and only then the row goes. A deploy that does not stop, or a server that does not
/// answer, refuses the delete with the reason and leaves the application as it was: a row
/// deleted over running containers could not be told from a new owner's of the same hostname,
/// and nothing would ever remove them.
///
/// `force` is the application's slug, typed. It deletes the row without removing the containers
/// when the server does not answer one call made now (see [`server_is_dead`]): its containers and
/// volumes are then left where they are, and the audit event and the answer say so. A server
/// that answers is asked as usual and `force` changes nothing.
///
/// # Errors
/// `Conflict` for a deploy that does not stop, a server that cannot remove the containers and a
/// delete already running; `Validation` for a `force` that is not the slug.
pub async fn remove(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: ApplicationId,
	force: Option<&str>,
) -> AppResult<Removed> {
	authorize(&s.db, user, team, Action::Delete, Resource::Application).await?;
	let app = scope::application(&s.db, team, project, id).await?;
	crate::mcp_servers::service::ensure_removable(&s.db, app.id).await?;
	// The rows of its previews go with it, and the copy and the environment each made would be
	// left behind: they have to be taken down first.
	let previews = crate::previews::count_for_application(&s.db, app.id).await?;
	if previews > 0 {
		return Err(previews_left(previews));
	}
	let left_on = forced_on_dead_server(
		s,
		team,
		app.server_id,
		force,
		&app.slug,
		"application's slug",
	)
	.await?;
	mark_deleting(s, app.id).await?;
	if let Err(e) = remove_all(s, team, &app, left_on.is_some()).await {
		volumes::release_owned(&s.db, app.id).await?;
		unmark_deleting(s, app.id).await;
		return Err(e);
	}
	let edge = crate::edge::edge_server(&s.db, &app).await.ok().flatten();
	let kept_volumes = match delete_row(s, app.id, left_on.is_some()).await {
		Ok(kept) => kept,
		Err(e) => {
			volumes::release_owned(&s.db, app.id).await?;
			unmark_deleting(s, app.id).await;
			return Err(e);
		}
	};
	if let Some(edge) = &edge {
		crate::edge::refresh(s, edge).await;
	}
	let mut diff = Diff::new()
		.set("name", app.name.clone())
		.set("slug", app.slug.clone());
	if let Some(server) = &left_on {
		diff = diff
			.set("containers_removed", false)
			.set("server", server.clone());
	}
	audit::log(
		&s.db,
		user,
		team,
		"app.delete",
		Target::new("application", app.id)
			.named(&app.slug)
			.in_project(project),
		diff,
	)
	.await;
	Ok(Removed {
		id: app.id,
		left_on,
		kept_volumes,
	})
}

fn previews_left(count: i64) -> ServerError {
	ServerError::Conflict(format!(
		"{count} preview(s) of this application are still up; remove them first"
	))
}

/// Deletes the row, unless a preview was opened since the first look. The row is locked first: a
/// preview's foreign key waits for that lock, so the count and the delete see the same previews
/// and none is cascaded away with its copy and its environment left behind.
pub(crate) async fn delete_row(
	s: &AppState,
	app: ApplicationId,
	left_behind: bool,
) -> AppResult<Vec<String>> {
	let mut tx = s.db.begin().await?;
	sqlx::query("SELECT id FROM applications WHERE id = $1 FOR UPDATE")
		.bind(app)
		.fetch_optional(&mut *tx)
		.await?;
	let previews = crate::previews::count_for_application(&mut *tx, app).await?;
	if previews > 0 {
		return Err(previews_left(previews));
	}
	let kept = volumes::drop_with_application(&mut tx, app, left_behind).await?;
	super::delete(&mut *tx, app).await?;
	tx.commit().await?;
	Ok(kept)
}

async fn remove_all(s: &AppState, team: TeamId, app: &Application, forced: bool) -> AppResult<()> {
	stop_deploys(s, app.id).await?;
	if !forced {
		remove_service(s, team, app).await?;
	}
	// A deploy queued just before the mark may have been enqueued after the first sweep.
	if stop_deploys(s, app.id).await? && !forced {
		remove_service(s, team, app).await?;
	}
	crate::tailscale::service::before_app_removed(s, team, app).await;
	git_service::before_app_removed(s, app).await;
	crate::cloudflare::service::before_app_removed(s, app).await;
	Ok(())
}

/// Takes the application for deletion: its row is locked, so a deploy being queued finishes
/// first, and marked, so the ones after it are refused (see `deployments::queue`).
async fn mark_deleting(s: &AppState, app: ApplicationId) -> AppResult<()> {
	let mut tx = s.db.begin().await?;
	sqlx::query("SELECT id FROM applications WHERE id = $1 FOR UPDATE")
		.bind(app)
		.fetch_optional(&mut *tx)
		.await?;
	let taken = sqlx::query(sqlx::AssertSqlSafe(format!(
		"UPDATE applications SET deleting_since = NOW()
		WHERE id = $1 AND (deleting_since IS NULL OR deleting_since < NOW() - INTERVAL '{DELETE_MARK_FOR}')"
	)))
	.bind(app)
	.execute(&mut *tx)
	.await?
	.rows_affected();
	tx.commit().await?;
	if taken == 0 {
		return Err(ServerError::Conflict(
			"This application is already being deleted.".to_owned(),
		));
	}
	Ok(())
}

async fn unmark_deleting(s: &AppState, app: ApplicationId) {
	if let Err(e) = sqlx::query("UPDATE applications SET deleting_since = NULL WHERE id = $1")
		.bind(app)
		.execute(&s.db)
		.await
	{
		tracing::warn!(application = app.0, "cannot lift the delete mark: {e}");
	}
}

/// Whether the server cannot be asked to remove an application's containers right now: it has no
/// agent yet, or the agent does not answer one bounded call made at this moment. What the
/// database says (`unreachable` after one missed check) is not enough: a server that flaps is
/// not dead, and leaving its containers behind would orphan them. Only then may a delete leave
/// them.
///
/// # Errors
/// Never fails; the signature keeps room for the callers' `?`.
pub async fn server_is_dead(s: &AppState, server: &Server) -> AppResult<bool> {
	Ok(s.agents.answering(s, server).await.is_none())
}

/// What a forced delete says it left on `server`.
pub(crate) fn left_behind(server: &str) -> String {
	format!("Containers on {server} were not removed; remove them there.")
}

/// What `?force=true&confirm=` asks of a delete: `typed` must be `expected` (named `what` in the
/// refusal), and the server must not answer at this moment. The name of the server the delete
/// then leaves behind, `None` for a delete that proceeds as usual: no force asked, or a server
/// that answers.
///
/// # Errors
/// [`ServerError::Validation`] when `typed` is not `expected`.
pub(crate) async fn forced_on_dead_server(
	s: &AppState,
	team: TeamId,
	server: crate::ids::ServerId,
	force: Option<&str>,
	expected: &str,
	what: &str,
) -> AppResult<Option<String>> {
	let Some(typed) = force else {
		return Ok(None);
	};
	if typed != expected {
		return Err(ServerError::Validation(format!(
			"force must be the {what}, typed exactly."
		)));
	}
	let server = scope::resource_server(&s.db, team, server).await?;
	Ok(server_is_dead(s, &server).await?.then_some(server.name))
}

/// How long a delete waits for a cancelled deploy to let go of the application.
const DEPLOY_STOP_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Cancels the application's queued and running deploys and waits for the running ones to end:
/// a deploy that outlived the delete would start a container nothing owns. Whether there were any.
async fn stop_deploys(s: &AppState, app: ApplicationId) -> AppResult<bool> {
	let lock = LockKey::App(app).to_string();
	let active: Vec<crate::ids::JobId> = sqlx::query_scalar(
		"SELECT id FROM jobs WHERE lock_key = $1 AND kind = 'deploy' AND status IN ('queued', 'running')",
	)
	.bind(&lock)
	.fetch_all(&s.db)
	.await?;
	for job in &active {
		crate::jobs::worker::cancel(s, *job).await?;
	}
	let deadline = tokio::time::Instant::now() + DEPLOY_STOP_WAIT;
	loop {
		let running: bool = sqlx::query_scalar(
			"SELECT EXISTS (SELECT 1 FROM jobs WHERE lock_key = $1 AND kind = 'deploy' AND status = 'running')",
		)
		.bind(&lock)
		.fetch_one(&s.db)
		.await?;
		if !running {
			return Ok(!active.is_empty());
		}
		if tokio::time::Instant::now() >= deadline {
			return Err(ServerError::Conflict(
				"A deploy of this application has not stopped yet. Try again in a minute."
					.to_owned(),
			));
		}
		tokio::time::sleep(std::time::Duration::from_millis(200)).await;
	}
}

/// Removes the application's containers, images and volumes from its server.
///
/// # Errors
/// `Conflict`, naming why, when the server cannot be asked or refuses: the caller keeps the row,
/// so the delete can be tried again. A server whose agent was never installed, and an
/// application that never got past the queue, have nothing there to remove.
pub(crate) async fn remove_service(s: &AppState, team: TeamId, app: &Application) -> AppResult<()> {
	let server = scope::resource_server(&s.db, team, app.server_id).await?;
	let ran: bool = sqlx::query_scalar(
		"SELECT EXISTS (SELECT 1 FROM deployments WHERE application_id = $1 AND status NOT IN ('queued', 'cancelled'))",
	)
	.bind(app.id)
	.fetch_one(&s.db)
	.await?;
	if server.status == servers::ServerStatus::Pending || !ran {
		// Nothing on the server, so the volume rows may go with the application's.
		volumes::claim_owned(&s.db, app.id).await?;
		return Ok(());
	}
	let refused = |what: &str, e: ServerError| {
		ServerError::Conflict(format!(
			"Could not remove the application's {what} from {}: {e}. Nothing was deleted; try again when the server answers.",
			server.name
		))
	};
	let client = s
		.agents
		.client(s, &server)
		.await
		.map_err(|e| refused("containers", e))?;
	client
		.send(Method::DELETE, &format!("/v1/services/app-{}", app.id))
		.await
		.map_err(|e| refused("containers", e.into()))?;
	for volume in volumes::claim_owned(&s.db, app.id).await? {
		if volume.server_id.is_none() || volume.source_id.is_some() {
			continue;
		}
		client
			.send(Method::DELETE, &format!("/v1/volumes/{}", volume.name))
			.await
			.map_err(|e| refused("volumes", e.into()))?;
	}
	Ok(())
}
