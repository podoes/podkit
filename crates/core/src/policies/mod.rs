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
//!   ran (restart, failover, rollback) is admitted without it: see `guard::rerun`.
//!
//! The instance's rules and the team's both apply. A team can therefore only tighten.

use std::collections::BTreeMap;
use std::fmt;

use proto::{Build, BuildRequest, DeploySpec, Source, VolumeSource};
use sqlx::PgPool;

use crate::error::{AppResult, ServerError};
use crate::ids::{TeamId, VolumeId, VolumeSourceId};

mod hosts;
pub mod routes;
pub mod service;

pub use hosts::{git_host, registry_of};

#[cfg(test)]
mod tests;

/// One row of the table of rules.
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
}

impl Fact<'_> {
	#[must_use]
	pub fn rule(&self) -> Rule {
		match self {
			Self::DatabasePort(_) | Self::PublicBucket => Rule::NoPublicDatabasePorts,
			Self::Image(_) => Rule::AllowedRegistries,
			Self::GitRepo(_) => Rule::AllowedGitHosts,
			Self::Capability(_) | Self::HostFolder(_) => Rule::NoPrivilegedContainerOptions,
			Self::OpenApp => Rule::RequireAccessRulesOnPublicApps,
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
			Self::OpenApp => "the application is public without basic auth or an IP allow list. Add one on its Access tab, or make it internal only.".to_owned(),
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
	pub async fn load(db: &PgPool, team: TeamId) -> Result<Self, sqlx::Error> {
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
	let policy = Policy::load(db, team).await?;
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
			.fetch_all(db)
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
					.is_none_or(|a| a.allow.is_empty() && a.basic_auth.is_empty())
			});
			if open {
				facts.push(Fact::OpenApp);
			}
		}
		_ => {}
	}
	facts
}

/// The image a static site is built in.
fn builder_fact(build: &Build) -> Option<Fact<'_>> {
	match build {
		Build::Static(site) => Some(Fact::Image(&site.builder_image)),
		Build::Dockerfile { .. } | Build::Nixpacks | Build::Railpack => None,
	}
}

/// The deploy-time check, for [`crate::quotas::guard`].
///
/// # Errors
/// [`ServerError::PolicyBlocked`] naming the rule and what to change.
pub(crate) async fn spec(db: &PgPool, team: TeamId, spec: &DeploySpec) -> AppResult<()> {
	// A container of no resource is podkit's own helper.
	let Some(resource) = Resource::of_service(&spec.service) else {
		return Ok(());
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
	let _cleared = check(
		db,
		team,
		Some(resource),
		&spec_facts(spec, resource.kind, own_image),
	)
	.await?;
	Ok(())
}

/// The same for a build on a build server, which runs before any container spec exists.
///
/// # Errors
/// [`ServerError::PolicyBlocked`] naming the rule and what to change.
pub(crate) async fn build(db: &PgPool, team: TeamId, request: &BuildRequest) -> AppResult<()> {
	let facts: Vec<Fact<'_>> = std::iter::once(Fact::GitRepo(&request.repo_url))
		.chain(builder_fact(&request.build))
		.collect();
	let _cleared = check(db, team, Resource::of_service(&request.service), &facts).await?;
	Ok(())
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
