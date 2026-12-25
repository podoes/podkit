//! Whether what an application runs with is still what the providers hold. A check reads the
//! references of the running deployment again and compares keyed tags; it changes nothing.
//! It runs when someone looks or asks, and on a schedule; an application may also ask to be
//! redeployed when it finds a change.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use sqlx::PgPool;
use time::OffsetDateTime;
use tracing::warn;

use super::session::value_mac;
use super::{Client, Provider, assigned, open};
use crate::applications;
use crate::audit::{self, Diff, Target};
use crate::auth::permission::{Action, Resource, authorize};
use crate::deployments;
use crate::error::AppResult;
use crate::ids::{ApplicationId, DeploymentId, ProjectId, SecretProviderId, TeamId, UserId};
use crate::scope;
use crate::state::AppState;

/// Two checks of one application are at least this far apart, however often it is looked at.
const BETWEEN_CHECKS_SECONDS: i32 = 10;
/// The schedule's pace for an application that redeploys on a change, and for the others.
const REDEPLOY_EVERY_SECONDS: i32 = 5 * 60;
const CHECK_EVERY_SECONDS: i32 = 60 * 60;
const TICK: Duration = Duration::from_secs(60);

/// What the pages and the API say about an application's secrets.
#[derive(Debug, Clone, Default, serde::Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "SecretProvidersDriftStatus"))]
pub struct Status {
	/// `<provider>.<ref>` of everything the running deployment read.
	pub references: Vec<String>,
	/// Those whose value is no longer what was deployed.
	pub changed: Vec<String>,
	/// Those that could not be read, each with why.
	pub failed: Vec<String>,
	#[cfg_attr(feature = "openapi", schemars(with = "Option<String>"))]
	#[serde(serialize_with = "text")]
	pub checked_at: Option<OffsetDateTime>,
	/// Whether a change redeploys the application.
	pub redeploy: bool,
}

/// As the rest of the API writes times.
#[allow(clippy::ref_option, reason = "the shape serde calls")]
fn text<S: serde::Serializer>(at: &Option<OffsetDateTime>, s: S) -> Result<S::Ok, S::Error> {
	match at {
		Some(at) => s.collect_str(at),
		None => s.serialize_none(),
	}
}

/// `redeploy`, `checked_at`, `deployment_id`, `changed`, `failed`.
type Row = (
	bool,
	Option<OffsetDateTime>,
	Option<i64>,
	Vec<String>,
	Vec<String>,
);

/// What the last check found, without asking any provider.
async fn stored(db: &PgPool, application: ApplicationId) -> Result<Status, sqlx::Error> {
	let running = deployments::latest_running(db, application).await?;
	let references = match &running {
		Some(d) => {
			sqlx::query_scalar(
				"SELECT p.name || '.' || r.ref FROM deployment_secret_refs r
				JOIN secret_providers p ON p.id = r.provider_id
				WHERE r.deployment_id = $1 ORDER BY 1",
			)
			.bind(d.id)
			.fetch_all(db)
			.await?
		}
		None => Vec::new(),
	};
	let row: Option<Row> = sqlx::query_as(
		"SELECT redeploy, checked_at, deployment_id, changed, failed
		FROM application_secret_checks WHERE application_id = $1",
	)
	.bind(application)
	.fetch_optional(db)
	.await?;
	let mut status = Status {
		references,
		..Status::default()
	};
	if let Some((redeploy, checked_at, deployment, changed, failed)) = row {
		status.redeploy = redeploy;
		// A result of an earlier deployment says nothing about this one.
		if deployment.is_some() && deployment == running.map(|d| d.id.0) {
			status.checked_at = checked_at;
			status.changed = changed;
			status.failed = failed;
		}
	}
	Ok(status)
}

async fn may_read(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
) -> AppResult<()> {
	for resource in [Resource::Application, Resource::EnvVar] {
		authorize(&s.db, user, team, Action::Read, resource).await?;
	}
	scope::application(&s.db, team, project, app).await?;
	Ok(())
}

/// The stored result; needs `read application` and `read env_var`.
///
/// # Errors
/// `Forbidden`; the application is not the team's.
pub async fn status(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
) -> AppResult<Status> {
	may_read(s, user, team, project, app).await?;
	Ok(stored(&s.db, app).await?)
}

/// Reads the providers now (unless that was just done) and says what differs.
///
/// # Errors
/// As [`status`].
pub async fn check(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
) -> AppResult<Status> {
	may_read(s, user, team, project, app).await?;
	run(s, app).await?;
	Ok(stored(&s.db, app).await?)
}

