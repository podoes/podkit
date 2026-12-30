//! Stack use cases shared by the JSON API and the web UI: authorize, then
//! scope, then validate, then touch the database or the agent.

use std::collections::BTreeMap;
use std::time::Duration;

use axum::http::Method;
use futures_util::stream::BoxStream;
use proto::{ContainerHealth, ContainerState};
use sqlx::PgPool;

use super::compose::{self, Compose, Inputs, Issue, Warning};
use super::translate::{self, Domain, Plan, Settings};
use super::{
	DOMAIN_INDEX, NAME_CONSTRAINT, NewStack, SLUG_CONSTRAINT, ServiceState, ServiceStatus, Stack,
	StackService, StackStatus,
};
use crate::agents::FleetError;
use crate::audit::{self, Diff, Target};
use crate::auth::permission::{Action, Resource, authorize};
use crate::change::Change;
use crate::db::is_unique_violation;
use crate::error::{AppResult, ServerError};
use crate::ids::{EnvironmentId, JobId, ProjectId, RegistryId, StackId, TeamId, UserId};
use crate::jobs::{self, JobFailure, JobKind, JobStatus, LockKey};
use crate::state::AppState;
use crate::{environments, registries, scope, servers, stacks, validate};

const MAX_TAIL: u32 = 5000;
const MAX_ENV_VARS: usize = 200;
const MAX_ENV_VALUE_BYTES: usize = 64 * 1024;
/// How long a status refresh may spend on the agent before the page shows
/// what the database says.
const REFRESH_TIMEOUT: Duration = Duration::from_secs(4);

pub struct CreateInput {
	pub name: String,
	pub compose_yaml: String,
	pub env: BTreeMap<String, String>,
	/// Files a template mounts, by path relative to the compose file.
	pub files: BTreeMap<String, String>,
	/// A server, or the pool of the environment.
	pub server: crate::placement::Where,
	/// The project's first environment when `None`.
	pub environment_id: Option<EnvironmentId>,
	/// `raw` when `None`.
	pub source: Option<String>,
	/// Queue the first deploy right away.
	pub deploy: bool,
	/// A saved registry to pull the images with.
	pub registry: Option<RegistryId>,
}

/// Changes to a stack; omitted fields stay as they are. Variables are
/// write-only: they can be set and removed, never read back.
#[derive(Default)]
pub struct UpdateInput {
	pub name: Option<String>,
	pub compose_yaml: Option<String>,
	pub env_set: BTreeMap<String, String>,
	pub env_unset: Vec<String>,
	/// `None` leaves the saved registry as it is, `Some(None)` clears it.
	pub registry: Change<RegistryId>,
}

/// A stack with what a page about it shows. Carries no variable values.
#[derive(Debug, Clone)]
pub struct StackDetail {
	pub stack: Stack,
	/// The name of the server the stack runs on.
	pub server_name: String,
	/// The container ports of each service of the compose file, as `80` or, when the host
	/// publishes it, `8080:80`. Empty for a file that does not parse.
	pub ports: BTreeMap<String, Vec<String>>,
	pub services: Vec<StackService>,
	/// Names of the variables set on the stack, never their values.
	pub env_keys: Vec<String>,
	/// Keys the translation ignores or approximates.
	pub warnings: Vec<Warning>,
	/// Variables the compose file uses that the stack does not set.
	pub missing_vars: Vec<String>,
	/// The newest job of the stack, if any ever ran.
	pub job: Option<(JobId, JobStatus)>,
}

fn unprocessable(message: &str, issues: &[Issue]) -> ServerError {
	ServerError::Unprocessable {
		message: message.to_string(),
		issues: serde_json::to_value(issues).unwrap_or_default(),
	}
}

fn unique_conflict(e: sqlx::Error) -> ServerError {
	if is_unique_violation(&e, NAME_CONSTRAINT) || is_unique_violation(&e, SLUG_CONSTRAINT) {
		ServerError::Conflict("a stack with this name already exists in this project".to_string())
	} else if is_unique_violation(&e, DOMAIN_INDEX) {
		ServerError::DomainTaken
	} else {
		e.into()
	}
}

fn domains_of(services: &[StackService]) -> BTreeMap<String, Domain> {
	services
		.iter()
		.filter(|svc| svc.status != ServiceStatus::Removing)
		.filter_map(|svc| {
			svc.domain.as_ref().map(|host| {
				(
					svc.name.clone(),
					Domain {
						host: host.clone(),
						port: svc.domain_port.and_then(|p| u16::try_from(p).ok()),
					},
				)
			})
		})
		.collect()
}

