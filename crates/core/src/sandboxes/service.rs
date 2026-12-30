//! What a caller, a person or a token, may do with a team's sandboxes. The JSON API, the pages
//! and the MCP tools all come here.

use std::time::Duration;

use axum::body::Bytes;
use axum::http::Method;
use outbound::allow::Rule;
use proto::sandbox::{
	SANDBOX_MAX_CMD, SANDBOX_MAX_EXEC_S, SANDBOX_MAX_FILE, SandboxAllow, SandboxBlocked,
	SandboxBlocks, SandboxExec, SandboxExecResult, SandboxFiles, SandboxInjection, SandboxProxy,
	SandboxSpec,
};
use proto::{VolumeMount, VolumeSource};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use super::{
	DEFAULT_CPU, DEFAULT_EXEC_TIMEOUT_S, DEFAULT_IDLE_S, DEFAULT_LIFETIME_S, DEFAULT_MEMORY_MB,
	DEFAULT_PIDS, Injected, MAX_LIFETIME_S, RUNTIMES, Sandbox, SandboxNetwork, Status, Workspace,
	container_name, templates::TEMPLATES,
};
use crate::agents::Launch;
use crate::agents::{AgentClient, AgentTerminal};
use crate::audit::{self, Diff, Target};
use crate::auth::permission::{Action, Resource, authorize};
use crate::auth::tokens::{Ceiling, Scope};
use crate::error::{AppResult, ServerError};
use crate::ids::{EnvironmentId, ProjectId, SandboxId, ServerId, TeamId, UserId, VolumeId};
use crate::quotas::{self, QuotaKind, service::Need};
use crate::secret_providers::redact::Redactor;
use crate::secret_providers::session::{Session, Values};
use crate::servers::Server;
use crate::shared_env::resolve::{self, RefScope};
use crate::state::AppState;
pub use crate::terminal::service::Caller;

/// Pulling an image is part of a create.
pub const CREATE_LIMIT: Duration = Duration::from_mins(10);
/// What the agent may take for a command beyond the command's own time limit.
const EXEC_GRACE: Duration = Duration::from_secs(30);
const FILE_LIMIT: Duration = Duration::from_secs(90);
const NETWORK_LIMIT: Duration = Duration::from_secs(20);
const RESOLVE_LIMIT: Duration = Duration::from_secs(3);
pub const DELETE_LIMIT: Duration = Duration::from_secs(60);
const MAX_VARIABLES: usize = 100;
const MAX_VARIABLE_BYTES: usize = 64 * 1024;
/// The longest command line the audit log keeps.
const AUDITED_CMD: usize = 4096;

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Variable {
	pub key: String,
	pub value: String,
	/// With it the sandbox holds a placeholder, and the proxy puts the value into requests to
	/// one host.
	pub inject: Option<Inject>,
}

/// Where the value of a variable goes.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Inject {
	/// A name of the allow list, with `:port` when it is not 443.
	pub host: String,
	/// `Authorization` when left out.
	pub header: Option<String>,
}

/// A request to create a sandbox. Everything but what to run has a default.
#[derive(Debug, Clone, Default, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct NewSandbox {
	pub name: Option<String>,
	/// The team's local server when absent.
	pub server_id: Option<ServerId>,
	/// A built-in image's name; `image` for any other.
	pub template: Option<String>,
	pub image: Option<String>,
	pub runtime: Option<String>,
	#[serde(default)]
	pub network: SandboxNetwork,
	/// The hosts an allowlist sandbox may reach: `name`, `*.name`, each with an optional
	/// `:port`.
	#[serde(default)]
	pub allow: Vec<String>,
	/// Cores.
	pub cpu: Option<f64>,
	pub memory_mb: Option<i32>,
	pub pids_limit: Option<i32>,
	pub idle_timeout_s: Option<i32>,
	pub lifetime_s: Option<i32>,
	#[serde(default)]
	pub workspace: Workspace,
	/// A value may hold `${{secret.<provider>.<ref>}}`, read in `secrets_environment_id`.
	#[serde(default)]
	pub env: Vec<Variable>,
	/// The environment whose secret providers the variables read from.
	pub secrets_environment_id: Option<EnvironmentId>,
}

/// Authorizes `caller` for `action` on the team's sandboxes. A token was already held to its
/// scopes and team by the API's gate.
async fn allow(db: &PgPool, caller: &Caller, team: TeamId, action: Action) -> AppResult<()> {
	if let Some(grant) = &caller.grant
		&& (grant.team != team || grant.is_limited())
	{
		return Err(ServerError::NotFound);
	}
	authorize(db, caller.user, team, action, Resource::Sandbox).await
}

/// A token needs `scope` on top of the route's own.
fn token_has(caller: &Caller, scope: Scope) -> AppResult<()> {
	match &caller.grant {
		Some(grant) if !grant.allows(scope) => Err(ServerError::MissingScope(scope.as_str())),
		_ => Ok(()),
	}
}

async fn one(db: &PgPool, team: TeamId, id: SandboxId) -> AppResult<Sandbox> {
	super::find(db, team, id)
		.await?
		.ok_or(ServerError::NotFound)
}

/// # Errors
/// `NotFound` outside the team, `Forbidden` without `read sandbox`.
pub async fn list(s: &AppState, caller: &Caller, team: TeamId) -> AppResult<Vec<Sandbox>> {
	allow(&s.db, caller, team, Action::Read).await?;
	Ok(super::list(&s.db, team).await?)
}

/// # Errors
/// As [`list`]; `NotFound` for a sandbox that is not the team's.
pub async fn get(s: &AppState, caller: &Caller, team: TeamId, id: SandboxId) -> AppResult<Sandbox> {
	allow(&s.db, caller, team, Action::Read).await?;
	one(&s.db, team, id).await
}

fn invalid(message: impl Into<String>) -> ServerError {
	ServerError::Validation(message.into())
}

fn check_name(name: &str) -> AppResult<()> {
	let plain = name
		.bytes()
		.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
	if !plain || matches!(name, "" | "." | "..") || name.len() > 60 {
		return Err(invalid(
			"a name is 1 to 60 letters, digits, dashes, underscores and dots",
		));
	}
	Ok(())
}

/// The image of the template or the reference asked for.
fn image_of(new: &NewSandbox) -> AppResult<&str> {
	match (&new.template, &new.image) {
		(Some(name), None) => TEMPLATES
			.iter()
			.find(|t| t.name == name)
			.map(|t| t.image)
			.ok_or_else(|| {
				let names: Vec<&str> = TEMPLATES.iter().map(|t| t.name).collect();
				invalid(format!("the templates are {}", names.join(", ")))
			}),
		(None, Some(image)) => {
			let plain = image
				.bytes()
				.all(|b| b.is_ascii_alphanumeric() || b"./-_:@".contains(&b));
			let first = image.bytes().next();
			if !plain
				|| image.len() > 255
				|| !first.is_some_and(|b| b.is_ascii_alphanumeric())
				|| image.starts_with("localhost/")
			{
				return Err(invalid("that is not an image reference from a registry"));
			}
			Ok(image)
		}
		_ => Err(invalid("name a template or an image, one of the two")),
	}
}

/// A sandbox's limits, checked, with the defaults filled in.
struct Limits {
	memory_mb: i32,
	cpu_millis: i32,
	pids: i32,
	idle_s: i32,
	lifetime_s: i32,
}

