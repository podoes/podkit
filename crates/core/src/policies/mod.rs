//! Guardrails: rules a team, or the instance administrator for every team, puts on what may
//! be deployed.
//!
//! A rule judges [`Fact`]s about a resource. The facts come from two places:
//!
//! - **When saving**, the service function that creates or changes a resource calls
//!   [`check`]. The rows of applications, databases, stacks and models cannot be written
//!   without the [`Cleared`] it returns, and a test scans the source for other writers.
//! - **At deploy time**, [`crate::quotas::guard`] calls [`spec`] with the container spec it is
//!   about to admit, so no way of deploying can leave the check out. A re-run of what already
//!   ran (restart, failover, rollback) may keep exactly the facts the container that last ran
//!   had ([`ran`]); every other fact of the spec is judged as on a new deploy.
//!
//! A save is judged on what it turns on: a fact the resource already had is left to its next
//! deploy, so turning something off or making it stricter is never refused.
//!
//! The instance's rules and the team's both apply. A team can therefore only tighten.

use std::collections::BTreeMap;
use std::fmt;
use std::net::IpAddr;

use proto::cidr::{self, Cidr};
use proto::{Build, BuildRequest, DeploySpec, PublishedPort, Source, VolumeSource};
use sqlx::{PgConnection, PgExecutor, PgPool};

use crate::error::{AppResult, ServerError};
use crate::ids::{TeamId, VolumeId, VolumeSourceId};

mod hosts;
pub mod origin;
pub mod routes;
pub mod service;

pub use hosts::{git_host, registry_of};

#[cfg(test)]
mod holes_tests;
#[cfg(test)]
mod tests;

/// One row of the table of rules.
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "PolicyRuleName"))]
#[derive(
	Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Rule {
	NoPublicDatabasePorts,
	AllowedRegistries,
	AllowedGitHosts,
	NoPrivilegedContainerOptions,
	RequireAccessRulesOnPublicApps,
}

impl Rule {
	pub const ALL: [Self; 5] = [
		Self::NoPublicDatabasePorts,
		Self::AllowedRegistries,
		Self::AllowedGitHosts,
		Self::NoPrivilegedContainerOptions,
		Self::RequireAccessRulesOnPublicApps,
	];

	#[must_use]
	pub fn key(self) -> &'static str {
		match self {
			Self::NoPublicDatabasePorts => "no_public_database_ports",
			Self::AllowedRegistries => "allowed_registries",
			Self::AllowedGitHosts => "allowed_git_hosts",
			Self::NoPrivilegedContainerOptions => "no_privileged_container_options",
			Self::RequireAccessRulesOnPublicApps => "require_access_rules_on_public_apps",
		}
	}

	#[must_use]
	pub fn parse(key: &str) -> Option<Self> {
		Self::ALL.into_iter().find(|r| r.key() == key)
	}

	#[must_use]
	pub fn description(self) -> &'static str {
		match self {
			Self::NoPublicDatabasePorts => {
				"Databases are never published on a host port, and buckets are never public."
			}
			Self::AllowedRegistries => "Images only from the allowed list.",
			Self::AllowedGitHosts => "Git repositories only from the allowed hosts.",
			Self::NoPrivilegedContainerOptions => {
				"No added capabilities and no mounted folders of the server."
			}
			Self::RequireAccessRulesOnPublicApps => {
				"A public app needs basic auth or an IP allow list."
			}
		}
	}

	/// Whether the rule is a list of hosts.
	#[must_use]
	pub fn takes_list(self) -> bool {
		matches!(self, Self::AllowedRegistries | Self::AllowedGitHosts)
	}
}

/// Whose rule it is.
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "PolicyLayer"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Layer {
	Instance,
	Team,
}

impl Layer {
	#[must_use]
	pub fn key(self) -> &'static str {
		match self {
			Self::Instance => "instance",
			Self::Team => "team",
		}
	}
}

