//! Deploying a template: authorize, scope, fill the variables in, then
//! create an image application or a stack and queue its first deploy.

use std::collections::BTreeMap;

use serde::Serialize;

use super::expr::Os;
use super::render::{Placement, Rendered, render};
use super::{Invalid, Loaded};
use crate::applications::service::AppInput;
use crate::applications::{self, public_hostname};
use crate::audit::{self, Diff, Target};
use crate::auth::permission::{Action, Resource, authorize};
use crate::change::Change;
use crate::error::{AppResult, ServerError};
use crate::ids::{EnvironmentId, ModelId, ProjectId, ServerId, TeamId, UserId};
use crate::servers::Server;
use crate::stacks::compose::{self, Inputs, slug};
use crate::stacks::translate::{self, Domain, Settings};
use crate::state::AppState;
use crate::{deployments, env_vars, environments, links, scope, stacks, validate, volumes};

/// How many names and slugs to try before giving up on a taken one.
const ATTEMPTS: u32 = 8;

/// What a deploy asks for.
#[derive(Debug, Default)]
pub struct DeployInput {
	/// Name of the resource; the template's name when empty.
	pub name: Option<String>,
	/// Answers to the template's `string` variables, and hostnames for its
	/// `${domain}` variables.
	pub inputs: BTreeMap<String, String>,
	/// A podkit model to link to the application ([`Loaded`] with `gateway`).
	pub model: Option<ModelId>,
	/// A saved registry to pull the template's images with.
	pub registry: Option<crate::ids::RegistryId>,
}

/// What a template became.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", schemars(rename = "TemplatesKind"))]
pub enum Kind {
	/// An image application.
	Application,
	/// A compose stack.
	Stack,
}

/// The outcome of a deploy. Carries no credentials: only the variables that
/// are not secret.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Deployed {
	/// What was created.
	pub kind: Kind,
	/// Id of the application or the stack.
	pub id: i64,
	/// Its name.
	pub name: String,
	/// Where it will answer.
	pub urls: Vec<String>,
	/// Generated values that are not credentials (hostnames, e-mail
	/// addresses, user names) and the answers given.
	pub values: BTreeMap<String, String>,
	/// The generated credentials the template says the user logs in with,
	/// shown here and nowhere else. Everything else generated stays secret.
	pub credentials: BTreeMap<String, String>,
	/// The deployment (application) or the job (stack) doing the first deploy.
	pub deploy_id: i64,
}

fn invalid(e: Invalid) -> ServerError {
	ServerError::Validation(e.0)
}

/// `203-0-113-7`, or `127-0-0-1` for the local server.
fn dashed_ip(server: &Server) -> String {
	applications::dashed_ip(server.is_local, &server.hostname)
}

fn url_of(s: &AppState, host: &str) -> String {
	match s.config.ingress_port {
		80 => format!("http://{host}"),
		port => format!("http://{host}:{port}"),
	}
}

fn candidate(base: &str, attempt: u32) -> String {
	if attempt == 0 {
		base.to_string()
	} else {
		format!("{base} {}", attempt + 1)
	}
}

fn project_name(name: &str) -> AppResult<String> {
	let name = name.trim();
	validate::text("name", name, 60)?;
	Ok(name.to_string())
}

/// Deploys `template` into an environment of a project, on one of the team's
/// servers. Caller must hold `create` on every resource the result is made of.
///
/// A template that is one service with one domain, and nothing an application
/// cannot express, becomes an image application; every other becomes a stack.
///
/// # Errors
/// `NotFound` for an unknown template or another team's project, server or
/// environment; `Validation` for answers the template refuses; `Forbidden`.
#[allow(clippy::too_many_arguments)]
pub async fn deploy(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	environment: Option<EnvironmentId>,
	server: ServerId,
	template: &str,
	body: DeployInput,
) -> AppResult<Deployed> {
	let loaded = super::find(template).ok_or(ServerError::NotFound)?;
	let source = format!(
		"template:{}@{}",
		loaded.template.id, loaded.template.version
	);
	deploy_loaded(
		s,
		user,
		team,
		project,
		environment,
		server,
		&loaded,
		&source,
		body,
	)
	.await
}

/// A neutral picture for a template file that came without its logo.
const NO_LOGO: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><rect width="24" height="24" rx="5" fill="#888"/></svg>"##;