/// What a deploy of the stored stack would start.
///
/// # Errors
/// As [`check`], or a variable that is missing.
pub(crate) async fn planned(s: &AppState, stack: &Stack) -> AppResult<translate::Plan> {
	let env = effective_env(s, stack).await?;
	let services = stacks::list_services(&s.db, stack.id).await?;
	let files = files_of(s, stack)?;
	let (_, plan) = check(
		s,
		stack.id,
		&stack.compose_yaml,
		&env,
		&files,
		&domains_of(&services),
	)?;
	Ok(plan)
}

/// The policy rules on what turning `stack` into `plan` turns on.
async fn check_stack_change(
	s: &AppState,
	team: TeamId,
	stack: &Stack,
	plan: &translate::Plan,
) -> AppResult<crate::policies::Cleared> {
	let was = stored_facts(s, stack).await?;
	let was: Vec<_> = was
		.iter()
		.filter_map(|k| crate::policies::Fact::parse(k))
		.collect();
	let resource = crate::policies::Resource::new(crate::policies::Kind::Stack, stack.id.0);
	let after = facts_of(stack.id, &stack.source, plan);
	crate::policies::check_change(&s.db, team, resource, &was, &after).await
}

/// The policy rules on a deploy of the stored stack, refused as a whole before the job
/// replaces the services ahead of the one that breaks one. As in the job, a service that is
/// what it last ran keeps that.
async fn check_deploy_rules(s: &AppState, team: TeamId, stack: &Stack) -> AppResult<()> {
	let rows = stacks::list_services(&s.db, stack.id).await?;
	let plan = super::run::plan(s, stack, &rows)
		.await
		.map_err(|e| match e {
			JobFailure::Failed(message) => ServerError::Validation(message),
			JobFailure::Cancelled => ServerError::Internal,
		})?;
	for planned in &plan.services {
		let row = rows.iter().find(|r| r.name == planned.name);
		let again = row.is_none_or(|r| r.spec_hash.as_deref().is_none_or(|h| h == planned.hash));
		let kept: Option<&[String]> = again.then_some(&[]);
		crate::policies::spec(&s.db, team, &planned.spec, None, kept).await?;
	}
	Ok(())
}

/// What the rules see of a plan of the stack `stack`, made from `source`.
fn facts_of<'a>(
	stack: StackId,
	source: &str,
	plan: &'a translate::Plan,
) -> Vec<crate::policies::Fact<'a>> {
	let databases = crate::policies::template_databases(stack.0, source);
	plan.services
		.iter()
		.flat_map(|p| crate::policies::stack_facts(&p.spec, &databases))
		.collect()
}

/// The policy facts of the stored stack, as [`crate::policies::Fact::key`]s. A stack that no
/// longer plans (a variable it needs went away) is read from the images of its services.
///
/// # Errors
/// Database failures only.
pub(crate) async fn stored_facts(s: &AppState, stack: &Stack) -> AppResult<Vec<String>> {
	if let Ok(plan) = planned(s, stack).await {
		return Ok(facts_of(stack.id, &stack.source, &plan)
			.iter()
			.map(crate::policies::Fact::key)
			.collect());
	}
	Ok(stacks::list_services(&s.db, stack.id)
		.await?
		.iter()
		.map(|v| crate::policies::Fact::Image(&v.image).key())
		.collect())
}

/// Parses `yaml` against `env` and translates it for `stack`, so a request
/// that could never deploy is refused with the offending keys instead of
/// failing a job later.
///
/// # Errors
/// `Unprocessable` listing each refused key with its service and path.
pub fn check(
	s: &AppState,
	stack: StackId,
	yaml: &str,
	env: &BTreeMap<String, String>,
	files: &BTreeMap<String, String>,
	domains: &BTreeMap<String, Domain>,
) -> AppResult<(Compose, Plan)> {
	let compose = compose::parse_untrusted(yaml, &Inputs { env, files })
		.map_err(|issues| unprocessable("the compose file uses unsupported features", &issues))?;
	let plan = translate::plan(
		&compose,
		&Settings {
			stack: stack.0,
			ingress: s.config.ingress(),
			domains,
		},
	)
	.map_err(|issues| unprocessable("the stack cannot be deployed as configured", &issues))?;
	Ok((compose, plan))
}

/// Checks a compose file as a new stack of `project` would be checked, creating
/// nothing: the warnings and the variables it lacks when it would deploy, the offending keys when not. The
/// web UI's validation panel. Caller must hold `create stack`.
///
/// # Errors
/// `Unprocessable` listing each refused key with its service and path.
pub async fn validate(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	yaml: &str,
	env: &BTreeMap<String, String>,
) -> AppResult<(Vec<Warning>, Vec<String>)> {
	authorize(&s.db, user, team, Action::Create, Resource::Stack).await?;
	scope::project(&s.db, team, project).await?;
	validate_env(env)?;
	let (compose, _) = check(
		s,
		StackId::generate(),
		yaml,
		env,
		&BTreeMap::new(),
		&BTreeMap::new(),
	)?;
	Ok((compose.warnings, compose.missing_vars.into_iter().collect()))
}

