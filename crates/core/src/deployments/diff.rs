//! The deploy diff: what the next deploy of an application changes compared with the last one
//! that succeeded (#223).
//!
//! A deployment that reaches `running` keeps a [`Fingerprint`] of what it ran with: where the
//! image comes from, the name of every environment variable with a keyed tag of its value, and
//! the settings that shape a deploy. The diff builds the fingerprint of the spec the next deploy
//! would send and compares the two. A value never appears, in the row or in the diff: only that a
//! variable was added, removed or changed. The tag is keyed with the instance's secret key
//! ([`SecretBox::tag`]), so the rows say nothing about a value to someone who can read the
//! database but not the key.

use std::collections::BTreeMap;

use crypto::age::SecretBox;
use proto::DeploySpec;
use serde::{Deserialize, Serialize};

use crate::applications::{Application, SourceKind};
use crate::auth::permission::{Action, Resource, authorize};
use crate::canary::Policy;
use crate::error::{AppResult, ServerError};
use crate::ids::{ApplicationId, DeploymentId, ProjectId, TeamId, UserId};
use crate::jobs::JobFailure;
use crate::scope;
use crate::state::AppState;

/// What one deployment ran with.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fingerprint {
	/// The image reference, or the repository and branch.
	pub source: String,
	/// Variable name to the keyed tag of its value.
	pub env: BTreeMap<String, String>,
	/// Setting name to how it reads, one line.
	pub settings: BTreeMap<String, String>,
}

/// The one setting a fingerprint holds only while it is set, so that applications without one
/// show no change.
const PREDEPLOY: &str = "pre-deploy command";

fn mebibytes(bytes: i64) -> String {
	format!("{} MB", bytes / (1024 * 1024))
}

fn domains(spec: &DeploySpec) -> String {
	let Some(routing) = &spec.routing else {
		return "not routed".to_owned();
	};
	let mut names: Vec<String> = Vec::new();
	names.extend(routing.http_hosts.iter().cloned());
	names.extend(routing.https_hosts.iter().cloned());
	names.extend(routing.dns_hosts.iter().map(|h| h.host.clone()));
	names.extend(
		routing
			.paths
			.iter()
			.map(|p| format!("{}{}", p.host, p.prefix)),
	);
	names.extend(routing.tunnel_hosts.iter().cloned());
	names.extend(routing.edge_hosts.iter().cloned());
	names.sort();
	names.dedup();
	names.join(", ")
}

/// What the application is set to run: its image reference, or its repository and branch. Read
/// from the application, not from a deployment: what the agent reports after a pull (a digest)
/// or a build (a tag) is not what the owner configured, and would show as a change every time.
#[must_use]
pub fn source_of(application: &Application) -> String {
	match application.source_kind {
		SourceKind::Image => application.image.clone().unwrap_or_default(),
		SourceKind::Git => format!(
			"{} at {}",
			application.repo_url.as_deref().unwrap_or_default(),
			application.git_ref
		),
		SourceKind::Upload => "an uploaded directory".to_owned(),
	}
}

/// How a [`Fingerprint`] records a variable's value.
#[must_use]
pub fn env_tag(secrets: &SecretBox, value: &str) -> String {
	secrets.tag("deploy-diff-env", value)
}

impl Fingerprint {
	/// The fingerprint of `spec`, run for `application`; `secrets` tags the variables' values.
	#[must_use]
	pub fn of(spec: &DeploySpec, application: &Application, secrets: &SecretBox) -> Self {
		let source = source_of(application);
		let env = spec
			.env
			.iter()
			.map(|(name, value)| (name.clone(), env_tag(secrets, value)))
			.collect();
		let mut settings = BTreeMap::new();
		let mut set = |name: &str, value: String| {
			settings.insert(name.to_owned(), value);
		};
		set(
			"replicas",
			spec.replicas.map_or_else(
				|| "1".to_owned(),
				|r| {
					format!(
						"{} (surge {}, unavailable {}{})",
						r.count,
						r.max_surge,
						r.max_unavailable,
						if r.sticky { ", sticky sessions" } else { "" }
					)
				},
			),
		);
		set(
			"memory limit",
			spec.memory_bytes
				.map_or_else(|| "none".to_owned(), mebibytes),
		);
		set(
			"cpu limit",
			spec.cpu_cores
				.map_or_else(|| "none".to_owned(), |c| format!("{c} cores")),
		);
		set("domains", domains(spec));
		set(
			"health check",
			spec.health
				.as_ref()
				.map_or_else(|| "off".to_owned(), |g| format!("{:?}", g.check)),
		);
		set(
			"canary",
			spec.canary.map_or_else(
				|| "off".to_owned(),
				|c| {
					format!(
						"{}% every {}s, limit {}\u{2030}",
						c.step_percent, c.interval_secs, c.max_error_permille
					)
				},
			),
		);
		set(
			"sleep when idle",
			spec.sleep
				.map_or_else(|| "off".to_owned(), |s| format!("after {}s", s.idle_secs)),
		);
		Self {
			source,
			env,
			settings,
		}
	}
}

impl Fingerprint {
	/// Adds the pre-deploy command, which is a setting of the application and not of the
	/// spec: a restart or a rollback sends none.
	pub fn set_predeploy(&mut self, setting: &crate::predeploy::Settings) {
		if !setting.command.is_empty() {
			self.settings.insert(
				PREDEPLOY.to_owned(),
				format!("{} (at most {}s)", setting.command, setting.timeout_secs),
			);
		}
	}