/// Something about a resource a rule may forbid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fact<'a> {
	/// A database or its pooler listens on a port of the server.
	DatabasePort(i64),
	/// A bucket the internet reaches.
	PublicBucket,
	/// An image pulled from a registry.
	Image(&'a str),
	/// A git repository, or the git host of a provider.
	GitRepo(&'a str),
	/// A capability added to a container.
	Capability(&'a str),
	/// A folder of the server mounted into a container.
	HostFolder(&'a str),
	/// An application the proxy serves to anyone.
	OpenApp,
	/// A domain of a stack service: a stack has no access rules.
	StackDomain(&'a str),
}

impl<'a> Fact<'a> {
	/// The fact as stored, to remember what a container ran with. An address's user and
	/// password are left out.
	#[must_use]
	pub fn key(&self) -> String {
		match *self {
			Self::DatabasePort(port) => format!("port:{port}"),
			Self::PublicBucket => "bucket".to_owned(),
			Self::Image(image) => format!("image:{image}"),
			Self::GitRepo(url) => format!("git:{}", crate::audit::scrub_url(url)),
			Self::Capability(cap) => format!("cap:{cap}"),
			Self::HostFolder(folder) => format!("folder:{folder}"),
			Self::OpenApp => "open".to_owned(),
			Self::StackDomain(host) => format!("domain:{host}"),
		}
	}

	/// The fact a [`Fact::key`] stands for.
	#[must_use]
	pub fn parse(key: &'a str) -> Option<Self> {
		match key {
			"bucket" => return Some(Self::PublicBucket),
			"open" => return Some(Self::OpenApp),
			_ => {}
		}
		let (kind, value) = key.split_once(':')?;
		Some(match kind {
			"port" => Self::DatabasePort(value.parse().ok()?),
			"image" => Self::Image(value),
			"git" => Self::GitRepo(value),
			"cap" => Self::Capability(value),
			"folder" => Self::HostFolder(value),
			"domain" => Self::StackDomain(value),
			_ => return None,
		})
	}

	#[must_use]
	pub fn rule(&self) -> Rule {
		match self {
			Self::DatabasePort(_) | Self::PublicBucket => Rule::NoPublicDatabasePorts,
			Self::Image(_) => Rule::AllowedRegistries,
			Self::GitRepo(_) => Rule::AllowedGitHosts,
			Self::Capability(_) | Self::HostFolder(_) => Rule::NoPrivilegedContainerOptions,
			Self::OpenApp | Self::StackDomain(_) => Rule::RequireAccessRulesOnPublicApps,
		}
	}

	/// What is wrong and what to change, when a layer with the rule on, allowing `allowed`,
	/// forbids this.
	fn broken(&self, allowed: &[String]) -> Option<String> {
		Some(match *self {
			Self::DatabasePort(port) => format!(
				"port {port} of the server would be published. Remove the public port: applications reach the database on the private network."
			),
			Self::PublicBucket => {
				"the bucket would be reachable from the internet. Turn its public access off."
					.to_owned()
			}
			Self::Image(image) => {
				if hosts::registry_allowed(allowed, image) {
					return None;
				}
				format!(
					"{image} is on {}, which isn't on the list ({}). Use an image from an allowed registry, or ask for it to be added.",
					registry_of(image),
					listed(allowed)
				)
			}
			Self::GitRepo(url) => {
				if hosts::git_allowed(allowed, url) {
					return None;
				}
				let host = git_host(url).map_or_else(
					|| "an address podkit cannot read a host from".to_owned(),
					|h| h.to_string(),
				);
				format!(
					"the repository is on {host}, which isn't on the list ({}). Use a repository on an allowed host, or ask for it to be added.",
					listed(allowed)
				)
			}
			Self::Capability(cap) => {
				format!("the capability {cap} is added. Remove it from cap_add.")
			}
			Self::HostFolder(folder) => format!(
				"the folder {folder} of the server is mounted. Use a volume of its own instead."
			),
			Self::OpenApp => "the application is public without basic auth or an IP allow list that leaves someone out. Add one on its Access tab, or make it internal only.".to_owned(),
			Self::StackDomain(host) => format!(
				"the stack serves {host}, and a stack cannot have access rules. Use an application instead, or ask for an exception."
			),
		})
	}
}

fn listed(allowed: &[String]) -> String {
	if allowed.is_empty() {
		"nothing is allowed".to_owned()
	} else {
		allowed.join(", ")
	}
}

/// A rule that stops something.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
	pub rule: Rule,
	pub layer: Layer,
	pub reason: String,
}

impl fmt::Display for Violation {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(
			f,
			"Blocked by {} policy {}: {}",
			self.layer.key(),
			self.rule.key(),
			self.reason
		)
	}
}

/// The rules that are on, with their lists, per layer.
#[derive(Debug, Default, Clone)]
pub struct Policy {
	pub instance: BTreeMap<Rule, Vec<String>>,
	pub team: BTreeMap<Rule, Vec<String>>,
}

impl Policy {
	#[must_use]
	pub fn is_empty(&self) -> bool {
		self.instance.is_empty() && self.team.is_empty()
	}

	/// The violation `fact` is, if either layer forbids it.
	#[must_use]
	pub fn judge(&self, fact: &Fact<'_>) -> Option<Violation> {
		let rule = fact.rule();
		[(Layer::Instance, &self.instance), (Layer::Team, &self.team)]
			.into_iter()
			.find_map(|(layer, rules)| {
				let reason = fact.broken(rules.get(&rule)?)?;
				Some(Violation {
					rule,
					layer,
					reason,
				})
			})
	}

	/// The rules that are on for `team`.
	///
	/// # Errors
	/// Database failures only.
	pub async fn load(db: impl PgExecutor<'_>, team: TeamId) -> Result<Self, sqlx::Error> {
		let rows: Vec<(Option<i64>, String, Vec<String>)> = sqlx::query_as(
			"SELECT team_id, rule, allowed FROM policy_rules
			WHERE enabled AND (team_id IS NULL OR team_id = $1)",
		)
		.bind(team.0)
		.fetch_all(db)
		.await?;
		let mut policy = Self::default();
		for (owner, rule, allowed) in rows {
			// A rule of a newer release is left to the release that knows it.
			let Some(rule) = Rule::parse(&rule) else {
				continue;
			};
			match owner {
				None => policy.instance.insert(rule, allowed),
				Some(_) => policy.team.insert(rule, allowed),
			};
		}
		Ok(policy)
	}
}

/// What an exception is granted to, and what a violation is listed against.
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "PolicyResourceKind"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
	Application,
	Database,
	Stack,
	Bucket,
	Model,
	CronTask,
	GitProvider,
}

impl Kind {
	#[must_use]
	pub fn key(self) -> &'static str {
		match self {
			Self::Application => "application",
			Self::Database => "database",
			Self::Stack => "stack",
			Self::Bucket => "bucket",
			Self::Model => "model",
			Self::CronTask => "cron_task",
			Self::GitProvider => "git_provider",
		}
	}
}