fn limits_of(new: &NewSandbox, ceiling: Option<&Ceiling>) -> AppResult<Limits> {
	let top = ceiling.cloned().unwrap_or_default();
	// A default above the token's ceiling is the ceiling; a value asked for above it is refused.
	let memory_mb = new.memory_mb.unwrap_or_else(|| {
		top.memory_mb
			.map_or(DEFAULT_MEMORY_MB, |m| m.min(DEFAULT_MEMORY_MB))
	});
	if !(32..=1 << 20).contains(&memory_mb) {
		return Err(invalid("memory is between 32 MB and 1 TB"));
	}
	let cpu = new
		.cpu
		.unwrap_or_else(|| top.cpu.map_or(DEFAULT_CPU, |c| c.min(DEFAULT_CPU)));
	let millis = quotas::guard::cpu_millis_of("sandbox", cpu)?;
	if !(100..=256_000).contains(&millis) {
		return Err(invalid("CPU is between 0.1 and 256 cores"));
	}
	let pids = new.pids_limit.unwrap_or(DEFAULT_PIDS);
	if !(16..=4096).contains(&pids) {
		return Err(invalid("the process limit is between 16 and 4096"));
	}
	let lifetime_s = new.lifetime_s.unwrap_or_else(|| {
		top.lifetime_s
			.map_or(DEFAULT_LIFETIME_S, |l| l.min(DEFAULT_LIFETIME_S))
	});
	if !(10..=MAX_LIFETIME_S).contains(&lifetime_s) {
		return Err(invalid("the lifetime is between 10 seconds and 24 hours"));
	}
	let idle_s = new.idle_timeout_s.unwrap_or(DEFAULT_IDLE_S);
	check_idle(idle_s)?;
	if top.cpu.is_some_and(|c| cpu > c) {
		return Err(above("CPU"));
	}
	if top.memory_mb.is_some_and(|m| memory_mb > m) {
		return Err(above("memory"));
	}
	if top.lifetime_s.is_some_and(|l| lifetime_s > l) {
		return Err(above("lifetime"));
	}
	Ok(Limits {
		memory_mb,
		cpu_millis: i32::try_from(millis).map_err(|_| invalid("CPU is at most 256 cores"))?,
		pids,
		idle_s,
		lifetime_s,
	})
}

fn above(what: &str) -> ServerError {
	ServerError::Conflict(format!(
		"that is more {what} than this token's sandboxes may have"
	))
}

fn ceiling_of(caller: &Caller) -> Option<&Ceiling> {
	caller.grant.as_ref()?.ceiling.as_ref()
}

/// Refuses a sandbox that reaches further than the caller's token may make one: using it is
/// reaching as far.
fn within_ceiling(caller: &Caller, network: SandboxNetwork, runtime: &str) -> AppResult<()> {
	let Some(ceiling) = ceiling_of(caller) else {
		return Ok(());
	};
	if !ceiling.reaches(network) {
		return Err(ServerError::Conflict(format!(
			"this token's sandboxes may not have the {} network",
			network.as_str()
		)));
	}
	if !ceiling.runs_in(runtime) {
		return Err(ServerError::Conflict(format!(
			"this token's sandboxes may not use the {runtime} runtime class"
		)));
	}
	Ok(())
}

fn may_choose_hosts(caller: &Caller) -> AppResult<()> {
	if ceiling_of(caller).is_some_and(|c| !c.edit_allow_list) {
		return Err(ServerError::Conflict(
			"this token may not choose the hosts of an allow list".to_owned(),
		));
	}
	Ok(())
}

/// Headers that say where a request goes or how it is framed: a credential goes in none.
const NOT_FOR_CREDENTIALS: [&str; 9] = [
	"host",
	"content-length",
	"transfer-encoding",
	"connection",
	"upgrade",
	"te",
	"trailer",
	"range",
	"accept-encoding",
];

/// The host, port and header a variable's credential goes to.
struct CredentialTarget {
	host: String,
	port: u16,
	header: String,
}

fn injection_target(variable: &Variable, rules: &[Rule]) -> AppResult<Option<CredentialTarget>> {
	let Some(inject) = &variable.inject else {
		return Ok(None);
	};
	let key = &variable.key;
	let text = inject.host.trim();
	let rule = Rule::parse(text)
		.ok()
		.filter(|r| !r.below)
		.ok_or_else(|| invalid(format!("{key}: a credential goes to one host name")))?;
	let port = rule.port.unwrap_or(443);
	if !rules.iter().any(|r| r.allows(&rule.host, port)) {
		return Err(invalid(format!(
			"{key}: {} is not on the allow list",
			rule.host
		)));
	}
	let header = inject.header.as_deref().unwrap_or("Authorization");
	let plain = !header.is_empty()
		&& header.len() <= 100
		&& header
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
	let lower = header.to_ascii_lowercase();
	if !plain || NOT_FOR_CREDENTIALS.contains(&lower.as_str()) || lower.starts_with("proxy-") {
		return Err(invalid(format!(
			"{key}: a credential goes in a request header such as Authorization or x-api-key"
		)));
	}
	if resolve::refs(&variable.value).is_empty() {
		return Err(invalid(format!(
			"{key}: only a secret is put into requests, write it as ${{{{secret.<provider>.<ref>}}}}"
		)));
	}
	Ok(Some(CredentialTarget {
		host: rule.host,
		port,
		header: header.to_owned(),
	}))
}

/// Each injected variable's place among the variables, and where its value goes.
type Targets = Vec<(usize, CredentialTarget)>;

/// The allow list and the credential targets, checked against each other.
fn network_of(new: &NewSandbox) -> AppResult<(Vec<String>, Targets)> {
	if new.network != SandboxNetwork::Allowlist {
		if !new.allow.is_empty() || new.env.iter().any(|v| v.inject.is_some()) {
			return Err(invalid(
				"an allow list and injected credentials need the allowlist network",
			));
		}
		return Ok((Vec::new(), Vec::new()));
	}
	let allow = outbound::allow::normalize(&new.allow).map_err(invalid)?;
	let rules: Vec<Rule> = allow.iter().filter_map(|r| Rule::parse(r).ok()).collect();
	let mut targets = Vec::new();
	for (i, variable) in new.env.iter().enumerate() {
		if let Some(target) = injection_target(variable, &rules)? {
			targets.push((i, target));
		}
	}
	Ok((allow, targets))
}

/// podkit's and every server's own addresses, which the proxy refuses though they are public.
async fn own_addresses(s: &AppState) -> AppResult<Vec<std::net::IpAddr>> {
	let mut names: Vec<String> = sqlx::query_scalar("SELECT DISTINCT hostname::TEXT FROM servers")
		.fetch_all(&s.db)
		.await?;
	names.extend(
		s.config
			.public_url
			.as_deref()
			.and_then(|u| url::Url::parse(u).ok())
			.and_then(|u| u.host_str().map(str::to_owned)),
	);
	let found = futures_util::future::join_all(names.iter().map(|name| {
		tokio::time::timeout(RESOLVE_LIMIT, tokio::net::lookup_host((name.as_str(), 0)))
	}))
	.await;
	let mut addresses: Vec<std::net::IpAddr> = found
		.into_iter()
		.filter_map(|r| r.ok()?.ok())
		.flatten()
		.map(|a| a.ip())
		.collect();
	addresses.sort();
	addresses.dedup();
	Ok(addresses)
}

fn check_idle(idle_s: i32) -> AppResult<()> {
	if (10..=MAX_LIFETIME_S).contains(&idle_s) {
		Ok(())
	} else {
		Err(invalid(
			"the idle timeout is between 10 seconds and 24 hours",
		))
	}
}