fn validate_name(name: &str) -> AppResult<String> {
	let name = name.trim();
	validate::text("name", name, 60)?;
	let slug = compose::slug(name);
	if slug.is_empty() {
		return Err(ServerError::Validation(
			"name needs at least one letter or digit".to_string(),
		));
	}
	Ok(slug)
}

fn validate_env(env: &BTreeMap<String, String>) -> AppResult<()> {
	if env.len() > MAX_ENV_VARS {
		return Err(ServerError::Validation(format!(
			"a stack has at most {MAX_ENV_VARS} variables"
		)));
	}
	for (key, value) in env {
		let ok = key.len() <= 128
			&& key
				.chars()
				.next()
				.is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
			&& key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
		if !ok {
			return Err(ServerError::Validation(format!(
				"invalid variable name {key:?}: use letters, digits and _"
			)));
		}
		if value.len() > MAX_ENV_VALUE_BYTES {
			return Err(ServerError::Validation(format!(
				"variable {key} is longer than {} KiB",
				MAX_ENV_VALUE_BYTES / 1024
			)));
		}
	}
	Ok(())
}

fn images_of(compose: &Compose) -> BTreeMap<String, String> {
	compose
		.services
		.iter()
		.map(|(name, svc)| (name.clone(), svc.image.clone()))
		.collect()
}

fn files_of(s: &AppState, stack: &Stack) -> AppResult<BTreeMap<String, String>> {
	stacks::decrypt_files(&s.secrets, stack).map_err(|e| {
		tracing::error!(stack = stack.id.0, "{e}");
		ServerError::Internal
	})
}

/// The variables the stack's compose file is interpolated with: the shared variables of its
/// team, project and environment under the stack's own (which win), with `${{shared.KEY}}`
/// in the stack's values replaced. Never stored: only the stack's own go back to the database.
pub async fn effective_env(s: &AppState, stack: &Stack) -> AppResult<BTreeMap<String, String>> {
	let own = env_of(s, stack)?;
	crate::shared_env::resolve::stack_inputs(s, stack.project_id, stack.environment_id, own)
		.await
		.map_err(|e| match e {
			crate::shared_env::resolve::ResolveError::Missing { .. }
			| crate::shared_env::resolve::ResolveError::NoDatabase { .. }
			| crate::shared_env::resolve::ResolveError::DatabaseField { .. }
			| crate::shared_env::resolve::ResolveError::PoolingOff { .. }
			| crate::shared_env::resolve::ResolveError::Secret { .. } => {
				ServerError::Validation(e.to_string())
			}
			e => {
				tracing::error!(stack = stack.id.0, "shared variables: {e}");
				ServerError::Internal
			}
		})
}

fn env_of(s: &AppState, stack: &Stack) -> AppResult<BTreeMap<String, String>> {
	stacks::decrypt_env(&s.secrets, stack).map_err(|e| {
		tracing::error!(stack = stack.id.0, "{e}");
		ServerError::Internal
	})
}

/// Queues `kind` for `stack`; if that fails the row is marked failed, so it
/// doesn't sit in a state no job will ever move it out of.
async fn queue_or_fail(
	s: &AppState,
	kind: JobKind,
	stack: &Stack,
	target: i64,
	message: &str,
) -> AppResult<JobId> {
	match stacks::enqueue(s, kind, stack, target).await {
		Ok(job) => Ok(job),
		Err(e) => {
			if let Err(mark) =
				stacks::set_status(&s.db, stack.id, StackStatus::Failed, Some(message)).await
			{
				tracing::warn!(
					stack = stack.id.0,
					"failed to mark unqueued stack failed: {mark}"
				);
			}
			Err(e)
		}
	}
}

/// The servers the team may place on (its own and lent ones, not draining), for the create
/// form's server select; needs `create stack`.
pub async fn servers_for_create(
	db: &PgPool,
	user: UserId,
	team: TeamId,
) -> AppResult<Vec<crate::servers::Server>> {
	authorize(db, user, team, Action::Create, Resource::Stack).await?;
	crate::moves::open_servers(db, crate::servers::list_placeable(db, team).await?).await
}

