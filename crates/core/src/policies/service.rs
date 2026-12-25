//! Who sets the rules and exceptions, and the list of what breaks them.

use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgExecutor, PgPool};
use time::OffsetDateTime;

use super::{Cleared, Fact, Kind, Layer, Policy, Resource, Rule, hosts, protected};
use crate::audit::{self, Diff, Target};
use crate::auth::permission::{self, Action, Resource as Permitted, authorize};
use crate::environments::clone::plan::Snapshot;
use crate::error::{AppResult, ServerError};
use crate::ids::{ApplicationId, TeamId, UserId};
use crate::models::engines::EngineKind;
use crate::notifications::{self, Event, EventKind};
use crate::quotas::service::is_instance_admin;
use crate::state::AppState;

const MAX_ENTRIES: usize = 100;
const MAX_REASON: usize = 500;

/// One layer's setting of a rule.
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "PolicySetting"))]
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Setting {
	pub enabled: bool,
	/// Hosts, for the list rules.
	#[serde(default)]
	pub allowed: Vec<String>,
}

#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "PolicyRule"))]
#[derive(Debug, Serialize)]
pub struct RuleView {
	pub rule: Rule,
	pub description: &'static str,
	pub takes_list: bool,
	pub instance: Option<Setting>,
	pub team: Option<Setting>,
}

#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "PolicyException"))]
#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Exception {
	pub resource_kind: String,
	pub resource_id: i64,
	pub rule: String,
	pub reason: String,
	#[serde(serialize_with = "rfc3339")]
	#[cfg_attr(feature = "openapi", schemars(with = "String", extend("format" = "date-time")))]
	pub created_at: OffsetDateTime,
}

fn rfc3339<S: serde::Serializer>(t: &OffsetDateTime, s: S) -> Result<S::Ok, S::Error> {
	let text = t
		.format(&time::format_description::well_known::Rfc3339)
		.map_err(serde::ser::Error::custom)?;
	s.serialize_str(&text)
}

/// A resource that breaks a rule.
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "PolicyViolation"))]
#[derive(Debug, Serialize)]
pub struct Broken {
	pub kind: Kind,
	pub id: i64,
	pub name: String,
	pub project_id: Option<i64>,
	pub rule: Rule,
	pub layer: Layer,
	pub reason: String,
}

#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "PoliciesView"))]
#[derive(Debug, Serialize)]
pub struct View {
	pub rules: Vec<RuleView>,
	pub violations: Vec<Broken>,
	pub exceptions: Vec<Exception>,
	/// Whether the caller may set the team's rules.
	pub can_edit: bool,
	/// Whether the caller may set instance rules and grant exceptions.
	pub is_instance_admin: bool,
}

/// The rules of `team`, what breaks them and what is excepted; needs `read team`, or to be
/// the instance administrator, who grants its exceptions.
///
/// # Errors
/// `NotFound` outside the team.
pub async fn view(s: &AppState, user: UserId, team: TeamId) -> AppResult<View> {
	let admin = is_instance_admin(&s.db, user).await?;
	if !admin {
		authorize(&s.db, user, team, Action::Read, Permitted::Team).await?;
	}
	// What the page offers, not what this request needs.
	let can_edit = permission::granted(&s.db, user, team)
		.await?
		.can(Action::Update, Permitted::Team);
	Ok(View {
		rules: rules(&s.db, team).await?,
		violations: violations(s, team).await?,
		exceptions: sqlx::query_as(
			"SELECT resource_kind, resource_id, rule, reason, created_at FROM policy_exceptions
			WHERE team_id = $1 ORDER BY created_at DESC",
		)
		.bind(team.0)
		.fetch_all(&s.db)
		.await?,
		can_edit,
		is_instance_admin: admin,
	})
}