fn check_variables(env: &[Variable]) -> AppResult<()> {
	if env.len() > MAX_VARIABLES {
		return Err(invalid("a sandbox has at most 100 variables"));
	}
	let mut seen = std::collections::BTreeSet::new();
	for v in env {
		let plain = v
			.key
			.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
			&& v.key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
			&& v.key.len() <= 255;
		if !plain {
			return Err(invalid(format!("{:?} is not a variable name", v.key)));
		}
		if v.value.len() > MAX_VARIABLE_BYTES || v.value.contains('\0') {
			return Err(invalid(format!("the value of {} is too long", v.key)));
		}
		if !seen.insert(&v.key) {
			return Err(invalid(format!("{} is set twice", v.key)));
		}
		if resolve::refs(&v.value)
			.iter()
			.any(|r| r.scope != RefScope::Secret)
		{
			return Err(invalid(format!(
				"{}: a sandbox's variables can refer to secrets only",
				v.key
			)));
		}
	}
	Ok(())
}

/// The variables with their secrets read, the values read, and the references named.
struct Resolved {
	env: Vec<(String, String)>,
	values: Values,
	references: Vec<String>,
}

/// Reads the secret references of `env` under the rules of an environment variable: who may
/// set one, from a provider assigned to the environment.
async fn resolve_variables(
	s: &AppState,
	caller: &Caller,
	team: TeamId,
	environment: Option<EnvironmentId>,
	env: &[Variable],
) -> AppResult<Resolved> {
	let mut wanted = Vec::new();
	for v in env {
		for r in resolve::refs(&v.value) {
			wanted.push((format!("env var {}", v.key), r));
		}
	}
	let mut out = Resolved {
		env: env
			.iter()
			.map(|v| (v.key.clone(), v.value.clone()))
			.collect(),
		values: Values::new(),
		references: Vec::new(),
	};
	if wanted.is_empty() {
		return Ok(out);
	}
	// The sandbox can print what it was given back to whoever runs commands in it.
	crate::shared_env::service::authorize_refs(
		&s.db,
		caller.user,
		team,
		env.iter().map(|v| v.value.as_str()),
	)
	.await?;
	authorize(&s.db, caller.user, team, Action::Create, Resource::EnvVar).await?;
	let environment = environment.ok_or_else(|| {
		invalid("name secrets_environment_id, whose secret providers the variables read from")
	})?;
	let project: ProjectId = sqlx::query_scalar(
		"SELECT p.id FROM environments e JOIN projects p ON p.id = e.project_id
		WHERE e.id = $1 AND p.team_id = $2",
	)
	.bind(environment)
	.bind(team)
	.fetch_optional(&s.db)
	.await?
	.ok_or(ServerError::NotFound)?;
	let values = Session::default()
		.fetch(s, project, environment, &wanted)
		.await
		.map_err(|e| invalid(e.to_string()))?;
	for (_, value) in &mut out.env {
		*value = resolve::fill(value, &values);
	}
	out.references = wanted
		.iter()
		.filter_map(|(_, r)| Some(format!("{}.{}", r.name, r.field?)))
		.collect();
	out.values = values;
	out.references.sort();
	out.references.dedup();
	Ok(out)
}

/// Puts a placeholder where an injected variable's value was and returns the credentials for
/// the proxy, with the variable each came from. `written` are the variables as given, whose
/// references name the secrets each value is made of.
fn hide(
	env: &mut [(String, String)],
	targets: Vec<(usize, CredentialTarget)>,
	written: &[Variable],
	values: &Values,
) -> AppResult<Vec<(String, SandboxInjection)>> {
	targets
		.into_iter()
		.map(|(i, target)| {
			let (key, value) = &mut env[i];
			let masks: Vec<String> = resolve::refs(&written[i].value)
				.iter()
				.map(|r| resolve::fill(&r.to_string(), values))
				.collect();
			// A shorter one could not be masked without masking ordinary words.
			if masks.iter().any(|secret| secret.len() < 8)
				|| axum::http::HeaderValue::from_str(value).is_err()
			{
				return Err(invalid(format!(
					"{key}: its value cannot go in a header: printable ASCII, with secrets of at least 8 characters"
				)));
			}
			let placeholder = format!("podkit-secret-{}", crypto::generate_token(16));
			let injection = SandboxInjection {
				host: target.host,
				port: target.port,
				header: target.header,
				value: std::mem::replace(value, placeholder.clone()),
				placeholder,
				masks,
			};
			Ok((key.clone(), injection))
		})
		.collect()
}

/// What the workspace asked for becomes: a mount, and a file to copy in once it runs.
struct Mounted {
	volume: Option<VolumeMount>,
	copy: Option<(String, String)>,
}

fn workspace_path(path: &str) -> AppResult<()> {
	let plain = path.starts_with('/')
		&& path != "/"
		&& path.len() <= 255
		&& !path.contains([':', '\0', '\n'])
		&& path[1..]
			.split('/')
			.all(|part| !matches!(part, "" | "." | ".."))
		&& !["/proc", "/sys", "/dev"]
			.iter()
			.any(|p| path == *p || path.starts_with(&format!("{p}/")));
	if plain {
		Ok(())
	} else {
		Err(invalid(
			"the workspace path is an absolute folder other than /, without .. or :",
		))
	}
}

async fn resolve_workspace(
	s: &AppState,
	caller: &Caller,
	team: TeamId,
	server: &Server,
	memory_mb: i32,
	workspace: &Workspace,
) -> AppResult<Mounted> {
	let mut mounted = Mounted {
		volume: None,
		copy: None,
	};
	let mount = |name: String, path: &str, read_only, source| VolumeMount {
		name,
		path: path.to_owned(),
		read_only,
		source,
	};
	match workspace {
		Workspace::None => {}
		Workspace::Tmpfs { size_mb, path } => {
			workspace_path(path)?;
			if *size_mb == 0 || i64::from(*size_mb) > i64::from(memory_mb) {
				return Err(invalid(
					"a tmpfs counts against memory: between 1 MB and the sandbox's memory",
				));
			}
			mounted.volume = Some(mount(
				"workspace".to_owned(),
				path,
				false,
				VolumeSource::Tmpfs { size_mb: *size_mb },
			));
		}
		Workspace::Volume { volume_id, path } => {
			workspace_path(path)?;
			// Code nobody trusts reads and writes it.
			token_has(caller, Scope::Write)?;
			authorize(&s.db, caller.user, team, Action::Update, Resource::Volume).await?;
			let volume = volume_of(&s.db, team, *volume_id).await?;
			match volume.kind.as_str() {
				"file" => {
					// Commands in the sandbox print it back.
					token_has(caller, Scope::ReadSensitive)?;
					let content = crate::volumes::content(&s.db, &s.secrets, *volume_id).await?;
					mounted.copy = Some((path.clone(), content));
				}
				"data" if volume.server_id == Some(server.id) => {
					crate::buckets::refuse_volume(&s.db, *volume_id).await?;
					mounted.volume = Some(mount(volume.name, path, false, VolumeSource::Named));
				}
				"data" => {
					return Err(invalid(format!(
						"that volume is not on server {}",
						server.name
					)));
				}
				_ => return Err(invalid("a sandbox mounts a data or a file volume")),
			}
		}
		Workspace::Source {
			source_id,
			subpath,
			path,
			writable,
		} => {
			workspace_path(path)?;
			token_has(caller, Scope::Write)?;
			authorize(&s.db, caller.user, team, Action::Create, Resource::Volume).await?;
			let subpath = crate::volume_sources::check_subpath(subpath)?;
			let mut conn = s.db.acquire().await?;
			let source = crate::volume_sources::granted(&mut conn, *source_id, team).await?;
			if source.server_id != server.id {
				return Err(invalid(format!(
					"that volume source is not on server {}",
					server.name
				)));
			}
			if *writable && source.read_only {
				return Err(invalid("that volume source is read-only"));
			}
			mounted.volume = Some(mount(
				format!("source:{}", source.id),
				path,
				!writable,
				source.folder(team, &subpath),
			));
		}
	}
	Ok(mounted)
}

#[derive(sqlx::FromRow)]
struct TeamVolume {
	name: String,
	kind: String,
	server_id: Option<ServerId>,
}