/// A template somebody hands in as two files, checked exactly as a catalog's are.
///
/// It is not the catalog's, whatever it calls itself: it may not ask for what podkit
/// gives only to templates it vouches for (a model gateway, a place among the MCP servers).
///
/// # Errors
/// `Validation` saying what is wrong with the files.
pub fn imported(template_toml: &str, compose: &str) -> AppResult<Loaded> {
	let template = super::Template::parse(template_toml).map_err(invalid)?;
	if template.gateway || template.mcp.is_some() {
		return Err(ServerError::Validation(
			"an imported template cannot use `gateway` or `[mcp]`: only the catalog's may"
				.to_string(),
		));
	}
	let logo = template.logo.clone();
	super::registry::load(&template.id, &|name| {
		let bytes = match name {
			"template.toml" => template_toml.as_bytes(),
			"docker-compose.yml" => compose.as_bytes(),
			n if n == logo && !n.starts_with('@') => NO_LOGO,
			_ => return None,
		};
		Some(std::borrow::Cow::Owned(bytes.to_vec()))
	})
	.map_err(invalid)
}

/// The mark a deployed import carries where a catalog template has `template:<id>@<version>`:
/// `import:<id>@<hash of the two files>`. Nothing that reads `template:` takes it for the
/// catalog's template of the same id.
#[must_use]
pub fn import_source(loaded: &Loaded, template_toml: &str) -> String {
	let files = [template_toml.as_bytes(), loaded.compose.as_bytes()].concat();
	format!(
		"import:{}@{}",
		loaded.template.id,
		super::short_hash(&files)
	)
}

/// Deploys an [`imported`] template, as [`deploy`] does a catalog's.
///
/// # Errors
/// As [`deploy`], and `Validation` for files that are not a usable template.
#[allow(clippy::too_many_arguments)]
pub async fn deploy_import(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	environment: Option<EnvironmentId>,
	server: ServerId,
	template_toml: &str,
	compose: &str,
	body: DeployInput,
) -> AppResult<Deployed> {
	// Before the files are read at all: reading them is work, and not for everybody.
	authorize(&s.db, user, team, Action::Create, Resource::Stack).await?;
	let loaded = imported(template_toml, compose)?;
	let source = import_source(&loaded, template_toml);
	deploy_loaded(
		s,
		user,
		team,
		project,
		environment,
		server,
		&loaded,
		&source,
		body,
	)
	.await
}

/// Notes which catalog template, at which revision, `deployed` was made from.
async fn record(
	db: &sqlx::PgPool,
	deployed: &Deployed,
	loaded: &Loaded,
) -> Result<(), sqlx::Error> {
	sqlx::query(match deployed.kind {
		Kind::Application => {
			"INSERT INTO template_deploys (application_id, template_id, revision) VALUES ($1, $2, $3)"
		}
		Kind::Stack => {
			"INSERT INTO template_deploys (stack_id, template_id, revision) VALUES ($1, $2, $3)"
		}
	})
	.bind(deployed.id)
	.bind(&loaded.template.id)
	.bind(&loaded.revision)
	.execute(db)
	.await?;
	Ok(())
}

/// Whether the catalog's template is not the one a deploy was made from. A revision that
/// is empty came from no catalog and says nothing either way.
fn differs(deployed_from: &str, catalog: &str) -> bool {
	!deployed_from.is_empty() && !catalog.is_empty() && deployed_from != catalog
}

/// A catalog template that an application or a stack was deployed from.
pub struct Origin {
	/// The template, as the catalog has it now.
	pub template: std::sync::Arc<Loaded>,
	/// Whether the catalog's has changed since the deploy. The deployed copy is its
	/// owner's: this only tells them.
	pub newer: bool,
}

/// The catalog template the application or stack `id` was deployed from, if any.
///
/// This, and not a stack's `source`, says a thing is the catalog's: `source` is text that
/// a project file can set to anything, while only a catalog deploy writes this record.
///
/// # Errors
/// Database failures only.
pub async fn origin(db: &sqlx::PgPool, kind: Kind, id: i64) -> Result<Option<Origin>, sqlx::Error> {
	let row: Option<(String, String)> = sqlx::query_as(match kind {
		Kind::Application => {
			"SELECT template_id, revision FROM template_deploys WHERE application_id = $1"
		}
		Kind::Stack => "SELECT template_id, revision FROM template_deploys WHERE stack_id = $1",
	})
	.bind(id)
	.fetch_optional(db)
	.await?;
	Ok(row.and_then(|(template, revision)| {
		let template = super::find(&template)?;
		let newer = differs(&revision, &template.revision);
		Some(Origin { template, newer })
	}))
}