/// Every rule with what each layer says of it.
///
/// # Errors
/// Database failures only.
pub async fn rules(db: &PgPool, team: TeamId) -> AppResult<Vec<RuleView>> {
	let rows: Vec<(Option<i64>, String, bool, Vec<String>)> = sqlx::query_as(
		"SELECT team_id, rule, enabled, allowed FROM policy_rules
		WHERE team_id IS NULL OR team_id = $1",
	)
	.bind(team.0)
	.fetch_all(db)
	.await?;
	let setting = |rule: Rule, instance: bool| {
		rows.iter()
			.find(|(owner, key, ..)| owner.is_none() == instance && key == rule.key())
			.map(|(_, _, enabled, allowed)| Setting {
				enabled: *enabled,
				allowed: allowed.clone(),
			})
	};
	Ok(Rule::ALL
		.into_iter()
		.map(|rule| RuleView {
			rule,
			description: rule.description(),
			takes_list: rule.takes_list(),
			instance: setting(rule, true),
			team: setting(rule, false),
		})
		.collect())
}

/// The setting as stored: entries canonical, and none for a rule without a list.
fn cleaned(rule: Rule, setting: &Setting) -> AppResult<Setting> {
	if !rule.takes_list() || !setting.enabled {
		return Ok(Setting {
			enabled: setting.enabled,
			allowed: Vec::new(),
		});
	}
	let mut allowed = Vec::new();
	for raw in setting.allowed.iter().filter(|e| !e.trim().is_empty()) {
		let entry = match rule {
			Rule::AllowedRegistries => hosts::registry_entry(raw),
			_ => hosts::git_entry(raw),
		}
		.ok_or_else(|| {
			ServerError::Validation(format!(
				"{:?} is not a host such as ghcr.io or git.example.com:8443.",
				raw.trim()
			))
		})?;
		if !allowed.contains(&entry) {
			allowed.push(entry);
		}
	}
	if allowed.is_empty() || allowed.len() > MAX_ENTRIES {
		return Err(ServerError::Validation(format!(
			"{} needs between 1 and {MAX_ENTRIES} hosts.",
			rule.key()
		)));
	}
	Ok(Setting {
		enabled: true,
		allowed,
	})
}

/// Refuses a team setting looser than the instance's.
fn tightens(rule: Rule, team: &Setting, instance: Option<&Vec<String>>) -> AppResult<()> {
	let Some(instance) = instance else {
		return Ok(());
	};
	if !team.enabled {
		return Err(ServerError::Validation(format!(
			"The instance turns {} on. A team cannot turn it off.",
			rule.key()
		)));
	}
	if let Some(extra) = team.allowed.iter().find(|e| !instance.contains(e)) {
		return Err(ServerError::Validation(format!(
			"The instance does not allow {extra}. A team can only tighten {}.",
			rule.key()
		)));
	}
	Ok(())
}

async fn write(
	db: impl sqlx::PgExecutor<'_>,
	team: Option<TeamId>,
	user: UserId,
	rule: Rule,
	setting: &Setting,
) -> Result<(), sqlx::Error> {
	sqlx::query(
		"INSERT INTO policy_rules (team_id, rule, enabled, allowed, updated_by)
		VALUES ($1, $2, $3, $4, $5)
		ON CONFLICT (team_id, rule) DO UPDATE SET enabled = $3, allowed = $4, updated_by = $5,
			updated_at = NOW()",
	)
	.bind(team.map(|t| t.0))
	.bind(rule.key())
	.bind(setting.enabled)
	.bind(&setting.allowed)
	.bind(user.0)
	.execute(db)
	.await?;
	Ok(())
}

fn change_of(rule: Rule, setting: &Setting) -> Diff {
	Diff::new()
		.set("rule", rule.key())
		.set("enabled", setting.enabled)
		.set("allowed", setting.allowed.join(", "))
}

async fn notify(s: &AppState, team: TeamId, rule: Rule, what: &str) {
	let event = Event::new(
		team,
		EventKind::PolicyChanged,
		format!("policy:{}", rule.key()),
		format!("Policy {} {what}", rule.key()),
	)
	.body(rule.description())
	.link(format!("/teams/{team}/settings/policies"));
	notifications::emit(s, event).await;
}