async fn volume_of(db: &PgPool, team: TeamId, id: VolumeId) -> AppResult<TeamVolume> {
	sqlx::query_as(
		"SELECT v.name::TEXT AS name, v.kind::TEXT AS kind, v.server_id FROM volumes v
		JOIN environments e ON e.id = v.environment_id
		JOIN projects p ON p.id = e.project_id
		WHERE v.id = $1 AND p.team_id = $2 AND v.deleting_since IS NULL",
	)
	.bind(id)
	.bind(team)
	.fetch_optional(db)
	.await?
	.ok_or(ServerError::NotFound)
}

async fn default_server(db: &PgPool, team: TeamId) -> AppResult<ServerId> {
	sqlx::query_scalar::<_, i64>(
		"SELECT id FROM servers WHERE team_id = $1 ORDER BY is_local DESC, id LIMIT 1",
	)
	.bind(team)
	.fetch_optional(db)
	.await?
	.map(ServerId)
	.ok_or(ServerError::ServerNotFound)
}

/// The agent's health, refused when it cannot run sandboxes.
async fn capable(client: &AgentClient, server: &Server) -> AppResult<proto::Health> {
	let health = client.health().await?;
	if !health
		.features
		.iter()
		.any(|f| f == proto::FEATURE_SANDBOXES)
	{
		return Err(ServerError::Conflict(format!(
			"the agent on server {} (version {}) is too old for sandboxes: update podkit-agent",
			server.name, health.version
		)));
	}
	Ok(health)
}

/// Creates a sandbox and answers once it runs. The work goes on when the caller goes away.
///
/// # Errors
/// `Forbidden` without `create sandbox`; a refused limit, class, image, workspace or secret;
/// the server's own reason when it cannot make the container.
#[allow(clippy::too_many_lines, reason = "one create, checked and then made")]
pub async fn create(
	s: &AppState,
	caller: &Caller,
	team: TeamId,
	new: NewSandbox,
) -> AppResult<Sandbox> {
	allow(&s.db, caller, team, Action::Create).await?;
	let image = image_of(&new)?.to_owned();
	let _cleared =
		crate::policies::check(&s.db, team, None, &[crate::policies::Fact::Image(&image)]).await?;
	let ceiling = ceiling_of(caller);
	let limits = limits_of(&new, ceiling)?;
	check_variables(&new.env)?;
	let (allowed_hosts, targets) = network_of(&new)?;
	if !allowed_hosts.is_empty() {
		may_choose_hosts(caller)?;
	}
	if let Some(name) = &new.name {
		check_name(name)?;
	}
	let server = match new.server_id {
		Some(id) => id,
		None => default_server(&s.db, team).await?,
	};
	let server = crate::scope::placeable_server(&s.db, team, server).await?;
	let client = s.agents.client(s, &server).await?;
	let health = capable(&client, &server).await?;
	if new.network == SandboxNetwork::Allowlist {
		supports_allowlist(&health, &server)?;
	}
	let mut allowed = super::allowed_runtimes(&s.db, team).await?;
	if let Some(classes) = ceiling.map(|c| &c.runtimes).filter(|c| !c.is_empty()) {
		let team_allows = allowed.take();
		allowed = Some(
			classes
				.iter()
				.filter(|c| team_allows.as_ref().is_none_or(|a| a.contains(c)))
				.cloned()
				.collect(),
		);
	}
	let runtime = super::choose_runtime(
		&server.name,
		new.runtime.as_deref(),
		&health,
		allowed.as_deref(),
	)
	.map_err(ServerError::Conflict)?;
	within_ceiling(caller, new.network, &runtime)?;
	let mounted =
		resolve_workspace(s, caller, team, &server, limits.memory_mb, &new.workspace).await?;
	let mut resolved =
		resolve_variables(s, caller, team, new.secrets_environment_id, &new.env).await?;
	let inject = hide(&mut resolved.env, targets, &new.env, &resolved.values)?;
	// An injected variable holds a placeholder: the code cannot read its secret.
	let reads_secrets = new
		.env
		.iter()
		.any(|v| v.inject.is_none() && resolve::holds_secret(&v.value));
	let injections: Vec<Injected> = inject
		.iter()
		.map(|(variable, i)| Injected {
			variable: variable.clone(),
			host: if i.port == 443 {
				i.host.clone()
			} else {
				format!("{}:{}", i.host, i.port)
			},
			header: i.header.clone(),
		})
		.collect();
	let proxy = if new.network == SandboxNetwork::Allowlist {
		Some(SandboxProxy {
			allow: allowed_hosts.clone(),
			refused: own_addresses(s).await?,
			inject: inject.into_iter().map(|(_, i)| i).collect(),
		})
	} else {
		None
	};
	let sealed = if resolved.values.is_empty() {
		None
	} else {
		let secrets: Vec<&String> = resolved.values.values().collect();
		let json = serde_json::to_string(&secrets).map_err(|_| ServerError::Internal)?;
		Some(s.secrets.encrypt(&json).map_err(|e| {
			tracing::error!("sealing a sandbox's secrets: {e}");
			ServerError::Internal
		})?)
	};

	let id = SandboxId::generate();
	let name = new.name.clone().unwrap_or_else(|| short_name(id));
	let record = Record {
		id,
		name: &name,
		image: &image,
		runtime: &runtime,
		new: &new,
		allow: &allowed_hosts,
		injections: &injections,
		limits: &limits,
		secrets: sealed,
		reads_secrets,
	};
	book(s, caller, team, server.id, record).await?;

	audit::log(
		&s.db,
		caller.user,
		team,
		"sandbox.create",
		Target::new("sandbox", id).named(&name),
		Diff::new()
			.set("server", server.name.as_str())
			.set("image", image.as_str())
			.set("runtime", runtime.as_str())
			.set("network", new.network.as_str())
			.set("allow", allowed_hosts.join(", "))
			.set(
				"injected",
				injections
					.iter()
					.map(|i| format!("{} to {} {}", i.variable, i.host, i.header))
					.collect::<Vec<_>>()
					.join(", "),
			)
			.set("secrets", resolved.references.join(", ")),
	)
	.await;

	let owner = super::instance_id(&s.db).await?;
	let spec = SandboxSpec {
		name: container_name(id),
		owner,
		builtin: TEMPLATES.iter().any(|t| t.image == image),
		image,
		runtime,
		env: resolved.env,
		memory_bytes: i64::from(limits.memory_mb) << 20,
		cpu_cores: f64::from(limits.cpu_millis) / 1000.0,
		pids_limit: i64::from(limits.pids),
		lifetime_s: u64::from(limits.lifetime_s.unsigned_abs()),
		network: new.network,
		egress: None,
		workspace: mounted.volume,
		proxy,
	};
	let state = s.clone();
	tokio::spawn(async move { launch(&state, team, id, client, spec, mounted.copy).await })
		.await
		.map_err(|e| {
			tracing::error!("creating a sandbox: {e}");
			ServerError::Internal
		})??;
	one(&s.db, team, id).await
}

/// The row of a sandbox about to be made.
struct Record<'a> {
	id: SandboxId,
	name: &'a str,
	image: &'a str,
	runtime: &'a str,
	new: &'a NewSandbox,
	allow: &'a [String],
	injections: &'a [Injected],
	limits: &'a Limits,
	secrets: Option<Vec<u8>>,
	reads_secrets: bool,
}

