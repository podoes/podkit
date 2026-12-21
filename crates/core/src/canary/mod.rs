//! Canary rollouts (#223, `docs/canary.md`).
//!
//! An application with a canary policy rolls its next revision out beside the running one:
//! podgate gives the new containers a growing share of the sessions while their `5xx` rate stays
//! under [`Policy::max_error_permille`], and the deploy ends failed, with the old containers still
//! serving, when it does not. The agent that holds the deploy stream does the waiting (see
//! `agent/src/canary.rs`), so a deploy needs nothing from the control plane while it runs, and a
//! control plane that restarts mid-rollout only loses the stream, which makes the agent remove the
//! canary.
//!
//! The policy lives on the application's row as `applications.canary`; `NULL` is off. Only podgate
//! can split traffic by revision, so Traefik servers refuse it.

mod routes;

#[cfg(test)]
mod tests;

use serde::{Deserialize, Serialize};
use sqlx::PgExecutor;
use sqlx::types::Json;

pub use routes::router;

use crate::applications::Application;
use crate::audit::{self, Diff, Target};
use crate::auth::permission::{Action, Resource, authorize};
use crate::change::Change;
use crate::error::{AppResult, ServerError};
use crate::ids::{ApplicationId, DeploymentId, ProjectId, ServerId, TeamId, UserId};
use crate::scope;
use crate::servers::Server;
use crate::state::AppState;

/// What a canary starts from when the request names no value.
pub const DEFAULT: Policy = Policy {
	step_percent: 20,
	interval_secs: 30,
	max_error_permille: 20,
};

/// Why an application with a volume of its own cannot have a canary.
pub const SIDE_BY_SIDE: &str = "Canary rollouts need the old and the new container side by side, which an application with a volume of its own cannot have.";

/// Seconds a rollout may run on top of the ramp itself.
const SLACK_S: u64 = 300;

/// The longest ramp a policy may have, `ceil(100 / step) * interval` seconds (24 hours). A
/// rollout holds one of its server's job places for as long as it runs, so it is bounded.
pub const MAX_RAMP_SECS: u64 = 86_400;

/// The most a rollout may add to the deploy deadline: the longest ramp plus its slack.
pub const MAX_TIMEOUT_SECS: u64 = MAX_RAMP_SECS + SLACK_S;

/// How a canary ramps up and when it is pulled back: podgate's `podgate.canary` fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Policy {
	/// Percent of new sessions it gets first, and what is added each interval: `1..=100`.
	pub step_percent: u32,
	/// Seconds between two judgments: at least `1`.
	pub interval_secs: u32,
	/// Pulled back at this many `5xx` per thousand requests: `1..=1000`.
	pub max_error_permille: u32,
}

impl Policy {
	/// # Errors
	/// [`ServerError::Validation`] naming the field.
	pub fn validate(&self) -> Result<(), ServerError> {
		if !(1..=100).contains(&self.step_percent) {
			return Err(ServerError::Validation(
				"The step must be between 1 and 100 percent".to_owned(),
			));
		}
		if !(1..=86_400).contains(&self.interval_secs) {
			return Err(ServerError::Validation(
				"The interval must be between 1 and 86400 seconds".to_owned(),
			));
		}
		if !(1..=1000).contains(&self.max_error_permille) {
			return Err(ServerError::Validation(
				"The error limit must be between 1 and 1000 per thousand requests".to_owned(),
			));
		}
		self.check_ramp().map_err(ServerError::Validation)
	}

	/// Whether the ramp (every step takes one interval) fits in [`MAX_RAMP_SECS`]. A policy
	/// saved before the limit may not: its deploys then fail with this message until the step is
	/// raised or the interval shortened.
	///
	/// # Errors
	/// A message that says how to fix the policy.
	pub fn check_ramp(&self) -> Result<(), String> {
		let ramp = self.timeout_secs() - SLACK_S;
		if ramp > MAX_RAMP_SECS {
			return Err(format!(
				"This canary would take {ramp} seconds to reach 100 percent ({} steps of {} seconds); at most {MAX_RAMP_SECS} seconds (24 hours) are allowed. Raise the step or shorten the interval.",
				100_u32.div_ceil(self.step_percent.max(1)),
				self.interval_secs
			));
		}
		Ok(())
	}

	/// What the agent is told.
	#[must_use]
	pub fn spec(&self) -> proto::Canary {
		proto::Canary {
			step_percent: self.step_percent,
			interval_secs: self.interval_secs,
			max_error_permille: self.max_error_permille,
		}
	}