/// Sets a team's rule; needs `update team`. It can only add to what the instance sets.
///
/// # Errors
/// `Validation` for a bad host list or a setting looser than the instance's.
pub async fn set_team(
	s: &AppState,
	user: UserId,
	team: TeamId,
	rule: Rule,
	setting: Setting,
) -> AppResult<()> {
	authorize(&s.db, user, team, Action::Update, Permitted::Team).await?;
	let setting = cleaned(rule, &setting)?;
	let policy = Policy::load(&s.db, team).await?;
	tightens(rule, &setting, policy.instance.get(&rule))?;
	let mut tx = s.db.begin().await?;
	crate::teams::hold(&mut tx, team).await?;
	write(&mut *tx, Some(team), user, rule, &setting).await?;
	tx.commit().await?;
	audit::log(
		&s.db,
		user,
		team,
		"policy.update",
		Target::none("team"),
		change_of(rule, &setting),
	)
	.await;
	let what = if setting.enabled {
		"changed"
	} else {
		"turned off"
	};
	notify(s, team, rule, what).await;
	Ok(())
}

/// Sets an instance rule, which every team follows; the instance administrator only.
///
/// # Errors
/// `Forbidden` for anyone else, `Validation` for a bad host list.
pub async fn set_instance(
	s: &AppState,
	user: UserId,
	rule: Rule,
	setting: Setting,
) -> AppResult<()> {
	require_admin(&s.db, user).await?;
	let setting = cleaned(rule, &setting)?;
	write(&s.db, None, user, rule, &setting).await?;
	if let Some(team) = crate::teams::list_for_user(&s.db, user).await?.first() {
		audit::log(
			&s.db,
			user,
			team.id,
			"policy.instance.update",
			Target::none("instance"),
			change_of(rule, &setting),
		)
		.await;
	}
	let teams: Vec<i64> = sqlx::query_scalar("SELECT id FROM teams")
		.fetch_all(&s.db)
		.await?;
	for team in teams {
		notify(s, TeamId(team), rule, "changed for the whole instance").await;
	}
	Ok(())
}

async fn require_admin(db: &PgPool, user: UserId) -> AppResult<()> {
	if is_instance_admin(db, user).await? {
		return Ok(());
	}
	Err(ServerError::Forbidden)
}

/// Whether `resource` is one of `team`'s.
async fn owned(db: &PgPool, team: TeamId, resource: Resource) -> AppResult<bool> {
	let sql = match resource.kind {
		Kind::Application => {
			"SELECT EXISTS (SELECT 1 FROM applications r JOIN projects p ON p.id = r.project_id
			WHERE r.id = $1 AND p.team_id = $2)"
		}
		Kind::Database => {
			"SELECT EXISTS (SELECT 1 FROM databases r JOIN projects p ON p.id = r.project_id
			WHERE r.id = $1 AND p.team_id = $2)"
		}
		Kind::Stack => {
			"SELECT EXISTS (SELECT 1 FROM stacks r JOIN projects p ON p.id = r.project_id
			WHERE r.id = $1 AND p.team_id = $2)"
		}
		Kind::Bucket => {
			"SELECT EXISTS (SELECT 1 FROM buckets r JOIN environments e ON e.id = r.environment_id
			JOIN projects p ON p.id = e.project_id WHERE r.id = $1 AND p.team_id = $2)"
		}
		Kind::Model => {
			"SELECT EXISTS (SELECT 1 FROM models r JOIN projects p ON p.id = r.project_id
			WHERE r.id = $1 AND p.team_id = $2)"
		}
		Kind::CronTask => {
			"SELECT EXISTS (SELECT 1 FROM cron_tasks r JOIN projects p ON p.id = r.project_id
			WHERE r.id = $1 AND p.team_id = $2)"
		}
		Kind::GitProvider => {
			"SELECT EXISTS (SELECT 1 FROM git_providers WHERE id = $1 AND team_id = $2)"
		}
	};
	Ok(sqlx::query_scalar(sql)
		.bind(resource.id)
		.bind(team.0)
		.fetch_one(db)
		.await?)
}