/// Counts the sandbox against the team's limits and writes its row, in one transaction.
async fn book(
	s: &AppState,
	caller: &Caller,
	team: TeamId,
	server: ServerId,
	record: Record<'_>,
) -> AppResult<()> {
	let limits = record.limits;
	let needs = [
		Need::one(QuotaKind::Sandboxes),
		Need::of(QuotaKind::MemoryMb, i64::from(limits.memory_mb)),
		Need::of(QuotaKind::CpuMillis, i64::from(limits.cpu_millis)),
	];
	quotas::service::check_create(s, team, record.name, &needs).await?;
	let mut tx = s.db.begin().await?;
	crate::teams::hold(&mut tx, team).await?;
	quotas::service::lock_and_check(s, &mut tx, team, &needs).await?;
	// Counted under the team's lock, so two creates cannot both take the last place.
	if let Some(grant) = &caller.grant
		&& let Some(most) = ceiling_of(caller).and_then(|c| c.max_sandboxes)
	{
		let live: i64 = sqlx::query_scalar(
			"SELECT COUNT(*) FROM sandboxes
			WHERE team_id = $1 AND token_id = $2 AND status IN ('creating', 'running')",
		)
		.bind(team)
		.bind(grant.token)
		.fetch_one(&mut *tx)
		.await?;
		if live >= i64::from(most) {
			return Err(ServerError::Conflict(format!(
				"this token may have {most} sandboxes at once"
			)));
		}
	}
	crate::servers::hold(&mut tx, server).await?;
	// Asked again and held, so that a revoke or a delete either sees this row or comes first.
	match &record.new.workspace {
		Workspace::Source { source_id, .. } => {
			crate::volume_sources::granted(&mut tx, *source_id, team).await?;
		}
		Workspace::Volume { volume_id, .. } => {
			sqlx::query(
				"SELECT id FROM volumes WHERE id = $1 AND deleting_since IS NULL FOR SHARE",
			)
			.bind(volume_id)
			.fetch_optional(&mut *tx)
			.await?
			.ok_or(ServerError::NotFound)?;
			crate::buckets::refuse_volume(&mut *tx, *volume_id).await?;
		}
		Workspace::None | Workspace::Tmpfs { .. } => {}
	}
	sqlx::query(
		"INSERT INTO sandboxes (id, team_id, server_id, created_by, via_token, name, image,
			runtime, network, memory_mb, cpu_millis, pids_limit, idle_s, lifetime_s, workspace,
			variables, secrets, expires_at, allow, injections, token_id, reads_secrets)
		VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17,
			NOW() + make_interval(secs => $14), $18, $19, $20, $21)",
	)
	.bind(record.id)
	.bind(team)
	.bind(server)
	.bind(caller.user)
	.bind(caller.grant.is_some())
	.bind(record.name)
	.bind(record.image)
	.bind(record.runtime)
	.bind(record.new.network.as_str())
	.bind(limits.memory_mb)
	.bind(limits.cpu_millis)
	.bind(limits.pids)
	.bind(limits.idle_s)
	.bind(limits.lifetime_s)
	.bind(sqlx::types::Json(&record.new.workspace))
	.bind(
		record
			.new
			.env
			.iter()
			.map(|v| v.key.as_str())
			.collect::<Vec<_>>(),
	)
	.bind(record.secrets)
	.bind(record.allow)
	.bind(sqlx::types::Json(record.injections))
	.bind(caller.grant.as_ref().map(|g| g.token))
	.bind(record.reads_secrets)
	.execute(&mut *tx)
	.await?;
	tx.commit().await?;
	Ok(())
}

/// `sb-` and four characters of the id.
fn short_name(id: SandboxId) -> String {
	const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
	let mut n = id.0.unsigned_abs();
	// The low bits of an id barely change between two made in the same millisecond.
	n ^= n >> 22;
	let tail: String = (0..4)
		.map(|_| {
			let c = char::from(DIGITS[usize::try_from(n % 36).unwrap_or(0)]);
			n /= 36;
			c
		})
		.collect();
	format!("sb-{tail}")
}

async fn launch(
	s: &AppState,
	team: TeamId,
	id: SandboxId,
	client: AgentClient,
	spec: SandboxSpec,
	copy: Option<(String, String)>,
) -> AppResult<()> {
	let container = spec.name.clone();
	let made: AppResult<()> = async {
		let admitted = quotas::guard::sandbox(&s.db, team, &spec).await?;
		client.create_sandbox(admitted).await?;
		if let Some((path, content)) = copy {
			write_to(&client, &container, &path, Bytes::from(content)).await?;
		}
		Ok(())
	}
	.await;
	if let Err(e) = &made {
		end(s, id, Status::Failed, Some(&e.to_string())).await?;
		remove_container(s, &client, id).await;
		return made;
	}
	let running = sqlx::query(
		"UPDATE sandboxes SET status = 'running', last_activity_at = NOW(), ran_at = NOW()
		WHERE id = $1 AND status = 'creating'",
	)
	.bind(id)
	.execute(&s.db)
	.await?;
	if running.rows_affected() == 0 {
		// Killed or deleted while it was being made.
		if let Err(e) = delete_on_agent(&client, &container).await {
			tracing::warn!(sandbox = %id, "removing a sandbox killed while starting: {e}");
		}
	}
	Ok(())
}

/// Marks a live sandbox ended. Returns whether it was live.
pub(super) async fn end(
	s: &AppState,
	id: SandboxId,
	status: Status,
	message: Option<&str>,
) -> Result<bool, sqlx::Error> {
	let done = sqlx::query(
		"UPDATE sandboxes SET status = $2, status_message = $3, ended_at = NOW()
		WHERE id = $1 AND status IN ('creating', 'running')",
	)
	.bind(id)
	.bind(status)
	.bind(message)
	.execute(&s.db)
	.await?;
	Ok(done.rows_affected() > 0)
}

pub(super) async fn delete_on_agent(client: &AgentClient, container: &str) -> AppResult<()> {
	Ok(client
		.sandbox(
			Method::DELETE,
			&format!("/v1/sandboxes/{container}"),
			None,
			DELETE_LIMIT,
		)
		.await
		.map(drop)?)
}

/// Removes an ended sandbox's container and notes it. What fails is tried again by the sweeper.
pub(super) async fn remove_container(s: &AppState, client: &AgentClient, id: SandboxId) -> bool {
	if let Err(e) = delete_on_agent(client, &container_name(id)).await {
		tracing::debug!(sandbox = %id, "the container could not be removed yet: {e}");
		return false;
	}
	let noted = sqlx::query("UPDATE sandboxes SET removed = TRUE WHERE id = $1")
		.bind(id)
		.execute(&s.db)
		.await;
	if let Err(e) = noted {
		tracing::warn!(sandbox = %id, "noting a removed container: {e}");
	}
	true
}

async fn client_of(s: &AppState, sandbox: &Sandbox) -> AppResult<(Server, AgentClient)> {
	let server = crate::servers::find(&s.db, sandbox.server_id)
		.await?
		.ok_or(ServerError::ServerNotFound)?;
	let client = s.agents.client(s, &server).await?;
	Ok((server, client))
}

async fn kill_one(s: &AppState, sandbox: &Sandbox) -> AppResult<bool> {
	end(s, sandbox.id, Status::Killed, None).await?;
	match client_of(s, sandbox).await {
		Ok((_, client)) => Ok(remove_container(s, &client, sandbox.id).await),
		Err(e) => {
			tracing::debug!(sandbox = %sandbox.id, "no agent to remove it: {e}");
			Ok(false)
		}
	}
}

/// Stops every live sandbox of a suspended team; returns how many. A container whose server does
/// not answer is removed by the sweeper.
///
/// # Errors
/// The database fails.
pub(crate) async fn kill_all(s: &AppState, team: TeamId) -> AppResult<u32> {
	let mut stopped = 0;
	let live: Vec<SandboxId> = sqlx::query_scalar(
		"SELECT id FROM sandboxes WHERE team_id = $1 AND status IN ('creating', 'running')",
	)
	.bind(team)
	.fetch_all(&s.db)
	.await?;
	for id in live {
		if let Some(sandbox) = super::find(&s.db, team, id).await? {
			kill_one(s, &sandbox).await?;
			stopped += 1;
		}
	}
	Ok(stopped)
}