/// What `plan` would reserve in the team's CPU and memory once deployed, checked against its
/// limits: the services that name no limit get the default container limit, and the stack may
/// not grow past what the team has left. Stacks stay unlimited as a count, but their containers
/// are counted. Returns what each service reserves, for [`stacks::set_reserved`].
///
/// # Errors
/// [`ServerError::QuotaExceeded`] naming the limit.
pub(crate) async fn reserve_check(
	s: &AppState,
	team: TeamId,
	stack: StackId,
	plan: &mut Plan,
) -> AppResult<Vec<stacks::Reserved>> {
	let required = crate::quotas::required::required(&s.db, team).await?;
	translate::require(plan, &required);
	let rows: Vec<stacks::Reserved> = plan
		.services
		.iter()
		.map(|p| {
			let what = format!("service {}", p.name);
			let cpu = p
				.spec
				.cpu_cores
				.map(|c| crate::quotas::guard::cpu_millis_of(&what, c))
				.transpose()?;
			let memory = p
				.spec
				.memory_bytes
				.map(|b| crate::quotas::guard::megabytes_of(&what, b, None))
				.transpose()?;
			Ok((p.name.clone(), cpu, memory))
		})
		.collect::<AppResult<_>>()?;
	let (cpu, memory) = totals(&rows);
	let have = stacks::reserved(&s.db, stack).await?;
	crate::quotas::service::check_reserved(s, team, &growth_needs((cpu, memory), have)).await?;
	Ok(rows)
}

/// What a stack that reserves `now` adds to what it reserves `have`: only the kinds that grow.
fn growth_needs(now: (i64, i64), have: (i64, i64)) -> Vec<crate::quotas::service::Need> {
	[
		(crate::quotas::QuotaKind::CpuMillis, now.0 - have.0),
		(crate::quotas::QuotaKind::MemoryMb, now.1 - have.1),
	]
	.into_iter()
	.filter(|(_, add)| *add > 0)
	.map(|(kind, add)| crate::quotas::service::Need::of(kind, add))
	.collect()
}

/// The CPU (thousandths of a core) and memory (MB) the services of a plan reserve.
fn totals(rows: &[stacks::Reserved]) -> (i64, i64) {
	let sum = |pick: fn(&stacks::Reserved) -> Option<i64>| {
		rows.iter()
			.filter_map(pick)
			.fold(0_i64, i64::saturating_add)
	};
	(sum(|r| r.1), sum(|r| r.2))
}

/// Creates a stack from a compose file and, with `deploy`, queues its first
/// deploy. Caller must hold `create stack` on the team.
#[allow(
	clippy::too_many_lines,
	reason = "one sequence of checks, then the row with its services and the first deploy"
)]
pub async fn create(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	body: CreateInput,
) -> AppResult<(Stack, Option<JobId>)> {
	authorize(&s.db, user, team, Action::Create, Resource::Stack).await?;
	scope::project(&s.db, team, project).await?;
	let environment =
		environments::service::resolve(&s.db, team, project, body.environment_id).await?;
	let placed = crate::placement::service::resolve(
		&s.db,
		team,
		environment,
		body.server,
		crate::placement::service::need(None, None),
	)
	.await?;
	let server = placed.server.clone();
	let slug = validate_name(&body.name)?;
	validate_env(&body.env)?;
	let values = body.env.values().map(String::as_str);
	crate::shared_env::service::authorize_refs(&s.db, user, team, values).await?;
	crate::quotas::service::check_create(
		s,
		team,
		"stack",
		&[crate::quotas::service::Need::one(
			crate::quotas::QuotaKind::Stacks,
		)],
	)
	.await?;
	if let Some(registry) = body.registry {
		registries::service::pick(&s.db, team, registry).await?;
	}

	let id = StackId::generate();
	let (compose, mut plan) = check(
		s,
		id,
		&body.compose_yaml,
		&body.env,
		&body.files,
		&BTreeMap::new(),
	)?;
	let reserved = reserve_check(s, team, id, &mut plan).await?;
	let source = body.source.unwrap_or_else(|| "raw".to_string());
	if source.len() > 120 {
		return Err(ServerError::Validation("source is too long".to_string()));
	}
	let cleared = crate::policies::check(&s.db, team, None, &facts_of(id, &source, &plan)).await?;

	let mut quota_needs = vec![crate::quotas::service::Need::one(
		crate::quotas::QuotaKind::Stacks,
	)];
	quota_needs.extend(growth_needs(totals(&reserved), (0, 0)));
	let mut tx = s.db.begin().await?;
	crate::teams::hold(&mut tx, team).await?;
	crate::quotas::service::lock_and_check(s, &mut tx, team, &quota_needs).await?;
	let stack = stacks::insert(
		&mut *tx,
		NewStack {
			id,
			project_id: project,
			environment_id: environment,
			server_id: server.id,
			name: body.name.trim().to_string(),
			slug,
			compose_yaml: body.compose_yaml,
			env: stacks::encrypt_env(&s.secrets, &body.env)?,
			files: if body.files.is_empty() {
				Vec::new()
			} else {
				stacks::encrypt_env(&s.secrets, &body.files)?
			},
			source,
			registry_id: body.registry,
			cleared,
		},
	)
	.await
	.map_err(unique_conflict)?;
	// The services' reservations are written before the quota lock is let go: the next create
	// of the team counts them.
	stacks::sync_services_in(&mut tx, stack.id, &images_of(&compose)).await?;
	stacks::set_reserved(&mut *tx, stack.id, &reserved).await?;
	tx.commit().await?;
	crate::placement::service::remember(
		&s.db,
		crate::placement::service::Kind::Stack,
		stack.id.0,
		&placed,
	)
	.await?;

	let job = if body.deploy {
		Some(start_deploy(s, &stack).await?)
	} else {
		None
	};
	audit::log(
		&s.db,
		user,
		team,
		"stack.create",
		Target::new("stack", stack.id)
			.named(&stack.slug)
			.in_project(project),
		Diff::new()
			.set("name", stack.name.clone())
			.set("source", stack.source.clone())
			.set("server_id", server.id.0)
			.set(
				"services",
				compose.services.keys().cloned().collect::<Vec<_>>(),
			)
			.set("env_keys", body.env.keys().cloned().collect::<Vec<_>>())
			.set("deployed", job.is_some()),
	)
	.await;
	Ok((stack, job))
}