/// Lifts `rule` for one resource; the instance administrator only.
///
/// # Errors
/// `Forbidden`, `NotFound` for a resource that is not the team's, `Validation` without a
/// reason.
pub async fn grant(
	s: &AppState,
	user: UserId,
	team: TeamId,
	resource: Resource,
	rule: Rule,
	reason: &str,
) -> AppResult<()> {
	require_admin(&s.db, user).await?;
	let reason = reason.trim();
	if reason.is_empty() || reason.chars().count() > MAX_REASON {
		return Err(ServerError::Validation(format!(
			"Say why, in at most {MAX_REASON} characters."
		)));
	}
	if !owned(&s.db, team, resource).await? {
		return Err(ServerError::NotFound);
	}
	let mut tx = s.db.begin().await?;
	crate::teams::hold(&mut tx, team).await?;
	sqlx::query(
		"INSERT INTO policy_exceptions (team_id, resource_kind, resource_id, rule, reason, granted_by)
		VALUES ($1, $2, $3, $4, $5, $6)
		ON CONFLICT (resource_kind, resource_id, rule) DO UPDATE SET reason = $5, granted_by = $6",
	)
	.bind(team.0)
	.bind(resource.kind.key())
	.bind(resource.id)
	.bind(rule.key())
	.bind(reason)
	.bind(user.0)
	.execute(&mut *tx)
	.await?;
	tx.commit().await?;
	audit::log(
		&s.db,
		user,
		team,
		"policy.exception.grant",
		Target::new(resource.kind.key(), resource.id),
		Diff::new().set("rule", rule.key()).set("reason", reason),
	)
	.await;
	notify(s, team, rule, "was lifted for one resource").await;
	Ok(())
}

/// Takes an exception back; the instance administrator only.
///
/// # Errors
/// `Forbidden`, `NotFound` when there is none.
pub async fn revoke(
	s: &AppState,
	user: UserId,
	team: TeamId,
	resource: Resource,
	rule: Rule,
) -> AppResult<()> {
	require_admin(&s.db, user).await?;
	let gone = sqlx::query(
		"DELETE FROM policy_exceptions
		WHERE team_id = $1 AND resource_kind = $2 AND resource_id = $3 AND rule = $4",
	)
	.bind(team.0)
	.bind(resource.kind.key())
	.bind(resource.id)
	.bind(rule.key())
	.execute(&s.db)
	.await?;
	if gone.rows_affected() == 0 {
		return Err(ServerError::NotFound);
	}
	audit::log(
		&s.db,
		user,
		team,
		"policy.exception.revoke",
		Target::new(resource.kind.key(), resource.id),
		Diff::new().set("rule", rule.key()),
	)
	.await;
	Ok(())
}

/// What the rules see of an application's stored settings.
#[derive(Debug, sqlx::FromRow)]
pub struct AppShape {
	id: i64,
	name: String,
	project_id: i64,
	repo_url: Option<String>,
	image: Option<String>,
	builder_image: Option<String>,
	folders: Vec<String>,
	/// Served by the proxy at all: not internal only, and not an MCP server.
	routed: bool,
	allow_cidrs: Vec<String>,
	users: i64,
}