/// One resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Resource {
	pub kind: Kind,
	pub id: i64,
}

impl Resource {
	#[must_use]
	pub fn new(kind: Kind, id: i64) -> Self {
		Self { kind, id }
	}

	/// The resource a container's service name stands for.
	fn of_service(service: &str) -> Option<Self> {
		let (kind, rest) = [
			("app-", Kind::Application),
			("db-", Kind::Database),
			("pooler-", Kind::Database),
			("bucket-", Kind::Bucket),
			("stack-", Kind::Stack),
			("model-", Kind::Model),
		]
		.into_iter()
		.find_map(|(prefix, kind)| Some((kind, service.strip_prefix(prefix)?)))?;
		let id = rest.split('-').next()?.parse().ok()?;
		Some(Self { kind, id })
	}
}

/// Proof that [`check`] ran. Only this module makes one, and the rows of new and changed
/// resources cannot be written without it.
#[derive(Debug, Clone, Copy)]
#[must_use]
pub struct Cleared(());

/// Refuses a change that would break a rule of `team`. `resource` is what is being changed,
/// `None` for one that does not exist yet; its exceptions apply.
///
/// # Errors
/// [`ServerError::PolicyBlocked`] naming the rule and what to change.
pub async fn check(
	db: &PgPool,
	team: TeamId,
	resource: Option<Resource>,
	facts: &[Fact<'_>],
) -> AppResult<Cleared> {
	if facts.is_empty() {
		return Ok(Cleared(()));
	}
	check_on(&mut *db.acquire().await?, team, resource, facts).await
}

/// [`check`] of a save that changes a resource: only what it turns on is judged, so turning
/// something off or making it stricter is never refused.
///
/// # Errors
/// As [`check`].
pub async fn check_change(
	db: &PgPool,
	team: TeamId,
	resource: Resource,
	before: &[Fact<'_>],
	after: &[Fact<'_>],
) -> AppResult<Cleared> {
	let new: Vec<Fact<'_>> = after
		.iter()
		.filter(|f| !before.contains(f))
		.copied()
		.collect();
	check(db, team, Some(resource), &new).await
}

/// [`check`] inside the caller's transaction.
pub(crate) async fn check_on(
	conn: &mut PgConnection,
	team: TeamId,
	resource: Option<Resource>,
	facts: &[Fact<'_>],
) -> AppResult<Cleared> {
	let policy = Policy::load(&mut *conn, team).await?;
	// Collected, not kept as an iterator: it would hold a closure across the query below.
	let mut violations = Vec::new();
	for fact in facts {
		violations.extend(policy.judge(fact));
	}
	if violations.is_empty() {
		return Ok(Cleared(()));
	}
	let lifted: Vec<String> = match resource {
		Some(r) => {
			sqlx::query_scalar(
				"SELECT rule FROM policy_exceptions
				WHERE team_id = $1 AND resource_kind = $2 AND resource_id = $3",
			)
			.bind(team.0)
			.bind(r.kind.key())
			.bind(r.id)
			.fetch_all(&mut *conn)
			.await?
		}
		None => Vec::new(),
	};
	violations.retain(|v| !lifted.iter().any(|l| l == v.rule.key()));
	match violations.first() {
		Some(violation) => Err(ServerError::PolicyBlocked(violation.to_string())),
		None => Ok(Cleared(())),
	}
}

/// What the rules see of a container. Databases, poolers, buckets and podkit's own helpers
/// run podkit's images, so their images are not judged.
pub(crate) fn spec_facts(spec: &DeploySpec, kind: Kind, own_image: bool) -> Vec<Fact<'_>> {
	let mut facts = Vec::new();
	match &spec.source {
		Source::Image {
			reference,
			pull: true,
			..
		} if own_image => facts.push(Fact::Image(reference)),
		Source::Image { .. } => {}
		Source::Git {
			repo_url, build, ..
		} => {
			facts.push(Fact::GitRepo(repo_url));
			facts.extend(builder_fact(build));
		}
		Source::Upload { build, .. } => facts.extend(builder_fact(build)),
	}
	facts.extend(spec.options.cap_add.iter().map(|c| Fact::Capability(c)));
	facts.extend(spec.volumes.iter().filter_map(|v| match &v.source {
		VolumeSource::HostPath { root, .. } => Some(Fact::HostFolder(root)),
		VolumeSource::Named | VolumeSource::Tmpfs { .. } => None,
	}));
	match kind {
		Kind::Database => facts.extend(
			spec.published_ports
				.iter()
				.map(|p| Fact::DatabasePort(i64::from(p.host))),
		),
		Kind::Bucket if spec.routing.is_some() => facts.push(Fact::PublicBucket),
		Kind::Application => {
			let open = spec.routing.as_ref().is_some_and(|r| {
				r.access
					.as_ref()
					.is_none_or(|a| !protected(&a.allow, i64::from(!a.basic_auth.is_empty())))
			});
			if open {
				facts.push(Fact::OpenApp);
			}
		}
		Kind::Stack => stack_exposure(spec, &mut facts),
		_ => {}
	}
	facts
}

/// The services of a stack made from a template that the template says are databases, as the
/// agent's service names: their image in the template is a database, whatever the stack names
/// now.
pub(crate) fn template_databases(stack: i64, source: &str) -> Vec<String> {
	let loaded = source
		.strip_prefix("template:")
		.and_then(|t| t.split('@').next())
		.and_then(crate::templates::find);
	loaded.map_or_else(Vec::new, |loaded| {
		loaded
			.services
			.iter()
			.filter(|s| database_image(&s.image))
			.map(|s| crate::stacks::translate::service_name(stack, &s.name))
			.collect()
	})
}

/// What the rules see of one stack service; every published port of one of `databases` is a
/// database's.
pub(crate) fn stack_facts<'a>(spec: &'a DeploySpec, databases: &[String]) -> Vec<Fact<'a>> {
	let mut facts = spec_facts(spec, Kind::Stack, true);
	if databases.contains(&spec.service) {
		facts.extend(published(spec).map(|p| Fact::DatabasePort(i64::from(p.host))));
	}
	facts
}

/// The ports of a spec that are reached from outside the server: one bound to loopback is not.
fn published(spec: &DeploySpec) -> impl Iterator<Item = &PublishedPort> {
	spec.published_ports.iter().filter(|p| {
		!p.host_ip
			.as_deref()
			.and_then(|ip| ip.parse::<IpAddr>().ok())
			.is_some_and(|ip| ip.is_loopback())
	})
}

/// Whether access rules leave someone out: a basic-auth user, or an allow list that does not
/// cover every address.
pub(crate) fn protected(allow: &[String], users: i64) -> bool {
	if users > 0 {
		return true;
	}
	let ranges: Vec<Cidr> = allow.iter().filter_map(|c| Cidr::parse(c).ok()).collect();
	!ranges.is_empty() && !cidr::covers_all(&ranges)
}

/// The ports databases listen on: `PostgreSQL` and `PgBouncer`, `MySQL` and `MariaDB`, `MongoDB`,
/// Redis and Valkey, `ClickHouse`'s HTTP port.
const DATABASE_PORTS: [u16; 8] = [5432, 6432, 3306, 33060, 27017, 6379, 8123, 5984];

/// Image names that are a database whatever port they are told to listen on.
const DATABASE_IMAGES: [&str; 15] = [
	"couchdb",
	"postgres",
	"postgresql",
	"postgis",
	"pgvector",
	"timescaledb",
	"mysql",
	"mariadb",
	"percona",
	"mongo",
	"mongodb",
	"redis",
	"valkey",
	"clickhouse",
	"clickhouse-server",
];

fn database_image(reference: &str) -> bool {
	let name = reference.split('@').next().unwrap_or_default();
	let name = name.rsplit('/').next().unwrap_or_default();
	let name = name.split(':').next().unwrap_or_default();
	DATABASE_IMAGES.iter().any(|d| name.eq_ignore_ascii_case(d))
}

/// A stack service's published database ports and its domains.
fn stack_exposure<'a>(spec: &'a DeploySpec, facts: &mut Vec<Fact<'a>>) {
	let database =
		matches!(&spec.source, Source::Image { reference, .. } if database_image(reference));
	facts.extend(
		published(spec)
			.filter(|p| database || DATABASE_PORTS.contains(&p.container))
			.map(|p| Fact::DatabasePort(i64::from(p.host))),
	);
	if let Some(routing) = &spec.routing {
		facts.extend(routing.http_hosts.iter().map(|h| Fact::StackDomain(h)));
	}
}