/// The stacks of one environment of a project, the first when `environment`
/// is `None`; needs `read stack`.
pub async fn list(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	environment: Option<EnvironmentId>,
) -> AppResult<Vec<Stack>> {
	authorize(db, user, team, Action::Read, Resource::Stack).await?;
	scope::project(db, team, project).await?;
	let environment = environments::service::resolve(db, team, project, environment).await?;
	Ok(stacks::list_by_environment(db, environment).await?)
}

/// One stack without its variables; needs `read stack`.
pub async fn find(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: StackId,
) -> AppResult<Stack> {
	authorize(db, user, team, Action::Read, Resource::Stack).await?;
	scope::stack(db, team, project, id).await
}

/// A stack with its services, variable names and newest job. The services'
/// state is refreshed from the agent when it answers in time; needs
/// `read stack`.
pub async fn detail(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: StackId,
) -> AppResult<StackDetail> {
	let stack = find(&s.db, user, team, project, id).await?;
	let mut services = stacks::list_services(&s.db, stack.id).await?;
	if matches!(stack.status, StackStatus::Running | StackStatus::Failed)
		&& tokio::time::timeout(REFRESH_TIMEOUT, refresh(s, &stack, &mut services))
			.await
			.is_err()
	{
		tracing::debug!(stack = stack.id.0, "stack status refresh timed out");
	}
	let env = env_of(s, &stack)?;
	let inputs = effective_env(s, &stack)
		.await
		.unwrap_or_else(|_| env.clone());
	let files = files_of(s, &stack)?;
	let (warnings, missing_vars, ports) = match compose::parse_untrusted(
		&stack.compose_yaml,
		&Inputs {
			env: &inputs,
			files: &files,
		},
	) {
		Ok(c) => (
			c.warnings,
			c.missing_vars.into_iter().collect(),
			c.services
				.into_iter()
				.map(|(name, service)| (name, ports_of(&service)))
				.collect(),
		),
		Err(_) => (Vec::new(), Vec::new(), BTreeMap::new()),
	};
	let server_name = scope::resource_server(&s.db, team, stack.server_id)
		.await?
		.name;
	let job = jobs::latest_for_stack(&s.db, stack.id.0).await?;
	Ok(StackDetail {
		server_name,
		ports,
		env_keys: env.into_keys().collect(),
		services,
		warnings,
		missing_vars,
		job: job.map(|j| (j.id, j.status)),
		stack,
	})
}

fn ports_of(service: &compose::Service) -> Vec<String> {
	service
		.expose
		.iter()
		.map(
			|port| match service.ports.iter().find(|m| m.container == *port) {
				Some(m) => format!("{}:{port}", m.host),
				None => port.to_string(),
			},
		)
		.collect()
}

/// Asks the agent how each service's container is doing and stores what
/// changed. Best effort: an unreachable agent leaves the rows as they are.
async fn refresh(s: &AppState, stack: &Stack, services: &mut [StackService]) {
	let Ok(Some(server)) = servers::find(&s.db, stack.server_id).await else {
		return;
	};
	let Ok(client) = s.agents.client(s, &server).await else {
		return;
	};
	for svc in services.iter_mut() {
		let Some(container) = svc.container_id.clone() else {
			continue;
		};
		if !matches!(svc.status, ServiceStatus::Running | ServiceStatus::Failed) {
			continue;
		}
		let path = format!("/v1/containers/{container}/health");
		let Ok(report) = client
			.json::<ContainerHealth>(Method::GET, &path, None::<&()>)
			.await
		else {
			continue;
		};
		let (status, message) = observed(&report);
		let health = report.health.map(|h| match h {
			proto::HealthStatus::Starting => "starting",
			proto::HealthStatus::Healthy => "healthy",
			proto::HealthStatus::Unhealthy => "unhealthy",
			proto::HealthStatus::Unknown => "unknown",
		});
		if svc.status != status || svc.health.as_deref() != health {
			if let Err(e) =
				stacks::set_service_status(&s.db, svc.id, status, message.as_deref(), health).await
			{
				tracing::warn!(service = svc.id.0, "failed to store service state: {e}");
				continue;
			}
			svc.status = status;
			svc.status_message = message;
			svc.health = health.map(str::to_string);
		}
	}
}