	/// The longest a rollout may run before it is rolled back: every step takes one interval,
	/// plus slack for the start. The agent computes the same figure.
	#[must_use]
	pub fn timeout_secs(&self) -> u64 {
		u64::from(100_u32.div_ceil(self.step_percent.max(1))) * u64::from(self.interval_secs)
			+ SLACK_S
	}
}

/// The fields of a policy a request changes; one left out keeps the stored value, or the
/// default when the application had no canary.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Patch {
	pub step_percent: Option<u32>,
	pub interval_secs: Option<u32>,
	pub max_error_permille: Option<u32>,
}

/// A change to the canary: left out keeps it, `null` turns it off, an object turns it on with
/// the fields it names.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
pub struct Update {
	#[serde(default)]
	pub canary: Change<Patch>,
}

impl Update {
	/// `current` with this change applied.
	#[must_use]
	pub fn apply(self, current: Option<Policy>) -> Option<Policy> {
		match self.canary {
			Change::Keep => current,
			Change::Clear => None,
			Change::Set(patch) => {
				let base = current.unwrap_or(DEFAULT);
				Some(Policy {
					step_percent: patch.step_percent.unwrap_or(base.step_percent),
					interval_secs: patch.interval_secs.unwrap_or(base.interval_secs),
					max_error_permille: patch.max_error_permille.unwrap_or(base.max_error_permille),
				})
			}
		}
	}
}

/// The policy, what a new one starts from, and why a canary cannot be turned on yet.
#[derive(Debug, Clone, Serialize)]
pub struct View {
	pub canary: Option<Policy>,
	pub defaults: Policy,
	/// How long a rollout may run before it is rolled back, for the policy in `canary`.
	pub timeout_secs: Option<u64>,
	pub refusals: Vec<String>,
}

/// The canary policy of one application, `None` when it rolls out the plain way.
pub async fn settings(
	db: impl PgExecutor<'_>,
	app: ApplicationId,
) -> Result<Option<Policy>, sqlx::Error> {
	// An application deleted since the caller loaded it has no policy; the caller's own
	// insert under it answers not found.
	let stored: Option<Option<Json<Policy>>> =
		sqlx::query_scalar("SELECT canary FROM applications WHERE id = $1")
			.bind(app)
			.fetch_optional(db)
			.await?;
	Ok(stored.flatten().map(|Json(policy)| policy))
}

/// Whether the running deploy job of `deployment` was claimed for an application with no canary
/// policy. The one-canary-per-server rule is checked at the claim, so a policy set after it waits
/// for the application's next deploy.
pub async fn claimed_plain(
	db: impl PgExecutor<'_>,
	deployment: DeploymentId,
) -> Result<bool, sqlx::Error> {
	sqlx::query_scalar(
		"SELECT EXISTS (SELECT 1 FROM jobs
		WHERE kind = 'deploy' AND target_id = $1 AND status = 'running' AND canary IS FALSE)",
	)
	.bind(deployment.0)
	.fetch_one(db)
	.await
}

/// Whether any application on the host of `server`, whichever team's row it is on, has a canary
/// policy.
pub async fn any_on_server(db: &sqlx::PgPool, server: ServerId) -> Result<bool, sqlx::Error> {
	let hosts: Vec<i64> = crate::servers::host_ids(db, server)
		.await?
		.into_iter()
		.map(|h| h.0)
		.collect();
	sqlx::query_scalar(
		"SELECT EXISTS (SELECT 1 FROM applications WHERE server_id = ANY($1) AND canary IS NOT NULL)",
	)
	.bind(&hosts)
	.fetch_one(db)
	.await
}

/// Refuses a change that would leave an application with a canary and a volume it cannot share
/// between two containers: `volumes` volumes and `scaled` (more than one replica, which the
/// replica settings only allow with shared volumes).
///
/// # Errors
/// [`ServerError::Validation`] with [`SIDE_BY_SIDE`].
pub async fn check_volumes(
	db: impl PgExecutor<'_>,
	app: ApplicationId,
	volumes: usize,
	scaled: bool,
) -> AppResult<()> {
	if volumes > 0 && !scaled && settings(db, app).await?.is_some() {
		return Err(ServerError::Validation(SIDE_BY_SIDE.to_owned()));
	}
	Ok(())
}