/// The image a static site is built in.
fn builder_fact(build: &Build) -> Option<Fact<'_>> {
	match build {
		Build::Static(site) => Some(Fact::Image(&site.builder_image)),
		Build::Dockerfile { .. } | Build::Nixpacks | Build::Railpack => None,
	}
}

/// The resource a container belongs to and the facts its spec shows. `origin` says where the
/// image of an application came from ([`origin`]), and replaces what the spec says of it: a
/// spec that reuses an image names neither the registry nor the repository behind it.
async fn facts_of_spec<'a>(
	db: &PgPool,
	spec: &'a DeploySpec,
	origin: Option<&'a [String]>,
) -> Result<Option<(Resource, Vec<Fact<'a>>)>, sqlx::Error> {
	// A container of no resource is podkit's own helper.
	let Some(resource) = Resource::of_service(&spec.service) else {
		return Ok(None);
	};
	let own_image = match resource.kind {
		Kind::Application | Kind::Stack => true,
		// A catalog engine's image is podkit's; a custom one is the team's.
		Kind::Model => {
			sqlx::query_scalar(
				"SELECT EXISTS (SELECT 1 FROM models WHERE id = $1 AND engine = 'custom')",
			)
			.bind(resource.id)
			.fetch_one(db)
			.await?
		}
		_ => false,
	};
	let mut facts = if resource.kind == Kind::Stack {
		let source: Option<String> = sqlx::query_scalar("SELECT source FROM stacks WHERE id = $1")
			.bind(resource.id)
			.fetch_optional(db)
			.await?;
		stack_facts(
			spec,
			&template_databases(resource.id, &source.unwrap_or_default()),
		)
	} else {
		spec_facts(spec, resource.kind, own_image)
	};
	if let Some(origin) = origin {
		facts.retain(|f| !matches!(f, Fact::Image(_) | Fact::GitRepo(_)));
		facts.extend(origin.iter().filter_map(|k| Fact::parse(k)));
	}
	Ok(Some((resource, facts)))
}