/// What a container's state means for its service row.
fn observed(report: &ContainerHealth) -> (ServiceStatus, Option<String>) {
	match report.state {
		ContainerState::Exited | ContainerState::Dead => (
			ServiceStatus::Failed,
			Some(format!(
				"exited with code {}",
				report.exit_code.unwrap_or(-1)
			)),
		),
		_ if report.gave_up => (
			ServiceStatus::Failed,
			Some("keeps crashing; the agent stopped restarting it".to_string()),
		),
		_ => (ServiceStatus::Running, None),
	}
}

/// Changes the name, the compose file or the variables. The compose file is
/// checked against the resulting variables, so a change that could not
/// deploy is refused. Nothing is redeployed until [`deploy`]. Caller must
/// hold `update stack`.
pub async fn update(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: StackId,
	body: UpdateInput,
) -> AppResult<Stack> {
	authorize(&s.db, user, team, Action::Update, Resource::Stack).await?;
	let stack = scope::stack(&s.db, team, project, id).await?;
	if stack.status == StackStatus::Deleting {
		return Err(ServerError::Conflict("stack is being deleted".to_string()));
	}
	if let Change::Set(registry) = body.registry {
		registries::service::pick(&s.db, team, registry).await?;
	}

	let name = match &body.name {
		Some(name) => {
			validate_name(name)?;
			name.trim().to_string()
		}
		None => stack.name.clone(),
	};
	let yaml = body
		.compose_yaml
		.unwrap_or_else(|| stack.compose_yaml.clone());
	let mut env = env_of(s, &stack)?;
	for key in &body.env_unset {
		env.remove(key);
	}
	validate_env(&body.env_set)?;
	let values = body.env_set.values().map(String::as_str);
	crate::shared_env::service::authorize_refs(&s.db, user, team, values).await?;
	let env_set_keys: Vec<String> = body.env_set.keys().cloned().collect();
	env.extend(body.env_set);
	validate_env(&env)?;

	let services = stacks::list_services(&s.db, stack.id).await?;
	let files = files_of(s, &stack)?;
	let (compose, mut plan) = check(s, stack.id, &yaml, &env, &files, &domains_of(&services))?;
	let reserved = reserve_check(s, team, stack.id, &mut plan).await?;
	let cleared = check_stack_change(s, team, &stack, &plan).await?;

	// What the new compose file reserves is counted against the limits in the transaction that
	// writes it, beside what another request of the team reserves meanwhile.
	let mut tx = s.db.begin().await?;
	crate::teams::hold(&mut tx, team).await?;
	let have = stacks::reserved(&mut *tx, stack.id).await?;
	crate::quotas::service::lock_and_check(
		s,
		&mut tx,
		team,
		&growth_needs(totals(&reserved), have),
	)
	.await?;
	let updated = stacks::update(
		&mut *tx,
		stack.id,
		&name,
		&yaml,
		&stacks::encrypt_env(&s.secrets, &env)?,
		body.registry,
		cleared,
	)
	.await
	.map_err(unique_conflict)?;
	stacks::sync_services_in(&mut tx, stack.id, &images_of(&compose)).await?;
	stacks::set_reserved(&mut *tx, stack.id, &reserved).await?;
	tx.commit().await?;
	audit::log(
		&s.db,
		user,
		team,
		"stack.update",
		Target::new("stack", updated.id)
			.named(&updated.slug)
			.in_project(project),
		Diff::new()
			.changed("name", stack.name.clone(), updated.name.clone())
			.set(
				"compose_changed",
				stack.compose_yaml != updated.compose_yaml,
			)
			.set("env_keys_set", env_set_keys)
			.set("env_keys_unset", body.env_unset.clone()),
	)
	.await;
	Ok(updated)
}

pub(crate) async fn start_deploy(s: &AppState, stack: &Stack) -> AppResult<JobId> {
	stacks::set_status(&s.db, stack.id, StackStatus::Deploying, None).await?;
	queue_or_fail(
		s,
		JobKind::StackDeploy,
		stack,
		stack.id.0,
		"failed to queue deploy job",
	)
	.await
}