/// Refuses a canary on a server whose agent predates it: it would promote the new release at once.
///
/// # Errors
/// [`ServerError::Validation`]; the agent cannot be reached.
pub async fn check_agent(s: &AppState, server: &Server) -> AppResult<()> {
	let health = s.agents.client(s, server).await?.health().await?;
	if health.features.iter().any(|f| f == proto::FEATURE_CANARY) {
		return Ok(());
	}
	Err(ServerError::Validation(NEEDS_NEWER_AGENT.to_owned()))
}

/// What a server whose agent predates canary rollouts is told.
pub const NEEDS_NEWER_AGENT: &str =
	"The agent on this server is too old for canary rollouts; update podkit-agent";

/// Why `app` on `server` cannot have a canary, one sentence each.
///
/// # Errors
/// The database fails.
pub async fn refusals(s: &AppState, app: &Application, server: &Server) -> AppResult<Vec<String>> {
	let mut out = Vec::new();
	if server.proxy_choice().unwrap_or(s.config.ingress_proxy) != proto::Proxy::Podgate {
		out.push("Canary rollouts need podgate on this server.".to_owned());
	}
	let scaled = crate::replicas::config(&s.db, app.id)
		.await?
		.is_some_and(|c| c.is_scaled());
	if !scaled && !crate::volumes::list(&s.db, app.id).await?.is_empty() {
		out.push(SIDE_BY_SIDE.to_owned());
	}
	if crate::sleep::settings(&s.db, app.id)
		.await?
		.sleep_after_s
		.is_some()
	{
		out.push("Canary rollouts and sleeping when idle cannot be combined.".to_owned());
	}
	if crate::failover::mode_of(&s.db, app.id).await? == crate::failover::Mode::Auto {
		out.push("Canary rollouts and automatic failover cannot be combined.".to_owned());
	}
	if crate::edge::edge_server(&s.db, app).await?.is_some() {
		out.push(
			"Canary rollouts need the application to be served by its own server's proxy."
				.to_owned(),
		);
	}
	Ok(out)
}

/// The application's canary policy, and what stops it being turned on. Needs `read application`.
///
/// # Errors
/// `Forbidden`; the application is not the team's.
pub async fn get(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
) -> AppResult<View> {
	authorize(&s.db, user, team, Action::Read, Resource::Application).await?;
	let application = scope::application(&s.db, team, project, app).await?;
	let server = scope::resource_server(&s.db, team, application.server_id).await?;
	let canary = settings(&s.db, application.id).await?;
	let refusals = if canary.is_some() {
		Vec::new()
	} else {
		refusals(s, &application, &server).await?
	};
	Ok(View {
		timeout_secs: canary.map(|p| p.timeout_secs()),
		canary,
		defaults: DEFAULT,
		refusals,
	})
}

fn describe(policy: Option<Policy>) -> String {
	policy.map_or_else(
		|| "off".to_owned(),
		|p| {
			format!(
				"{}% every {}s, limit {}\u{2030}",
				p.step_percent, p.interval_secs, p.max_error_permille
			)
		},
	)
}

/// Changes the application's canary policy; it applies from its next deploy. Needs
/// `update application`.
///
/// # Errors
/// `Forbidden`; `Validation` for a value out of range, or for turning a canary on where it
/// cannot work.
pub async fn set(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
	update: Update,
) -> AppResult<View> {
	authorize(&s.db, user, team, Action::Update, Resource::Application).await?;
	let application = scope::application(&s.db, team, project, app).await?;
	let server = scope::resource_server(&s.db, team, application.server_id).await?;
	let before = settings(&s.db, application.id).await?;
	let after = update.apply(before);
	if let Some(policy) = &after {
		policy.validate()?;
	}
	if after.is_some() && before.is_none() {
		let refused = refusals(s, &application, &server).await?;
		if !refused.is_empty() {
			return Err(ServerError::Validation(refused.join(" ")));
		}
		check_agent(s, &server).await?;
	}
	sqlx::query("UPDATE applications SET canary = $2, updated_at = NOW() WHERE id = $1")
		.bind(application.id)
		.bind(after.map(Json))
		.execute(&s.db)
		.await?;
	if before != after {
		audit::log(
			&s.db,
			user,
			team,
			"app.canary",
			Target::new("application", application.id)
				.named(&application.slug)
				.in_project(application.project_id),
			Diff::new().changed("canary", describe(before), describe(after)),
		)
		.await;
	}
	get(s, user, team, project, app).await
}