#[allow(clippy::too_many_arguments)]
async fn deploy_loaded(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	environment: Option<EnvironmentId>,
	server: ServerId,
	loaded: &Loaded,
	source: &str,
	body: DeployInput,
) -> AppResult<Deployed> {
	scope::project(&s.db, team, project).await?;
	let environment = environments::service::resolve(&s.db, team, project, environment).await?;
	let server = scope::server(&s.db, team, server).await?;
	// Only a stack records where it came from, so an import is always one, even with a
	// single service: it has to carry its `import:` mark.
	let as_app = loaded.plain_app && source.starts_with("template:");
	if as_app {
		for resource in [
			Resource::Application,
			Resource::EnvVar,
			Resource::Volume,
			Resource::Deployment,
		] {
			authorize(&s.db, user, team, Action::Create, resource).await?;
		}
		if !body.inputs.is_empty() {
			authorize(&s.db, user, team, Action::Create, Resource::Domain).await?;
		}
	} else {
		authorize(&s.db, user, team, Action::Create, Resource::Stack).await?;
		authorize(&s.db, user, team, Action::Update, Resource::Stack).await?;
	}
	if body.model.is_some() && !(loaded.template.gateway && as_app) {
		return Err(ServerError::Validation(
			"this template cannot be linked to a model".to_string(),
		));
	}
	let name = project_name(body.name.as_deref().unwrap_or(&loaded.template.name))?;
	let template_id = loaded.template.id.clone();
	let version = loaded.template.version.clone();

	// The pieces of a template (application, volumes, stack, domains) are one deploy to
	// the log, not one event each.
	let deployed = audit::quiet(async {
		if as_app {
			deploy_app(
				s,
				user,
				team,
				project,
				environment,
				&server,
				loaded,
				&name,
				body,
			)
			.await
		} else {
			deploy_stack(
				s,
				user,
				team,
				project,
				environment,
				&server,
				loaded,
				source,
				&name,
				body,
			)
			.await
		}
	})
	.await?;
	// The record only feeds the "newer version" notice: the deploy is made, and failing
	// to note it must not report the deploy as failed.
	if source.starts_with("template:")
		&& let Err(e) = record(&s.db, &deployed, loaded).await
	{
		tracing::warn!(error = %e, "could not record which template a deploy came from");
	}
	audit::log(
		&s.db,
		user,
		team,
		"template.deploy",
		Target::new(
			match deployed.kind {
				Kind::Application => "application",
				Kind::Stack => "stack",
			},
			deployed.id,
		)
		.named(&deployed.name)
		.in_project(project),
		Diff::new()
			.set("template", template_id)
			.set("source", source.to_owned())
			.set("version", version)
			.set("server_id", server.id.0)
			.set("name", deployed.name.clone())
			.secret("credentials"),
	)
	.await;
	Ok(deployed)
}