/// What the container named `service` last ran with.
async fn last_ran(db: &PgPool, service: &str) -> Result<Vec<String>, sqlx::Error> {
	let facts: Option<Vec<String>> =
		sqlx::query_scalar("SELECT facts FROM policy_ran WHERE service = $1")
			.bind(service)
			.fetch_optional(db)
			.await?;
	Ok(facts.unwrap_or_default())
}

/// In a record: the container ran before there were records, so all of it is kept.
const EVERYTHING: &str = "*";

/// The deploy-time check, for [`crate::quotas::guard`]. `keep` is given for a re-run of what
/// already ran: the facts the service last ran with, and these, are not judged again.
///
/// # Errors
/// [`ServerError::PolicyBlocked`] naming the rule and what to change.
pub(crate) async fn spec(
	db: &PgPool,
	team: TeamId,
	spec: &DeploySpec,
	origin: Option<&[String]>,
	keep: Option<&[String]>,
) -> AppResult<()> {
	let Some((resource, mut facts)) = facts_of_spec(db, spec, origin).await? else {
		return Ok(());
	};
	if let Some(also) = keep
		&& !facts.is_empty()
	{
		drop_kept(&mut facts, also, &last_ran(db, &spec.service).await?);
	}
	let _cleared = check(db, team, Some(resource), &facts).await?;
	Ok(())
}