/// Turns redeploying on a change on or off; needs `create deployment`, which is what it
/// does on the user's behalf.
///
/// # Errors
/// `Forbidden`; the application is not the team's.
pub async fn set_redeploy(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
	on: bool,
) -> AppResult<()> {
	authorize(&s.db, user, team, Action::Create, Resource::Deployment).await?;
	let application = scope::application(&s.db, team, project, app).await?;
	sqlx::query(
		"INSERT INTO application_secret_checks (application_id, redeploy) VALUES ($1, $2)
		ON CONFLICT (application_id) DO UPDATE SET redeploy = $2",
	)
	.bind(app)
	.bind(on)
	.execute(&s.db)
	.await?;
	audit::log(
		&s.db,
		user,
		team,
		"app.secret_redeploy",
		Target::new("application", app)
			.named(&application.name)
			.in_project(project),
		Diff::new().set("redeploy", on),
	)
	.await;
	Ok(())
}

#[derive(sqlx::FromRow)]
struct Kept {
	path: String,
	mac: String,
	#[sqlx(flatten)]
	provider: Provider,
}

/// Checks the running deployment of `application`, unless it was checked moments ago.
async fn run(s: &AppState, application: ApplicationId) -> Result<(), sqlx::Error> {
	let Some(deployment) = deployments::latest_running(&s.db, application).await? else {
		return Ok(());
	};
	let kept: Vec<Kept> = sqlx::query_as(
		"SELECT r.ref AS path, r.mac, p.id, p.team_id, p.name, p.kind, p.config,
			p.checked_at, p.check_failure
		FROM deployment_secret_refs r JOIN secret_providers p ON p.id = r.provider_id
		WHERE r.deployment_id = $1 ORDER BY p.name, r.ref",
	)
	.bind(deployment.id)
	.fetch_all(&s.db)
	.await?;
	if kept.is_empty() || !claim(&s.db, application, deployment.id).await? {
		return Ok(());
	}
	let (project, environment): (ProjectId, crate::ids::EnvironmentId) =
		sqlx::query_as("SELECT project_id, environment_id FROM applications WHERE id = $1")
			.bind(application)
			.fetch_one(&s.db)
			.await?;
	let mut clients: HashMap<SecretProviderId, Client> = HashMap::new();
	let (mut changed, mut failed, mut news) = (Vec::new(), Vec::new(), String::new());
	for Kept {
		path,
		mac,
		provider,
	} in kept
	{
		let name = format!("{}.{path}", provider.name);
		if !assigned(&s.db, provider.id, project, environment).await? {
			failed.push(format!(
				"{name}: the provider is no longer enabled for this environment"
			));
			continue;
		}
		let client = match clients.entry(provider.id) {
			std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
			std::collections::hash_map::Entry::Vacant(e) => {
				let Ok(config) = open(&s.secrets, &provider) else {
					failed.push(format!("{name}: the provider cannot be opened"));
					continue;
				};
				e.insert(Client::new(&s.outbound, provider.kind, config))
			}
		};
		match client.get(&path).await {
			Ok(secret) => {
				let now = value_mac(&s.secrets, &secret.value);
				if now != mac {
					news.push_str(&name);
					news.push_str(&now);
					changed.push(name);
				}
			}
			Err(failure) => failed.push(format!("{name}: {failure}")),
		}
	}
	// With a reference unread, what changed is only partly known: the signature stays.
	let signature = (!news.is_empty()).then(|| s.secrets.tag("secret-change", &news));
	sqlx::query(
		"UPDATE application_secret_checks SET changed = $3, failed = $4,
			signature = CASE WHEN cardinality($4) = 0 THEN $5 ELSE signature END,
			redeployed_for = CASE WHEN cardinality($4) = 0 AND $5 IS NULL
				THEN NULL ELSE redeployed_for END
		WHERE application_id = $1 AND deployment_id = $2",
	)
	.bind(application)
	.bind(deployment.id)
	.bind(changed)
	.bind(failed)
	.bind(signature)
	.execute(&s.db)
	.await?;
	Ok(())
}