/// Stops the sandbox and removes its container; its record stays.
///
/// # Errors
/// `Forbidden` without `delete sandbox`.
pub async fn kill(
	s: &AppState,
	caller: &Caller,
	team: TeamId,
	id: SandboxId,
) -> AppResult<Sandbox> {
	allow(&s.db, caller, team, Action::Delete).await?;
	let sandbox = one(&s.db, team, id).await?;
	if sandbox.status.live() {
		kill_one(s, &sandbox).await?;
		audit::log(
			&s.db,
			caller.user,
			team,
			"sandbox.kill",
			Target::new("sandbox", id).named(&sandbox.name),
			Diff::new(),
		)
		.await;
	}
	one(&s.db, team, id).await
}

/// Stops the sandbox and deletes its record.
///
/// # Errors
/// `Forbidden` without `delete sandbox`; `Conflict` while its server cannot be told to remove
/// the container.
pub async fn delete(s: &AppState, caller: &Caller, team: TeamId, id: SandboxId) -> AppResult<()> {
	allow(&s.db, caller, team, Action::Delete).await?;
	let sandbox = one(&s.db, team, id).await?;
	if !sandbox.removed && !kill_one(s, &sandbox).await? {
		return Err(ServerError::Conflict(
			"Its server cannot be reached to remove the container. It is stopped, and podkit removes it once the server answers; delete the record then."
				.to_owned(),
		));
	}
	// Its hours are still to be metered once the record is gone.
	sqlx::query(
		"INSERT INTO sandbox_runs (sandbox_id, team_id, started_at, ended_at)
		SELECT id, team_id, ran_at, LEAST(COALESCE(ended_at, NOW()), expires_at)
		FROM sandboxes WHERE id = $1 AND team_id = $2 AND ran_at IS NOT NULL
		ON CONFLICT DO NOTHING",
	)
	.bind(id)
	.bind(team)
	.execute(&s.db)
	.await?;
	sqlx::query("DELETE FROM sandboxes WHERE id = $1 AND team_id = $2")
		.bind(id)
		.bind(team)
		.execute(&s.db)
		.await?;
	audit::log(
		&s.db,
		caller.user,
		team,
		"sandbox.delete",
		Target::new("sandbox", id).named(&sandbox.name),
		Diff::new(),
	)
	.await;
	Ok(())
}

/// Sets the idle timeout and restarts it. The lifetime is the container's and cannot be moved.
///
/// # Errors
/// `Forbidden` without `update sandbox`; `Conflict` when it has ended.
pub async fn extend(
	s: &AppState,
	caller: &Caller,
	team: TeamId,
	id: SandboxId,
	idle_timeout_s: i32,
) -> AppResult<Sandbox> {
	allow(&s.db, caller, team, Action::Update).await?;
	check_idle(idle_timeout_s)?;
	let sandbox = one(&s.db, team, id).await?;
	running(&sandbox)?;
	sqlx::query(
		"UPDATE sandboxes SET idle_s = $2, last_activity_at = GREATEST(last_activity_at, NOW())
		WHERE id = $1",
	)
	.bind(id)
	.bind(idle_timeout_s)
	.execute(&s.db)
	.await?;
	audit::log(
		&s.db,
		caller.user,
		team,
		"sandbox.extend",
		Target::new("sandbox", id).named(&sandbox.name),
		Diff::new().change("idle_timeout_s", sandbox.idle_s, idle_timeout_s),
	)
	.await;
	one(&s.db, team, id).await
}

/// Refuses a sandbox that does not run any more.
pub(crate) fn running(sandbox: &Sandbox) -> AppResult<()> {
	let why = match sandbox.status {
		Status::Running if sandbox.expires_at > time::OffsetDateTime::now_utc() => return Ok(()),
		Status::Running | Status::Expired => "the sandbox has expired",
		Status::Creating => "the sandbox is still starting",
		Status::Killed => "the sandbox was stopped",
		Status::Failed => "the sandbox failed",
	};
	Err(ServerError::Conflict(why.to_owned()))
}

/// What a call does with what a sandbox was given.
#[derive(Debug, Clone, Copy)]
struct Reach {
	/// It can read secrets or a file volume's content back.
	reads: bool,
	/// It can write to a volume or a folder that outlives the sandbox.
	writes: bool,
}

/// A token needs `read:sensitive` to reach the secrets the code can read or the file volume a
/// sandbox was given,
/// and `write` to reach a volume or folder mounted writable: what it took to put them there.
async fn token_reaches(
	db: &PgPool,
	caller: &Caller,
	sandbox: &Sandbox,
	reach: Reach,
) -> AppResult<()> {
	if caller.grant.is_none() {
		return Ok(());
	}
	let secrets: bool = sqlx::query_scalar("SELECT reads_secrets FROM sandboxes WHERE id = $1")
		.bind(sandbox.id)
		.fetch_one(db)
		.await?;
	let (file, writable) = match &sandbox.workspace.0 {
		Workspace::Volume { volume_id, .. } => {
			let kind: Option<String> =
				sqlx::query_scalar("SELECT kind::TEXT FROM volumes WHERE id = $1")
					.bind(volume_id)
					.fetch_optional(db)
					.await?;
			match kind.as_deref() {
				Some("data") => (false, true),
				Some(_) => (true, false),
				// Deleted since: take it for either.
				None => (true, true),
			}
		}
		Workspace::Source { writable, .. } => (false, *writable),
		Workspace::None | Workspace::Tmpfs { .. } => (false, false),
	};
	if reach.reads && (secrets || file) {
		token_has(caller, Scope::ReadSensitive)?;
	}
	if reach.writes && writable {
		token_has(caller, Scope::Write)?;
	}
	Ok(())
}

fn supports_allowlist(health: &proto::Health, server: &Server) -> AppResult<()> {
	if health
		.features
		.iter()
		.any(|f| f == proto::FEATURE_SANDBOX_ALLOWLIST)
	{
		return Ok(());
	}
	Err(ServerError::Conflict(format!(
		"the agent on server {} (version {}) is too old for allow lists: update podkit-agent",
		server.name, health.version
	)))
}

/// An allow list with what the proxy refused.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "SandboxesNetwork"))]
pub struct Network {
	pub allow: Vec<String>,
	pub injections: Vec<Injected>,
	/// Refusals since the proxy started; 0 when the sandbox does not run.
	pub blocked: u64,
	/// The last few. The host names are whatever the sandbox asked for.
	pub recent: Vec<SandboxBlocked>,
}

fn allowlist(sandbox: &Sandbox) -> AppResult<()> {
	if sandbox.network.0 == SandboxNetwork::Allowlist {
		Ok(())
	} else {
		Err(ServerError::Conflict(
			"the sandbox has no allow list".to_owned(),
		))
	}
}

/// The allow list of a sandbox and what its proxy refused.
///
/// # Errors
/// As [`get`]; `Conflict` for a sandbox without an allow list.
pub async fn network(
	s: &AppState,
	caller: &Caller,
	team: TeamId,
	id: SandboxId,
) -> AppResult<Network> {
	allow(&s.db, caller, team, Action::Read).await?;
	let sandbox = one(&s.db, team, id).await?;
	allowlist(&sandbox)?;
	let mut blocks = SandboxBlocks::default();
	if running(&sandbox).is_ok()
		&& let Ok((_, client)) = client_of(s, &sandbox).await
	{
		// A server that does not answer leaves the counts empty, not the page.
		let route = format!("/v1/sandboxes/{}/network", sandbox.container());
		if let Ok(bytes) = client
			.sandbox(Method::GET, &route, None, NETWORK_LIMIT)
			.await
		{
			blocks = serde_json::from_slice(&bytes).unwrap_or_default();
		}
	}
	Ok(Network {
		allow: sandbox.allow,
		injections: sandbox.injections.0,
		blocked: blocks.blocked,
		recent: blocks.recent,
	})
}