	/// Tags the variables that read a secret as they are written, not as they resolved
	/// (`templates`: name, value, text): the diff fetches no secret, so it compares the text.
	pub fn keep_references(
		&mut self,
		spec: &DeploySpec,
		templates: &[(String, String, String)],
		secrets: &SecretBox,
	) {
		for (name, value, template) in templates {
			// podkit's own variables may have replaced it since.
			if spec.env.iter().any(|(k, v)| k == name && v == value) {
				self.env.insert(name.clone(), env_tag(secrets, template));
			}
		}
	}
}

/// One setting that differs. `from` is absent for a setting the last deployment did not have.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "DeploymentsDiffChange"))]
pub struct Change {
	pub name: String,
	pub from: Option<String>,
	pub to: String,
}

/// The environment variables that differ, by name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct EnvChanges {
	pub added: Vec<String>,
	pub removed: Vec<String>,
	pub changed: Vec<String>,
}

/// The deployment the diff is against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Previous {
	pub deployment: DeploymentId,
	pub commit_sha: Option<String>,
	pub image_tag: Option<String>,
}

/// What the next deploy changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct DeployDiff {
	/// The last deployment that succeeded; absent before the first one.
	pub previous: Option<Previous>,
	/// What the next deploy runs: an image reference, or the repository and branch it builds.
	pub source: String,
	/// What the last one ran, when that differs.
	pub source_was: Option<String>,
	/// Absent for someone who may not read the application's variables.
	pub env: Option<EnvChanges>,
	/// Only the settings that differ.
	pub settings: Vec<Change>,
	/// The canary the deploy rolls out with, absent when it replaces the old containers directly.
	pub canary: Option<Policy>,
}

/// How `new` differs from `old`, which is `None` before the first deploy.
#[must_use]
pub fn between(
	old: Option<&Fingerprint>,
	new: &Fingerprint,
) -> (Option<String>, EnvChanges, Vec<Change>) {
	let empty = Fingerprint::default();
	let base = old.unwrap_or(&empty);
	let source_was = old
		.filter(|o| o.source != new.source)
		.map(|o| o.source.clone());
	let mut env = EnvChanges::default();
	for (name, value) in &new.env {
		match base.env.get(name) {
			None => env.added.push(name.clone()),
			Some(was) if was != value => env.changed.push(name.clone()),
			Some(_) => {}
		}
	}
	env.removed = base
		.env
		.keys()
		.filter(|name| !new.env.contains_key(*name))
		.cloned()
		.collect();
	let settings = new
		.settings
		.iter()
		.filter(|(name, value)| base.settings.get(*name) != Some(*value))
		.map(|(name, value)| Change {
			name: name.clone(),
			from: base.settings.get(name).cloned(),
			to: value.clone(),
		})
		.chain(
			base.settings
				.get(PREDEPLOY)
				.filter(|_| !new.settings.contains_key(PREDEPLOY))
				.map(|was| Change {
					name: PREDEPLOY.to_owned(),
					from: Some(was.clone()),
					to: "none".to_owned(),
				}),
		)
		.collect();
	(source_was, env, settings)
}

/// Remembers what `deployment` ran with.
///
/// # Errors
/// The database fails.
pub async fn store(
	db: &sqlx::PgPool,
	deployment: DeploymentId,
	fingerprint: &Fingerprint,
) -> Result<(), sqlx::Error> {
	sqlx::query("UPDATE deployments SET deployed_config = $2 WHERE id = $1")
		.bind(deployment)
		.bind(sqlx::types::Json(fingerprint))
		.execute(db)
		.await?;
	Ok(())
}

#[derive(sqlx::FromRow)]
struct Last {
	id: DeploymentId,
	commit_sha: Option<String>,
	image_tag: Option<String>,
	deployed_config: sqlx::types::Json<Fingerprint>,
}

/// What deploying `app` now would change. Needs `read application`; the variables' names
/// only for someone who may read them.
///
/// # Errors
/// `Forbidden`; the application is not the team's; the next deploy's spec cannot be built.
pub async fn get(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
) -> AppResult<DeployDiff> {
	authorize(&s.db, user, team, Action::Read, Resource::Application).await?;
	let application = scope::application(&s.db, team, project, app).await?;
	let may_read_env = authorize(&s.db, user, team, Action::Read, Resource::EnvVar)
		.await
		.is_ok();
	let spec = super::run::current_spec(s, &application)
		.await
		.map_err(|e| match e {
			JobFailure::Failed(message) => ServerError::Validation(message),
			JobFailure::Cancelled => ServerError::Validation("cancelled".to_owned()),
		})?;
	let last: Option<Last> = sqlx::query_as(
		"SELECT id, commit_sha, image_tag, deployed_config FROM deployments
		WHERE application_id = $1 AND deployed_config IS NOT NULL ORDER BY id DESC LIMIT 1",
	)
	.bind(application.id)
	.fetch_optional(&s.db)
	.await?;
	let mut now = Fingerprint::of(&spec, &application, &s.secrets);
	now.set_predeploy(&crate::predeploy::settings(&s.db, application.id).await?);
	let was = last.as_ref().map(|l| &l.deployed_config.0);
	let (source_was, env, settings) = between(was, &now);
	Ok(DeployDiff {
		previous: last.as_ref().map(|l| Previous {
			deployment: l.id,
			commit_sha: l.commit_sha.clone(),
			image_tag: l.image_tag.clone(),
		}),
		source: now.source,
		source_was,
		env: may_read_env.then_some(env),
		settings,
		canary: spec.canary.map(|c| Policy {
			step_percent: c.step_percent,
			interval_secs: c.interval_secs,
			max_error_permille: c.max_error_permille,
		}),
	})
}