fn drop_kept(facts: &mut Vec<Fact<'_>>, also: &[String], ran: &[String]) {
	facts.retain(|f| {
		let key = f.key();
		!also
			.iter()
			.chain(ran)
			.any(|kept| *kept == key || kept == EVERYTHING)
	});
}

/// Records that the container of `spec` runs: what a later re-run of it may keep. Returns
/// what was recorded.
///
/// # Errors
/// Database failures only.
pub(crate) async fn ran(
	db: &PgPool,
	spec: &DeploySpec,
	origin: Option<&[String]>,
) -> Result<Vec<String>, sqlx::Error> {
	let Some((_, facts)) = facts_of_spec(db, spec, origin).await? else {
		return Ok(Vec::new());
	};
	let keys: Vec<String> = facts.iter().map(Fact::key).collect();
	sqlx::query(
		"INSERT INTO policy_ran (service, facts) VALUES ($1, $2)
		ON CONFLICT (service) DO UPDATE SET facts = $2",
	)
	.bind(&spec.service)
	.bind(&keys)
	.execute(db)
	.await?;
	Ok(keys)
}

/// [`check`] for mounting a volume: one of a volume source is a folder of the server.
///
/// # Errors
/// [`ServerError::PolicyBlocked`].
pub(crate) async fn check_mount(
	db: &PgPool,
	team: TeamId,
	resource: Option<Resource>,
	source: Option<VolumeSourceId>,
	volume: Option<VolumeId>,
) -> AppResult<()> {
	let root: Option<String> = sqlx::query_scalar(
		"SELECT root::TEXT FROM volume_sources
		WHERE id = COALESCE($1, (SELECT source_id FROM volumes WHERE id = $2))",
	)
	.bind(source)
	.bind(volume)
	.fetch_optional(db)
	.await?;
	if let Some(root) = root {
		let _cleared = check(db, team, resource, &[Fact::HostFolder(&root)]).await?;
	}
	Ok(())
}

/// The same for a build on a build server, which runs before any container spec exists.
///
/// # Errors
/// [`ServerError::PolicyBlocked`] naming the rule and what to change.
pub(crate) async fn build(
	db: &PgPool,
	team: TeamId,
	request: &BuildRequest,
	keep: bool,
) -> AppResult<()> {
	let mut facts: Vec<Fact<'_>> = std::iter::once(Fact::GitRepo(&request.repo_url))
		.chain(builder_fact(&request.build))
		.collect();
	if keep {
		drop_kept(&mut facts, &[], &last_ran(db, &request.service).await?);
	}
	let _cleared = check(db, team, Resource::of_service(&request.service), &facts).await?;
	Ok(())
}