#[allow(clippy::too_many_arguments)]
async fn deploy_stack(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	environment: EnvironmentId,
	server: &Server,
	loaded: &Loaded,
	source: &str,
	name: &str,
	body: DeployInput,
) -> AppResult<Deployed> {
	let t = &loaded.template;
	let ip = dashed_ip(server);
	let mut last = ServerError::Conflict("could not find a free name".to_string());
	for attempt in 0..ATTEMPTS {
		let name = candidate(name, attempt);
		let place = Placement {
			slug: &slug(&name),
			ip: &ip,
			flat: false,
		};
		let rendered = render(t, &body.inputs, &place, &mut Os).map_err(invalid)?;
		for d in &rendered.domains {
			if !validate::hostname(&d.host) {
				return Err(ServerError::Validation(format!(
					"{:?} is not a valid hostname",
					d.host
				)));
			}
			// Asked before the stack is made; `set_domain` claims the name under its lock.
			if crate::domains::host_in_use(
				&s.db,
				&d.host,
				team,
				crate::domains::Claimant::StackService(crate::ids::StackServiceId(0)),
			)
			.await?
			{
				last = ServerError::DomainTaken;
				if body.inputs.is_empty() {
					continue;
				}
				return Err(last);
			}
		}
		let input = stacks::service::CreateInput {
			name: name.clone(),
			compose_yaml: loaded.compose.to_string(),
			env: rendered.env.clone(),
			files: rendered.files.clone(),
			server: server.id.into(),
			environment_id: Some(environment),
			source: Some(source.to_owned()),
			deploy: false,
			registry: body.registry,
		};
		let stack = match stacks::service::create(s, user, team, project, input).await {
			Ok((stack, _)) => stack,
			Err(e @ ServerError::Conflict(_)) => {
				last = e;
				continue;
			}
			Err(e) => return Err(e),
		};
		let result = finish_stack(s, user, team, project, &stack, &rendered).await;
		return match result {
			Ok(job) => Ok(Deployed {
				kind: Kind::Stack,
				id: stack.id.0,
				name: stack.name,
				urls: rendered
					.domains
					.iter()
					.map(|d| url_of(s, &d.host))
					.collect(),
				values: rendered.values,
				credentials: rendered.reveal,
				deploy_id: job.0,
			}),
			Err(e) => {
				if let Err(clean) =
					stacks::service::remove(s, user, team, project, stack.id, true, None).await
				{
					tracing::warn!(
						stack = stack.id.0,
						"failed to clean up a half-made stack: {clean}"
					);
				}
				Err(e)
			}
		};
	}
	Err(last)
}

async fn finish_stack(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	stack: &stacks::Stack,
	rendered: &Rendered,
) -> AppResult<crate::ids::JobId> {
	for d in &rendered.domains {
		stacks::service::set_domain(
			s,
			user,
			team,
			project,
			stack.id,
			&d.service,
			&d.host,
			Some(d.port),
		)
		.await?;
	}
	let (_, job) = stacks::service::deploy(s, user, team, project, stack.id).await?;
	Ok(job)
}

#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_lines)]
async fn deploy_app(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	environment: EnvironmentId,
	server: &Server,
	loaded: &Loaded,
	name: &str,
	body: DeployInput,
) -> AppResult<Deployed> {
	let t = &loaded.template;
	let ip = dashed_ip(server);
	let mut last = ServerError::ApplicationSlugTaken;
	for attempt in 0..ATTEMPTS {
		let name = candidate(name, attempt);
		let app_slug = if attempt == 0 {
			t.id.clone()
		} else {
			format!("{}-{}", t.id, attempt + 1)
		};
		if !validate::slug(&app_slug) {
			return Err(ServerError::Validation(
				"template id is not a slug".to_string(),
			));
		}
		let place = Placement {
			slug: &app_slug,
			ip: &ip,
			flat: true,
		};
		let rendered = render(t, &body.inputs, &place, &mut Os).map_err(invalid)?;
		let plan = plan_of(s, server, loaded, &rendered)?;
		let spec = &plan.services[0].spec;
		let Some(port) = spec
			.container_port
			.or_else(|| t.mcp.as_ref().map(|m| m.port))
		else {
			return Err(ServerError::Internal);
		};
		let proto::Source::Image { reference, .. } = &spec.source else {
			return Err(ServerError::Internal);
		};
		let input = AppInput {
			name: name.clone(),
			slug: app_slug.clone(),
			repo_url: String::new(),
			image: Some(reference.clone()),
			registry_username: None,
			registry_password: None,
			registry: body.registry.map_or(Change::Keep, Change::Set),
			git_ref: "main".to_string(),
			deploy_key: None,
			deploy_key_id: None,
			generate_deploy_key: false,
			git_token: None,
			build_strategy: "dockerfile".to_string(),
			dockerfile_path: "Dockerfile".to_string(),
			container_port: i32::from(port),
			memory_limit_mb: None,
			cpu_limit: None,
			environment_id: Some(environment),
			git_provider_id: None,
			git_repo: String::new(),
			upload: false,
		};
		let created =
			match applications::service::create(s, user, team, project, server.id, input).await {
				Ok(created) => created,
				Err(e @ (ServerError::ApplicationSlugTaken | ServerError::Conflict(_))) => {
					last = e;
					continue;
				}
				Err(e) => return Err(e),
			};
		let app = created.app;
		let finished = finish_app(
			s,
			user,
			team,
			project,
			server,
			&app.slug,
			app.id,
			&plan,
			&rendered,
			body.model,
			t.mcp.as_ref(),
		)
		.await;
		return match finished {
			Ok(deployment) => Ok(Deployed {
				kind: Kind::Application,
				id: app.id.0,
				name: app.name,
				urls: if t.mcp.is_some() {
					Vec::new()
				} else {
					urls_of(s, server, &app.slug, &rendered)
				},
				values: rendered.values,
				credentials: rendered.reveal,
				deploy_id: deployment,
			}),
			Err(e) => {
				if let Err(clean) =
					applications::service::remove(s, user, team, project, app.id, None).await
				{
					tracing::warn!(
						application = app.id.0,
						"failed to clean up a half-made app: {clean}"
					);
				}
				Err(e)
			}
		};
	}
	Err(last)
}