impl AppShape {
	/// The applications of `team`, or one of them.
	///
	/// # Errors
	/// Database failures only.
	pub async fn load(
		db: impl PgExecutor<'_>,
		team: TeamId,
		only: Option<ApplicationId>,
	) -> Result<Vec<Self>, sqlx::Error> {
		sqlx::query_as(
			"SELECT a.id, a.name::TEXT AS name, a.project_id, a.repo_url, a.image,
				CASE WHEN a.build_strategy = 'static' AND a.source_kind <> 'image'
					THEN s.builder_image END AS builder_image,
				ARRAY(SELECT vs.root::TEXT FROM volume_mounts m
					JOIN volumes v ON v.id = m.volume_id
					JOIN volume_sources vs ON vs.id = v.source_id
					WHERE m.application_id = a.id) AS folders,
				NOT COALESCE(r.internal_only, FALSE)
					AND NOT EXISTS (SELECT 1 FROM mcp_servers WHERE application_id = a.id) AS routed,
				COALESCE(r.allow_cidrs, '{}') AS allow_cidrs,
				(SELECT count(*) FROM access_users u WHERE u.application_id = a.id) AS users
			FROM applications a
			JOIN projects p ON p.id = a.project_id
			LEFT JOIN app_static_site s ON s.application_id = a.id
			LEFT JOIN access_rules r ON r.application_id = a.id
			WHERE p.team_id = $1 AND ($2::BIGINT IS NULL OR a.id = $2)
			ORDER BY a.id",
		)
		.bind(team.0)
		.bind(only.map(|a| a.0))
		.fetch_all(db)
		.await
	}

	/// Served to anyone at all.
	fn open(&self) -> bool {
		self.routed && !protected(&self.allow_cidrs, self.users)
	}

	#[must_use]
	pub fn facts(&self) -> Vec<Fact<'_>> {
		let mut facts: Vec<Fact<'_>> = self
			.repo_url
			.iter()
			.map(|u| Fact::GitRepo(u))
			.chain(self.image.iter().map(|i| Fact::Image(i)))
			.chain(self.builder_image.iter().map(|i| Fact::Image(i)))
			.chain(self.folders.iter().map(|f| Fact::HostFolder(f)))
			.collect();
		if self.open() {
			facts.push(Fact::OpenApp);
		}
		facts
	}
}

/// How an application's exposure would be after a change to it.
#[derive(Debug, Default, Clone, Copy)]
pub struct Exposure<'a> {
	pub internal_only: Option<bool>,
	pub allow: Option<&'a [String]>,
	/// Basic-auth users added or removed.
	pub users: i64,
	/// The change publishes the application somewhere new.
	pub publishes: bool,
}

/// Refuses a change that would open `app` to anyone, or publish an open one somewhere new.
/// One that was open before stays as it was: its next deploy is refused.
///
/// The caller holds the application's row ([`lock_application`]) when its change takes
/// protection away, so that two changes cannot each count on what the other removes.
///
/// # Errors
/// [`ServerError::PolicyBlocked`].
pub async fn check_exposure(
	conn: &mut PgConnection,
	team: TeamId,
	app: ApplicationId,
	change: Exposure<'_>,
) -> AppResult<()> {
	let Some(shape) = AppShape::load(&mut *conn, team, Some(app)).await?.pop() else {
		return Ok(());
	};
	let routed = change
		.internal_only
		.map_or(shape.routed, |internal| !internal);
	let allow = change.allow.unwrap_or(&shape.allow_cidrs);
	let open = routed && !protected(allow, shape.users + change.users);
	if open && (change.publishes || !shape.open()) {
		let resource = Resource::new(Kind::Application, app.0);
		let _cleared = super::check_on(conn, team, Some(resource), &[Fact::OpenApp]).await?;
	}
	Ok(())
}

/// Holds the application's row until the transaction ends.
///
/// # Errors
/// Database failures only.
pub async fn lock_application(
	conn: &mut PgConnection,
	app: ApplicationId,
) -> Result<(), sqlx::Error> {
	sqlx::query("SELECT id FROM applications WHERE id = $1 FOR NO KEY UPDATE")
		.bind(app.0)
		.execute(conn)
		.await?;
	Ok(())
}

/// The check of an application as it is set: before its archive is taken.
///
/// # Errors
/// [`ServerError::PolicyBlocked`].
pub(crate) async fn check_application(
	db: &PgPool,
	team: TeamId,
	app: ApplicationId,
) -> AppResult<()> {
	let Some(shape) = AppShape::load(db, team, Some(app)).await?.pop() else {
		return Ok(());
	};
	let resource = Resource::new(Kind::Application, app.0);
	let _cleared = super::check(db, team, Some(resource), &shape.facts()).await?;
	Ok(())
}