/// Queues a deploy: services whose translated spec changed are replaced, the
/// others are left running. Caller must hold `update stack`.
pub async fn deploy(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: StackId,
) -> AppResult<(Stack, JobId)> {
	authorize(&s.db, user, team, Action::Update, Resource::Stack).await?;
	let mut stack = scope::stack(&s.db, team, project, id).await?;
	if stack.status == StackStatus::Deleting {
		return Err(ServerError::Conflict("stack is being deleted".to_string()));
	}
	let mut plan = planned(s, &stack).await?;
	check_deploy_rules(s, team, &stack).await?;
	let reserved = reserve_check(s, team, stack.id, &mut plan).await?;
	crate::quotas::service::check_deploy(s, team, "stack").await?;
	stacks::set_reserved(&s.db, stack.id, &reserved).await?;

	let job = start_deploy(s, &stack).await?;
	stack.status = StackStatus::Deploying;
	stack.status_message = None;
	audit::log(
		&s.db,
		user,
		team,
		"stack.deploy",
		Target::new("stack", stack.id)
			.named(&stack.slug)
			.in_project(project),
		Diff::new().set("job_id", job.0),
	)
	.await;
	Ok((stack, job))
}

/// Queues the stop of every container of the stack; the agent will not
/// restart them. Caller must hold `update stack`.
pub async fn stop(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: StackId,
) -> AppResult<(Stack, JobId)> {
	authorize(&s.db, user, team, Action::Update, Resource::Stack).await?;
	let stack = scope::stack(&s.db, team, project, id).await?;
	if stack.status == StackStatus::Deleting {
		return Err(ServerError::Conflict("stack is being deleted".to_string()));
	}
	let job = stacks::enqueue(s, JobKind::StackStop, &stack, stack.id.0).await?;
	audit::log(
		&s.db,
		user,
		team,
		"stack.stop",
		Target::new("stack", stack.id)
			.named(&stack.slug)
			.in_project(project),
		Diff::new().set("job_id", job.0),
	)
	.await;
	Ok((stack, job))
}

/// Recreates one service from the stack's current configuration, whether or
/// not its spec changed. Caller must hold `update stack`.
pub async fn restart_service(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: StackId,
	service: &str,
) -> AppResult<(StackService, JobId)> {
	authorize(&s.db, user, team, Action::Update, Resource::Stack).await?;
	let stack = scope::stack(&s.db, team, project, id).await?;
	let svc = service_row(&s.db, &stack, service).await?;
	if stack.status == StackStatus::Deleting {
		return Err(ServerError::Conflict("stack is being deleted".to_string()));
	}
	let job = stacks::enqueue(s, JobKind::StackRestartService, &stack, svc.id.0).await?;
	audit::log(
		&s.db,
		user,
		team,
		"stack.restart",
		Target::new("stack", stack.id)
			.named(&stack.slug)
			.in_project(project),
		Diff::new().set("service", svc.name.clone()),
	)
	.await;
	Ok((svc, job))
}

/// What a delete did to the stack.
pub struct Removed {
	/// The row as the delete left it: `deleting`, and gone when `left_on` is set.
	pub stack: Stack,
	/// The removal job; none for a forced delete.
	pub job: Option<JobId>,
	/// The server whose containers, network and volumes were not removed, for a forced delete.
	pub left_on: Option<String>,
}

/// Marks the stack `deleting` and queues the removal of its containers and
/// network; `purge_volumes` also deletes its volumes. The row disappears when
/// the job finishes. With `force` (the stack's slug, typed exactly) and a server that does not
/// answer at this moment, the row goes at once and everything stays where it is: the removal
/// job could only fail. A server that answers is treated as usual. Caller must hold
/// `delete stack`.
pub async fn remove(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: StackId,
	purge_volumes: bool,
	force: Option<&str>,
) -> AppResult<Removed> {
	authorize(&s.db, user, team, Action::Delete, Resource::Stack).await?;
	let mut stack = scope::stack(&s.db, team, project, id).await?;
	let left_on = crate::applications::service::forced_on_dead_server(
		s,
		team,
		stack.server_id,
		force,
		&stack.slug,
		"stack's slug",
	)
	.await?;

	stacks::set_status(&s.db, stack.id, StackStatus::Deleting, None).await?;
	stack.status = StackStatus::Deleting;
	stack.status_message = None;
	let mut diff = Diff::new()
		.set("name", stack.name.clone())
		.set("purge_volumes", purge_volumes);
	let mut job = None;
	if let Some(server) = &left_on {
		crate::jobs::worker::cancel_active(s, LockKey::Stack(stack.id)).await?;
		stacks::delete(&s.db, stack.id).await?;
		diff = diff
			.set("containers_removed", false)
			.set("server", server.clone());
	} else {
		let kind = if purge_volumes {
			JobKind::StackPurge
		} else {
			JobKind::StackRemove
		};
		job = Some(queue_or_fail(s, kind, &stack, stack.id.0, "failed to queue remove job").await?);
	}
	audit::log(
		&s.db,
		user,
		team,
		"stack.delete",
		Target::new("stack", stack.id)
			.named(&stack.slug)
			.in_project(project),
		diff,
	)
	.await;
	Ok(Removed {
		stack,
		job,
		left_on,
	})
}