/// What a change of the allow list does.
pub enum AllowChange<'a> {
	/// The whole new list.
	Set(&'a [String]),
	/// One more entry: what "Allow" on a refused host does.
	Add(&'a str),
}

/// Changes the allow list of a running sandbox; it takes effect without a restart.
///
/// # Errors
/// `Forbidden` without `update sandbox`; `Conflict` when it does not run or has no allow list,
/// or the token may not choose hosts; a wrong entry.
pub async fn set_allow(
	s: &AppState,
	caller: &Caller,
	team: TeamId,
	id: SandboxId,
	change: AllowChange<'_>,
) -> AppResult<Sandbox> {
	allow(&s.db, caller, team, Action::Update).await?;
	may_choose_hosts(caller)?;
	let sandbox = one(&s.db, team, id).await?;
	// A new host is a way out for what the code can read.
	let reach = Reach {
		reads: true,
		writes: false,
	};
	token_reaches(&s.db, caller, &sandbox, reach).await?;
	within_ceiling(caller, sandbox.network.0, &sandbox.runtime)?;
	allowlist(&sandbox)?;
	running(&sandbox)?;
	let (server, client) = client_of(s, &sandbox).await?;
	supports_allowlist(&capable(&client, &server).await?, &server)?;

	// The row is held so that two edits cannot lose each other's entry.
	let mut tx = s.db.begin().await?;
	let before: Vec<String> =
		sqlx::query_scalar("SELECT allow FROM sandboxes WHERE id = $1 FOR UPDATE")
			.bind(id)
			.fetch_one(&mut *tx)
			.await?;
	let wanted = match change {
		AllowChange::Set(entries) => entries.to_vec(),
		AllowChange::Add(entry) => {
			let mut entries = before.clone();
			entries.push(entry.to_owned());
			entries
		}
	};
	let after = outbound::allow::normalize(&wanted).map_err(invalid)?;
	let body = serde_json::to_vec(&SandboxAllow {
		allow: after.clone(),
	})
	.map_err(|_| ServerError::Internal)?;
	client
		.sandbox(
			Method::PUT,
			&format!("/v1/sandboxes/{}/network", sandbox.container()),
			Some(body.into()),
			NETWORK_LIMIT,
		)
		.await?;
	sqlx::query("UPDATE sandboxes SET allow = $2 WHERE id = $1")
		.bind(id)
		.bind(&after)
		.execute(&mut *tx)
		.await?;
	tx.commit().await?;

	let added = after.iter().any(|e| !before.contains(e));
	audit::log(
		&s.db,
		caller.user,
		team,
		if added {
			"sandbox.network.allow"
		} else {
			"sandbox.network.remove"
		},
		Target::new("sandbox", id).named(&sandbox.name),
		Diff::new().change("allow", before.join(", "), after.join(", ")),
	)
	.await;
	one(&s.db, team, id).await
}

/// The running sandbox a command or file call is for, and its agent. They need `create
/// sandbox`, and a token what [`token_reaches`] asks.
async fn usable(
	s: &AppState,
	caller: &Caller,
	team: TeamId,
	id: SandboxId,
	reach: Reach,
) -> AppResult<(Sandbox, AgentClient)> {
	allow(&s.db, caller, team, Action::Create).await?;
	let sandbox = one(&s.db, team, id).await?;
	token_reaches(&s.db, caller, &sandbox, reach).await?;
	within_ceiling(caller, sandbox.network.0, &sandbox.runtime)?;
	running(&sandbox)?;
	let (server, client) = client_of(s, &sandbox).await?;
	capable(&client, &server).await?;
	Ok((sandbox, client))
}

/// Restarts the idle timeout, `ahead` from now while a command runs.
async fn touch(db: &PgPool, id: SandboxId, ahead: u32) {
	let touched = sqlx::query(
		"UPDATE sandboxes SET last_activity_at = NOW() + make_interval(secs => $2)
		WHERE id = $1",
	)
	.bind(id)
	.bind(i32::try_from(ahead).unwrap_or(0))
	.execute(db)
	.await;
	if let Err(e) = touched {
		tracing::warn!(sandbox = %id, "noting a sandbox's activity: {e}");
	}
}

/// What masks the secrets the sandbox was given.
async fn redactor(s: &AppState, id: SandboxId) -> AppResult<Redactor> {
	let sealed: Option<Vec<u8>> = sqlx::query_scalar("SELECT secrets FROM sandboxes WHERE id = $1")
		.bind(id)
		.fetch_one(&s.db)
		.await?;
	let redactor = Redactor::default();
	if let Some(sealed) = sealed {
		let json = s.secrets.decrypt(&sealed).map_err(|e| {
			tracing::error!(sandbox = %id, "opening a sandbox's secrets: {e}");
			ServerError::Internal
		})?;
		let values: Vec<String> = serde_json::from_str(&json).map_err(|_| ServerError::Internal)?;
		for value in values {
			redactor.add(&value);
		}
	}
	Ok(redactor)
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Command {
	/// A command line for `sh -c`.
	pub cmd: String,
	pub cwd: Option<String>,
	#[serde(default)]
	pub env: std::collections::BTreeMap<String, String>,
	/// Seconds, at most 600.
	pub timeout: Option<u32>,
}

/// The agent's request for a command, checked.
fn request_of(command: Command) -> AppResult<SandboxExec> {
	let timeout_s = command.timeout.unwrap_or(DEFAULT_EXEC_TIMEOUT_S);
	if !(1..=SANDBOX_MAX_EXEC_S).contains(&timeout_s) {
		return Err(invalid("a timeout is between 1 and 600 seconds"));
	}
	if command.cmd.trim().is_empty() || command.cmd.len() > SANDBOX_MAX_CMD {
		return Err(invalid("a command is between 1 byte and 64 KiB"));
	}
	Ok(SandboxExec {
		cmd: command.cmd,
		cwd: command.cwd,
		env: command.env.into_iter().collect(),
		timeout_s,
	})
}

/// Writes down a command that ran, with the sandbox's secret values masked in its line.
async fn audit_exec(
	s: &AppState,
	caller: UserId,
	sandbox: &Sandbox,
	redactor: &Redactor,
	cmd: &str,
	exit_code: Option<i64>,
) {
	let mut line = redactor.apply(cmd).into_owned();
	if line.len() > AUDITED_CMD {
		line.truncate(line.floor_char_boundary(AUDITED_CMD));
		line.push('\u{2026}');
	}
	let mut diff = Diff::new().set("cmd", line);
	if let Some(exit_code) = exit_code {
		diff = diff.set("exit_code", exit_code);
	}
	audit::log(
		&s.db,
		caller,
		sandbox.team_id,
		"sandbox.exec",
		Target::new("sandbox", sandbox.id).named(&sandbox.name),
		diff,
	)
	.await;
}

/// Runs a command line in the sandbox. The command line is audited, with the sandbox's secret
/// values masked; the output is masked too and kept nowhere.
///
/// # Errors
/// `Forbidden` without `create sandbox`; `Conflict` when it does not run.
pub async fn exec(
	s: &AppState,
	caller: &Caller,
	team: TeamId,
	id: SandboxId,
	command: Command,
) -> AppResult<SandboxExecResult> {
	let request = request_of(command)?;
	let reach = Reach {
		reads: true,
		writes: true,
	};
	let (sandbox, client) = usable(s, caller, team, id, reach).await?;
	let redactor = redactor(s, id).await?;
	touch(&s.db, id, request.timeout_s).await;
	let body = serde_json::to_vec(&request).map_err(|_| ServerError::Internal)?;
	let answer = client
		.sandbox(
			Method::POST,
			&format!("/v1/sandboxes/{}/exec", sandbox.container()),
			Some(body.into()),
			Duration::from_secs(u64::from(request.timeout_s)) + EXEC_GRACE,
		)
		.await
		.map_err(ServerError::from)
		.and_then(|bytes| {
			serde_json::from_slice::<SandboxExecResult>(&bytes).map_err(|e| {
				tracing::warn!("the agent's exec answer: {e}");
				ServerError::AgentUnavailable
			})
		});
	touch(&s.db, id, 0).await;
	let exit_code = answer.as_ref().ok().map(|r| r.exit_code);
	audit_exec(s, caller.user, &sandbox, &redactor, &request.cmd, exit_code).await;
	let mut result = answer?;
	result.stdout = redactor.apply(&result.stdout).into_owned();
	result.stderr = redactor.apply(&result.stderr).into_owned();
	Ok(result)
}

/// A streamed command that may run: who, where, and the socket to the agent.
pub struct Opened {
	pub agent: AgentTerminal,
	pub redactor: Redactor,
	sandbox: Sandbox,
	user: UserId,
}

/// Everything [`exec`] checks, before the caller's socket is taken.
///
/// # Errors
/// As [`exec`].
pub async fn open_stream(
	s: &AppState,
	caller: &Caller,
	team: TeamId,
	id: SandboxId,
) -> AppResult<Opened> {
	let reach = Reach {
		reads: true,
		writes: true,
	};
	let (sandbox, client) = usable(s, caller, team, id, reach).await?;
	Ok(Opened {
		agent: client.sandbox_stream(&sandbox.container()).await?,
		redactor: redactor(s, id).await?,
		sandbox,
		user: caller.user,
	})
}

impl Opened {
	/// The command as the agent's first message, and the idle timeout put off while it runs.
	///
	/// # Errors
	/// The command is wrong.
	pub async fn start(&self, s: &AppState, command: Command) -> AppResult<SandboxExec> {
		let request = request_of(command)?;
		touch(&s.db, self.sandbox.id, request.timeout_s).await;
		Ok(request)
	}

	/// Audits a command that was sent, however it ended.
	pub async fn finish(&self, s: &AppState, cmd: &str, exit_code: Option<i64>) {
		touch(&s.db, self.sandbox.id, 0).await;
		audit_exec(s, self.user, &self.sandbox, &self.redactor, cmd, exit_code).await;
	}
}

fn check_path(path: &str) -> AppResult<()> {
	if path.starts_with('/') && path.len() <= 4096 && !path.contains('\0') {
		Ok(())
	} else {
		Err(invalid("a path in a sandbox is absolute"))
	}
}

fn file_route(container: &str, what: &str, path: &str) -> String {
	let path: String = url::form_urlencoded::byte_serialize(path.as_bytes()).collect();
	format!("/v1/sandboxes/{container}/{what}?path={path}")
}

/// The bytes of a file in the sandbox. A token needs `read:sensitive` or `sandbox`: a file can
/// hold anything the sandbox was given.
///
/// # Errors
/// As [`exec`]; the file is missing, not readable by the sandbox's user or over 10 MB.
pub async fn read_file(
	s: &AppState,
	caller: &Caller,
	team: TeamId,
	id: SandboxId,
	path: &str,
) -> AppResult<Bytes> {
	check_path(path)?;
	if let Some(grant) = &caller.grant
		&& !grant.allows(Scope::Sandbox)
	{
		token_has(caller, Scope::ReadSensitive)?;
	}
	let reach = Reach {
		reads: true,
		writes: false,
	};
	let (sandbox, client) = usable(s, caller, team, id, reach).await?;
	Ok(client
		.sandbox(
			Method::GET,
			&file_route(&sandbox.container(), "file", path),
			None,
			FILE_LIMIT,
		)
		.await?)
}

async fn write_to(
	client: &AgentClient,
	container: &str,
	path: &str,
	content: Bytes,
) -> AppResult<()> {
	Ok(client
		.sandbox(
			Method::PUT,
			&file_route(container, "file", path),
			Some(content),
			FILE_LIMIT,
		)
		.await
		.map(drop)?)
}

/// Writes a file as the sandbox's user, and restarts the idle timeout.
///
/// # Errors
/// As [`exec`]; the sandbox's user may not write there, or the content is over 10 MB.
pub async fn write_file(
	s: &AppState,
	caller: &Caller,
	team: TeamId,
	id: SandboxId,
	path: &str,
	content: Bytes,
) -> AppResult<()> {
	check_path(path)?;
	if content.len() > SANDBOX_MAX_FILE {
		return Err(ServerError::PayloadTooLarge(
			"a file is at most 10 MB".to_owned(),
		));
	}
	let reach = Reach {
		reads: false,
		writes: true,
	};
	let (sandbox, client) = usable(s, caller, team, id, reach).await?;
	write_to(&client, &sandbox.container(), path, content).await?;
	touch(&s.db, id, 0).await;
	Ok(())
}

/// The entries of a directory in the sandbox, and restarts the idle timeout.
///
/// # Errors
/// As [`exec`]; the path is no directory the sandbox's user may list.
pub async fn list_files(
	s: &AppState,
	caller: &Caller,
	team: TeamId,
	id: SandboxId,
	path: &str,
) -> AppResult<SandboxFiles> {
	check_path(path)?;
	// Names and sizes only.
	let reach = Reach {
		reads: false,
		writes: false,
	};
	let (sandbox, client) = usable(s, caller, team, id, reach).await?;
	let bytes = client
		.sandbox(
			Method::GET,
			&file_route(&sandbox.container(), "files", path),
			None,
			FILE_LIMIT,
		)
		.await?;
	touch(&s.db, id, 0).await;
	serde_json::from_slice(&bytes).map_err(|e| {
		tracing::warn!("the agent's file list: {e}");
		ServerError::AgentUnavailable
	})
}

/// Limits `team` to runtime classes, or lifts the limit with an empty list. The instance
/// administrator only.
///
/// # Errors
/// `Forbidden` for anyone else; `NotFound` for an unknown team.
pub async fn set_allowed_runtimes(
	s: &AppState,
	user: UserId,
	team: TeamId,
	runtimes: &[String],
) -> AppResult<()> {
	if !quotas::service::is_instance_admin(&s.db, user).await? {
		return Err(ServerError::Forbidden);
	}
	if let Some(unknown) = runtimes.iter().find(|c| !RUNTIMES.contains(&c.as_str())) {
		return Err(invalid(format!(
			"{unknown:?} is not one of {}",
			RUNTIMES.join(", ")
		)));
	}
	let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM teams WHERE id = $1)")
		.bind(team)
		.fetch_one(&s.db)
		.await?;
	if !exists {
		return Err(ServerError::NotFound);
	}
	if runtimes.is_empty() {
		sqlx::query("DELETE FROM sandbox_team_runtimes WHERE team_id = $1")
			.bind(team)
			.execute(&s.db)
			.await?;
	} else {
		sqlx::query(
			"INSERT INTO sandbox_team_runtimes (team_id, runtimes) VALUES ($1, $2)
			ON CONFLICT (team_id) DO UPDATE SET runtimes = EXCLUDED.runtimes",
		)
		.bind(team)
		.bind(runtimes)
		.execute(&s.db)
		.await?;
	}
	audit::log(
		&s.db,
		user,
		team,
		"sandbox.runtimes",
		Target::none("sandbox"),
		Diff::new().set("runtimes", runtimes.join(", ")),
	)
	.await;
	Ok(())
}