struct Found<'a> {
	policy: &'a Policy,
	lifted: Vec<(String, i64, String)>,
	list: Vec<Broken>,
}

impl Found<'_> {
	fn judge(&mut self, resource: Resource, name: &str, project: Option<i64>, facts: &[Fact<'_>]) {
		for violation in facts.iter().filter_map(|f| self.policy.judge(f)) {
			let lifted = self.lifted.iter().any(|(kind, id, rule)| {
				kind == resource.kind.key() && *id == resource.id && rule == violation.rule.key()
			});
			if !lifted {
				self.list.push(Broken {
					kind: resource.kind,
					id: resource.id,
					name: name.to_owned(),
					project_id: project,
					rule: violation.rule,
					layer: violation.layer,
					reason: violation.reason,
				});
			}
		}
	}
}

/// Every resource of `team` that breaks a rule and has no exception for it.
///
/// # Errors
/// Database failures only.
pub async fn violations(s: &AppState, team: TeamId) -> AppResult<Vec<Broken>> {
	let db = &s.db;
	let policy = Policy::load(db, team).await?;
	if policy.is_empty() {
		return Ok(Vec::new());
	}
	let lifted = sqlx::query_as(
		"SELECT resource_kind, resource_id, rule FROM policy_exceptions WHERE team_id = $1",
	)
	.bind(team.0)
	.fetch_all(db)
	.await?;
	let mut found = Found {
		policy: &policy,
		lifted,
		list: Vec::new(),
	};
	for app in AppShape::load(db, team, None).await? {
		let resource = Resource::new(Kind::Application, app.id);
		found.judge(resource, &app.name, Some(app.project_id), &app.facts());
	}
	data_violations(db, team, &mut found).await?;
	stack_violations(s, team, &mut found).await?;
	other_violations(db, team, &mut found).await?;
	Ok(found.list)
}

async fn data_violations(db: &PgPool, team: TeamId, found: &mut Found<'_>) -> AppResult<()> {
	let ports: Vec<(i64, String, i64, i32)> = sqlx::query_as(
		"SELECT d.id, d.name::TEXT, d.project_id, port FROM databases d
		JOIN projects p ON p.id = d.project_id
		LEFT JOIN database_poolers l ON l.database_id = d.id AND l.enabled
		CROSS JOIN LATERAL (VALUES (d.public_port), (l.public_port)) AS ports(port)
		WHERE p.team_id = $1 AND port IS NOT NULL ORDER BY d.id",
	)
	.bind(team.0)
	.fetch_all(db)
	.await?;
	for (id, name, project, port) in ports {
		let resource = Resource::new(Kind::Database, id);
		found.judge(
			resource,
			&name,
			Some(project),
			&[Fact::DatabasePort(port.into())],
		);
	}
	let buckets: Vec<(i64, String, i64, bool, Option<String>)> = sqlx::query_as(
		"SELECT b.id, b.name::TEXT, e.project_id, b.public <> 'off', vs.root::TEXT FROM buckets b
		JOIN environments e ON e.id = b.environment_id
		JOIN projects p ON p.id = e.project_id
		JOIN volumes v ON v.id = b.volume_id
		LEFT JOIN volume_sources vs ON vs.id = v.source_id
		WHERE p.team_id = $1 ORDER BY b.id",
	)
	.bind(team.0)
	.fetch_all(db)
	.await?;
	for (id, name, project, public, folder) in buckets {
		let facts: Vec<Fact<'_>> = public
			.then_some(Fact::PublicBucket)
			.into_iter()
			.chain(folder.as_deref().map(Fact::HostFolder))
			.collect();
		found.judge(
			Resource::new(Kind::Bucket, id),
			&name,
			Some(project),
			&facts,
		);
	}
	Ok(())
}