async fn service_row(db: &PgPool, stack: &Stack, name: &str) -> AppResult<StackService> {
	stacks::find_service(db, stack.id, name)
		.await?
		.filter(|svc| svc.status != ServiceStatus::Removing)
		.ok_or(ServerError::NotFound)
}

/// Routes `host` to a service of the stack. `port` is the container port;
/// it may be left out when the service exposes exactly one. Takes effect on
/// the next deploy. Caller must hold `update stack`.
#[allow(clippy::too_many_arguments)]
pub async fn set_domain(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: StackId,
	service: &str,
	host: &str,
	port: Option<u16>,
) -> AppResult<StackService> {
	authorize(&s.db, user, team, Action::Update, Resource::Stack).await?;
	let stack = scope::stack(&s.db, team, project, id).await?;
	let svc = service_row(&s.db, &stack, service).await?;

	let host = host.trim().to_ascii_lowercase();
	if !validate::hostname(&host) {
		return Err(ServerError::Validation("invalid hostname".to_string()));
	}
	let env = env_of(s, &stack)?;
	let mut domains = domains_of(&stacks::list_services(&s.db, stack.id).await?);
	domains.insert(
		svc.name.clone(),
		Domain {
			host: host.clone(),
			port,
		},
	);
	let files = files_of(s, &stack)?;
	let (_, plan) = check(s, stack.id, &stack.compose_yaml, &env, &files, &domains)?;
	let _cleared = check_stack_change(s, team, &stack, &plan).await?;

	let mut tx = s.db.begin().await?;
	crate::domains::claim_host(
		&s.db,
		&mut tx,
		team,
		stack.server_id,
		&host,
		crate::domains::Claimant::StackService(svc.id),
	)
	.await?;
	stacks::set_domain(&mut *tx, svc.id, Some(&host), port.map(i32::from))
		.await
		.map_err(unique_conflict)?;
	tx.commit().await?;
	audit::log(
		&s.db,
		user,
		team,
		"stack.domain.set",
		Target::new("stack", stack.id)
			.named(&stack.slug)
			.in_project(project),
		Diff::new()
			.set("service", svc.name.clone())
			.set("host", host.clone())
			.set("port", port),
	)
	.await;
	service_row(&s.db, &stack, service).await
}

/// Stops routing a hostname to the service. Takes effect on the next deploy.
/// Caller must hold `update stack`.
pub async fn clear_domain(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: StackId,
	service: &str,
) -> AppResult<StackService> {
	authorize(&s.db, user, team, Action::Update, Resource::Stack).await?;
	let stack = scope::stack(&s.db, team, project, id).await?;
	let svc = service_row(&s.db, &stack, service).await?;
	stacks::set_domain(&s.db, svc.id, None, None).await?;
	audit::log(
		&s.db,
		user,
		team,
		"stack.domain.clear",
		Target::new("stack", stack.id)
			.named(&stack.slug)
			.in_project(project),
		Diff::new().set("service", svc.name.clone()),
	)
	.await;
	service_row(&s.db, &stack, service).await
}

/// One service's container log from its agent. `tail` is capped at 5000
/// lines. Needs `read stack`; the service must have a container.
#[allow(clippy::too_many_arguments)]
pub async fn service_logs(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: StackId,
	service: &str,
	tail: u32,
	follow: bool,
) -> AppResult<BoxStream<'static, Result<proto::Event, FleetError>>> {
	let stack = find(&s.db, user, team, project, id).await?;
	let svc = service_row(&s.db, &stack, service).await?;
	let Some(container_id) = svc.container_id.as_deref() else {
		return Err(ServerError::Validation(
			"service is not running".to_string(),
		));
	};
	let server = scope::resource_server(&s.db, team, stack.server_id).await?;
	let client = s.agents.client(s, &server).await?;
	let path = format!(
		"/v1/containers/{container_id}/logs?tail={}&follow={follow}",
		tail.min(MAX_TAIL)
	);
	Ok(client.stream(Method::GET, &path, None::<&()>).await?)
}

/// The state a freshly deployed service row gets.
pub(super) fn deployed_state<'a>(container: &'a str, hash: &'a str) -> ServiceState<'a> {
	ServiceState {
		status: ServiceStatus::Running,
		message: None,
		container_id: Some(container),
		health: None,
		spec_hash: Some(hash),
	}
}