/// Takes the check for this caller; false when one ran moments ago.
async fn claim(
	db: &PgPool,
	application: ApplicationId,
	deployment: DeploymentId,
) -> Result<bool, sqlx::Error> {
	let done = sqlx::query(
		"INSERT INTO application_secret_checks AS c (application_id, checked_at, deployment_id)
		VALUES ($1, NOW(), $2)
		ON CONFLICT (application_id) DO UPDATE SET checked_at = NOW(), deployment_id = $2,
			changed = CASE WHEN c.deployment_id = $2 THEN c.changed ELSE '{}' END,
			failed = CASE WHEN c.deployment_id = $2 THEN c.failed ELSE '{}' END,
			signature = CASE WHEN c.deployment_id = $2 THEN c.signature END
		WHERE c.checked_at IS NULL OR c.deployment_id IS DISTINCT FROM $2
			OR c.checked_at < NOW() - make_interval(secs => $3)",
	)
	.bind(application)
	.bind(deployment)
	.bind(f64::from(BETWEEN_CHECKS_SECONDS))
	.execute(db)
	.await?;
	Ok(done.rows_affected() > 0)
}

/// The applications of `project` whose secrets changed since what they run was deployed.
///
/// # Errors
/// The database fails.
pub async fn changed_applications(
	db: &PgPool,
	project: ProjectId,
) -> Result<HashSet<ApplicationId>, sqlx::Error> {
	let found: Vec<ApplicationId> = sqlx::query_scalar(
		"SELECT c.application_id FROM application_secret_checks c
		JOIN applications a ON a.id = c.application_id
		JOIN deployments d ON d.id = c.deployment_id AND d.status = 'running'
		WHERE a.project_id = $1 AND cardinality(c.changed) > 0",
	)
	.bind(project)
	.fetch_all(db)
	.await?;
	Ok(found.into_iter().collect())
}

/// Runs the scheduled checks for the life of the process.
pub fn spawn(state: AppState) {
	tokio::spawn(async move {
		let mut interval = tokio::time::interval(TICK);
		loop {
			interval.tick().await;
			if let Err(e) = tick(&state).await {
				warn!("secret drift checks failed: {e}");
			}
		}
	});
}

/// One round: check what is due, then redeploy what asked for it and found a change.
///
/// # Errors
/// The database fails.
pub async fn tick(s: &AppState) -> Result<(), sqlx::Error> {
	// A stopped or never deployed application has no running deployment: never checked.
	let due: Vec<ApplicationId> = sqlx::query_scalar(
		"SELECT a.id FROM applications a
		JOIN LATERAL (SELECT id FROM deployments WHERE application_id = a.id
			AND status = 'running' ORDER BY id DESC LIMIT 1) d ON TRUE
		LEFT JOIN application_secret_checks c ON c.application_id = a.id
		WHERE EXISTS (SELECT 1 FROM deployment_secret_refs r WHERE r.deployment_id = d.id)
			AND (c.checked_at IS NULL OR c.deployment_id IS DISTINCT FROM d.id
				OR c.checked_at < NOW() - make_interval(secs =>
					CASE WHEN c.redeploy THEN $1 ELSE $2 END))",
	)
	.bind(f64::from(REDEPLOY_EVERY_SECONDS))
	.bind(f64::from(CHECK_EVERY_SECONDS))
	.fetch_all(&s.db)
	.await?;
	for application in due {
		run(s, application).await?;
	}
	redeploy(s).await
}

/// Queues one deploy per change for the applications that asked for it: the running image
/// again, so that only the secrets are new.
async fn redeploy(s: &AppState) -> Result<(), sqlx::Error> {
	let changed: Vec<ApplicationId> = sqlx::query_scalar(
		"UPDATE application_secret_checks c SET redeployed_for = c.signature
		WHERE c.redeploy AND c.signature IS NOT NULL AND cardinality(c.failed) = 0
			AND c.signature IS DISTINCT FROM c.redeployed_for
			AND EXISTS (SELECT 1 FROM deployments d
				WHERE d.id = c.deployment_id AND d.status = 'running')
			AND NOT EXISTS (SELECT 1 FROM deployments d WHERE d.application_id = c.application_id
				AND d.status IN ('queued', 'building', 'deploying'))
		RETURNING c.application_id",
	)
	.fetch_all(&s.db)
	.await?;
	for id in changed {
		let (Some(application), Some(running)) = (
			applications::find_by_id(&s.db, id).await?,
			deployments::latest_running(&s.db, id).await?,
		) else {
			continue;
		};
		let reuse = running.image_tag.is_some().then_some(&running);
		if let Err(e) = deployments::queue_as(s, &application, None, reuse, "secret-change").await {
			warn!(
				application = id.0,
				"cannot redeploy after a secret changed: {e}"
			);
		}
	}
	Ok(())
}