async fn stack_violations(s: &AppState, team: TeamId, found: &mut Found<'_>) -> AppResult<()> {
	let stacks: Vec<i64> = sqlx::query_scalar(
		"SELECT s.id FROM stacks s JOIN projects p ON p.id = s.project_id
		WHERE p.team_id = $1 ORDER BY s.id",
	)
	.bind(team.0)
	.fetch_all(&s.db)
	.await?;
	for id in stacks {
		let Some(stack) = crate::stacks::find_by_id(&s.db, crate::ids::StackId(id)).await? else {
			continue;
		};
		let keys = crate::stacks::service::stored_facts(s, &stack).await?;
		let facts: Vec<Fact<'_>> = keys.iter().filter_map(|k| Fact::parse(k)).collect();
		let resource = Resource::new(Kind::Stack, id);
		found.judge(resource, &stack.name, Some(stack.project_id.0), &facts);
	}
	Ok(())
}

/// Custom model engines, scheduled tasks with an image of their own, and git providers.
async fn other_violations(db: &PgPool, team: TeamId, found: &mut Found<'_>) -> AppResult<()> {
	let images: Vec<(String, i64, String, i64, String)> = sqlx::query_as(
		"SELECT 'model', m.id, m.name::TEXT, m.project_id, m.image::TEXT FROM models m
		JOIN projects p ON p.id = m.project_id WHERE p.team_id = $1 AND m.engine = 'custom'
		UNION ALL
		SELECT 'cron_task', c.id, c.name::TEXT, c.project_id, c.image::TEXT FROM cron_tasks c
		JOIN projects p ON p.id = c.project_id WHERE p.team_id = $1 AND c.image IS NOT NULL",
	)
	.bind(team.0)
	.fetch_all(db)
	.await?;
	for (kind, id, name, project, image) in images {
		let kind = if kind == "model" {
			Kind::Model
		} else {
			Kind::CronTask
		};
		found.judge(
			Resource::new(kind, id),
			&name,
			Some(project),
			&[Fact::Image(&image)],
		);
	}
	let providers: Vec<(i64, String, String)> = sqlx::query_as(
		"SELECT id, name::TEXT, base_url FROM git_providers WHERE team_id = $1 ORDER BY id",
	)
	.bind(team.0)
	.fetch_all(db)
	.await?;
	for (id, name, url) in providers {
		found.judge(
			Resource::new(Kind::GitProvider, id),
			&name,
			None,
			&[Fact::GitRepo(&url)],
		);
	}
	Ok(())
}

/// The check of a copy of `snap`: a clone, or a pull request preview. The copies are new
/// resources, so no exception of a source carries over. Whether an application is open is left
/// to its deploy, as for any new one.
///
/// # Errors
/// [`ServerError::PolicyBlocked`].
pub(crate) async fn check_copy(s: &AppState, team: TeamId, snap: &Snapshot) -> AppResult<Cleared> {
	if Policy::load(&s.db, team).await?.is_empty() {
		return super::check(&s.db, team, None, &[]).await;
	}
	let shapes = AppShape::load(&s.db, team, None).await?;
	let mut keys = Vec::new();
	for st in &snap.stacks {
		keys.extend(crate::stacks::service::stored_facts(s, &st.stack).await?);
	}
	let apps = shapes
		.iter()
		.filter(|shape| snap.apps.iter().any(|a| a.app.id.0 == shape.id))
		.flat_map(AppShape::facts)
		.filter(|f| *f != Fact::OpenApp);
	// The copy of a stack gets no domain.
	let services = keys
		.iter()
		.filter_map(|k| Fact::parse(k))
		.filter(|f| !matches!(f, Fact::StackDomain(_)));
	let models = snap
		.models
		.iter()
		.filter(|m| m.model.engine == EngineKind::Custom)
		.map(|m| Fact::Image(&m.model.image));
	let tasks = snap
		.cron
		.iter()
		.filter_map(|t| t.image.as_deref().map(Fact::Image));
	let facts: Vec<Fact<'_>> = apps.chain(services).chain(models).chain(tasks).collect();
	super::check(&s.db, team, None, &facts).await
}