fn urls_of(s: &AppState, server: &Server, slug: &str, rendered: &Rendered) -> Vec<String> {
	let mut urls = vec![url_of(s, &public_hostname(slug, server))];
	for d in &rendered.domains {
		let url = url_of(s, &d.host);
		if !urls.contains(&url) {
			urls.push(url);
		}
	}
	urls
}

#[allow(clippy::too_many_arguments)]
async fn finish_app(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	server: &Server,
	slug: &str,
	app: crate::ids::ApplicationId,
	plan: &translate::Plan,
	rendered: &Rendered,
	model: Option<ModelId>,
	mcp: Option<&super::Mcp>,
) -> AppResult<i64> {
	let spec = &plan.services[0].spec;
	for (key, value) in &spec.env {
		env_vars::service::upsert(s, user, team, project, app, key, value).await?;
	}
	for volume in &spec.volumes {
		volumes::service::create(&s.db, user, team, project, app, &volume.path).await?;
	}
	// A hostname the user chose, or one that is not the application's own.
	let own = public_hostname(slug, server);
	for d in &rendered.domains {
		if d.host != own {
			crate::domains::service::create(
				s,
				user,
				team,
				project,
				app,
				&crate::domains::service::NewDomain {
					hostname: &d.host,
					..Default::default()
				},
			)
			.await?;
		}
	}
	if let Some(model) = model {
		links::service::link(s, user, team, project, app, model, true).await?;
	}
	if let Some(mcp) = mcp {
		let transport =
			crate::mcp_servers::Transport::parse(&mcp.transport).ok_or(ServerError::Internal)?;
		crate::mcp_servers::service::register(
			s,
			user,
			team,
			project,
			app,
			&crate::mcp_servers::service::Settings {
				transport,
				path: mcp.path.clone(),
				command: mcp.command.clone(),
			},
		)
		.await?;
	}
	let deployment = deployments::service::deploy(s, user, team, project, app).await?;
	Ok(deployment.id.0)
}

/// The translation of an application template, for the one service.
fn plan_of(
	s: &AppState,
	server: &Server,
	loaded: &Loaded,
	rendered: &Rendered,
) -> AppResult<translate::Plan> {
	let parsed = compose::parse_untrusted(
		&loaded.compose,
		&Inputs {
			env: &rendered.env,
			files: &rendered.files,
		},
	)
	.map_err(|_| ServerError::Internal)?;
	let domains: BTreeMap<String, Domain> = rendered
		.domains
		.iter()
		.map(|d| {
			(
				d.service.clone(),
				Domain {
					host: d.host.clone(),
					port: Some(d.port),
				},
			)
		})
		.collect();
	translate::plan(
		&parsed,
		&Settings {
			stack: 0,
			ingress: s.config.ingress_for(server),
			domains: &domains,
		},
	)
	.map_err(|_| ServerError::Internal)
}

#[cfg(test)]
mod unit {
	use super::differs;

	#[test]
	fn a_template_is_newer_only_when_both_revisions_are_known_and_unequal() {
		assert!(differs("aaaa", "bbbb"));
		assert!(!differs("aaaa", "aaaa"));
		assert!(!differs("", "bbbb"), "deployed before revisions existed");
		assert!(!differs("aaaa", ""), "the template came from no catalog");
	}
}
