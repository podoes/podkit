//! Infrastructure as code use cases, shared by the JSON API and the web UI: export a
//! project to a file, plan a file against a project, apply it.
//!
//! Every read and every change is authorized like the same action anywhere else in podkit: the
//! apply calls the same services the pages call. Before the first change runs, the permission
//! of every change in the plan is checked, so a caller who may not do all of it changes
//! nothing.

use std::collections::BTreeSet;

use serde_json::Value;

use super::apply::{self, Cx, Options, Report, split_target};
use super::doc::{self, Doc, EnvironmentDoc, ProjectDoc};
use super::objects::{Key, Kind, Secrets, flatten};
use super::plan::{Action, Issue, Plan, diff, validate_doc};
use super::snapshot::{self, Lookup};
use crate::audit::{self, Diff};
use crate::auth::permission::{Action as Do, Resource, authorize};
use crate::domains::Claimant;
use crate::error::{AppResult, ServerError};
use crate::ids::{ApplicationId, NetworkId, ProjectId, StackId, StackServiceId, TeamId, UserId};
use crate::projects::Project;
use crate::scope;
use crate::state::AppState;

/// A file and what goes with it.
#[derive(Debug, Clone, Default)]
pub struct Input {
	pub text: String,
	pub secrets: Secrets,
	pub prune: bool,
	/// Apply only: deploy what was created or changed.
	pub deploy: bool,
}

/// An apply that ran: the plan it followed and what happened.
#[derive(Debug, Clone, serde::Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "IacApplied"))]
pub struct Applied {
	pub plan: Plan,
	pub report: Report,
}

fn bad(e: impl std::fmt::Display) -> ServerError {
	ServerError::Validation(e.to_string())
}

/// Authorizes reading everything a file describes.
pub(crate) async fn authorize_reads(state: &AppState, user: UserId, team: TeamId) -> AppResult<()> {
	for resource in [
		Resource::Project,
		Resource::Application,
		Resource::Database,
		Resource::Stack,
		Resource::Model,
		Resource::EnvVar,
		Resource::Domain,
		Resource::Volume,
		Resource::Server,
		Resource::Cron,
	] {
		authorize(&state.db, user, team, Do::Read, resource).await?;
	}
	Ok(())
}

/// The one project of a project-level file.
fn single(doc: Doc) -> AppResult<ProjectDoc> {
	let mut projects = doc.projects.into_values();
	match (projects.next(), projects.next()) {
		(Some(project), None) => Ok(project),
		(None, _) => Err(bad("the file describes no project")),
		_ => Err(bad(
			"this file describes several projects; import it at the team level instead",
		)),
	}
}

/// Writes `project` as a `podkit.toml`.
///
/// # Errors
/// `Forbidden` without read access to what the file holds; `ProjectNotFound` for another
/// team's project.
pub async fn export(
	state: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
) -> AppResult<String> {
	authorize_reads(state, user, team).await?;
	let project = scope::project(&state.db, team, project).await?;
	let lookup = Lookup::load(state, user, team).await?;
	let snapshot = snapshot::read(state, &project, &lookup).await?;
	let mut doc = Doc::new();
	doc.projects.insert(project.slug.clone(), snapshot.doc);
	doc::render(&doc).map_err(bad)
}

struct Prepared {
	project: Project,
	desired: ProjectDoc,
	lookup: Lookup,
	snapshot: snapshot::Snapshot,
	plan: Plan,
}

async fn prepare(
	state: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	input: &Input,
) -> AppResult<Prepared> {
	authorize_reads(state, user, team).await?;
	let project = scope::project(&state.db, team, project).await?;
	let mut desired = single(doc::parse(&input.text).map_err(bad)?)?;
	fill_limits(state, team, &mut desired).await?;
	let lookup = Lookup::load(state, user, team).await?;
	let mut snapshot = snapshot::read(state, &project, &lookup).await?;
	let (reused, issues) =
		existing_networks(state, team, &desired, &lookup, &snapshot.ids.networks).await?;
	for (id, network) in reused {
		let key = format!("{}/{}", network.server, network.name);
		snapshot.ids.networks.insert(key, id);
		snapshot.doc.networks.push(network);
	}
	let mut plan = compare(
		&snapshot,
		&desired,
		&lookup,
		input,
		Some(project.slug.clone()),
	);
	plan.issues.extend(issues);
	let issues = refused_domains(state, team, &desired, &lookup, &snapshot.ids, &plan).await?;
	plan.issues.extend(issues);
	Ok(Prepared {
		project,
		desired,
		lookup,
		snapshot,
		plan,
	})
}

/// The networks of the file that exist though the project has none by that name in `known`: a
/// snapshot finds a network by its members, and an apply that stopped part way left one with none.
/// One without members is reused. Any other is an issue, since a name is taken once per server.
async fn existing_networks(
	state: &AppState,
	team: TeamId,
	desired: &ProjectDoc,
	lookup: &Lookup,
	known: &std::collections::BTreeMap<String, NetworkId>,
) -> AppResult<(Vec<(NetworkId, doc::NetworkDoc)>, Vec<Issue>)> {
	let mut reused = Vec::new();
	let mut issues = Vec::new();
	for network in &desired.networks {
		let (Some(&server), Some(slug)) = (
			lookup.servers.get(&network.server),
			crate::networks::slugify(&network.name),
		) else {
			continue;
		};
		if known.contains_key(&format!("{}/{}", network.server, network.name)) {
			continue;
		}
		let existing: Option<(NetworkId, bool, bool)> = sqlx::query_as(
			"SELECT n.id, n.internal,
				n.team_id = $3 AND n.name = $4 AND n.kind = 'user' AND NOT n.imported
					AND NOT EXISTS (SELECT 1 FROM resource_networks r WHERE r.network_id = n.id)
			FROM networks n WHERE n.server_id = $1 AND n.slug = $2",
		)
		.bind(server)
		.bind(&slug)
		.bind(team)
		.bind(&network.name)
		.fetch_optional(&state.db)
		.await?;
		match existing {
			None => {}
			Some((id, internal, true)) => reused.push((
				id,
				doc::NetworkDoc {
					name: network.name.clone(),
					server: network.server.clone(),
					internal,
					members: Vec::new(),
				},
			)),
			Some(_) => issues.push(Issue::new(
				format!("networks.{}", network.name),
				format!(
					"a network \"{}\" already exists on server \"{}\"",
					network.name, network.server
				),
			)),
		}
	}
	Ok((reused, issues))
}

/// The hostnames `plan` gives to an application or a stack that an apply would refuse at that
/// point. The changes are walked in the order they run: a hostname that an earlier one lets go of
/// is free, and one that an earlier one took is not.
async fn refused_domains(
	state: &AppState,
	team: TeamId,
	desired: &ProjectDoc,
	lookup: &Lookup,
	ids: &snapshot::Ids,
	plan: &Plan,
) -> AppResult<Vec<Issue>> {
	let mut free = BTreeSet::new();
	let mut given = BTreeSet::new();
	let mut issues = Vec::new();
	for change in plan.changes.iter().filter(|c| c.action != Action::Delete) {
		let slug = change.environment.as_deref().unwrap_or_default();
		let Some(env) = desired.environments.get(slug) else {
			continue;
		};
		let id = ids
			.objects
			.get(&Key::of(change.kind, Some(slug), &change.name))
			.copied();
		let (server, group) = match change.kind {
			Kind::App => (env.apps.get(&change.name).map(|a| &a.server), "apps"),
			Kind::Stack => (env.stacks.get(&change.name).map(|s| &s.server), "stacks"),
			_ => continue,
		};
		let Some(&server) = server.and_then(|name| lookup.servers.get(name)) else {
			continue;
		};
		for f in &change.fields {
			let Some(name) = f.field.strip_prefix("domain.") else {
				continue;
			};
			let host = |v: &Option<Value>| match (change.kind, v) {
				(Kind::App, Some(_)) => Some(name.to_owned()),
				(_, Some(Value::String(target))) => Some(split_target(target).0.to_owned()),
				_ => None,
			};
			let (from, to) = (host(&f.from), host(&f.to));
			if from == to {
				continue;
			}
			if let Some(host) = to {
				let checked = if given.contains(&host) {
					Err(ServerError::DomainTaken)
				} else if free.contains(&host) {
					Ok(())
				} else {
					let claimant = if change.kind == Kind::App {
						Claimant::Application(ApplicationId(id.unwrap_or_default()))
					} else {
						let service = match id {
							Some(id) => {
								crate::stacks::find_service(&state.db, StackId(id), name).await?
							}
							None => None,
						};
						Claimant::StackService(service.map_or(StackServiceId(0), |s| s.id))
					};
					crate::domains::service::check_new(&state.db, team, server, &host, claimant)
						.await
				};
				match checked {
					Ok(()) => {}
					Err(
						e @ (ServerError::DomainTaken
						| ServerError::Validation(_)
						| ServerError::Conflict(_)),
					) => issues.push(Issue::new(
						format!("environments.{slug}.{group}.{}.domains", change.name),
						format!("{host}: {e}"),
					)),
					Err(e) => return Err(e),
				}
				free.remove(&host);
				given.insert(host);
			}
			if let Some(host) = from {
				given.remove(&host);
				free.insert(host);
			}
		}
	}
	Ok(issues)
}

/// Gives what the file leaves without a CPU or memory limit the instance's default, when the
/// team has such a limit, so the plan shows what an apply will make and a second run plans
/// nothing.
async fn fill_limits(state: &AppState, team: TeamId, project: &mut ProjectDoc) -> AppResult<()> {
	let required = crate::quotas::required::required(&state.db, team).await?;
	for environment in project.environments.values_mut() {
		for app in environment.apps.values_mut() {
			required.fill(&mut app.memory_mb, &mut app.cpu);
		}
		for database in environment.databases.values_mut() {
			required.fill(&mut database.memory_mb, &mut database.cpu);
		}
	}
	Ok(())
}

fn compare(
	current: &snapshot::Snapshot,
	desired: &ProjectDoc,
	lookup: &Lookup,
	input: &Input,
	slug: Option<String>,
) -> Plan {
	compare_docs(&current.doc, &current.secrets, desired, lookup, input, slug)
}

fn compare_docs(
	current: &ProjectDoc,
	current_secrets: &Secrets,
	desired: &ProjectDoc,
	lookup: &Lookup,
	input: &Input,
	slug: Option<String>,
) -> Plan {
	let issues = validate_doc(desired, &lookup.refs());
	let now = flatten(current, current_secrets);
	let want = flatten(desired, &input.secrets);
	diff(&now, &want, input.prune).into_plan(slug, input.prune, issues)
}

/// What applying `input.text` to the project would change. Nothing changes.
///
/// # Errors
/// `Validation` for a file that cannot be read; `Forbidden`; `ProjectNotFound`.
pub async fn plan(
	state: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	input: &Input,
) -> AppResult<Plan> {
	Ok(prepare(state, user, team, project, input).await?.plan)
}

/// The permission each change of a plan needs, once each.
fn needed(plan: &Plan, deploy: bool) -> Vec<(Do, Resource)> {
	let mut list: Vec<(Do, Resource)> = Vec::new();
	let mut add = |action: Do, resource: Resource| {
		if !list
			.iter()
			.any(|(a, r)| a.as_str() == action.as_str() && r.as_str() == resource.as_str())
		{
			list.push((action, resource));
		}
	};
	for change in &plan.changes {
		let action = match change.action {
			Action::Create => Do::Create,
			Action::Update => Do::Update,
			Action::Delete => Do::Delete,
		};
		match change.kind {
			Kind::Environment => add(action, Resource::Project),
			Kind::Network => add(Do::Update, Resource::Server),
			Kind::Database => add(action, Resource::Database),
			Kind::Model => add(action, Resource::Model),
			Kind::Stack => add(action, Resource::Stack),
			Kind::Cron => add(action, Resource::Cron),
			Kind::Volume => add(action, Resource::Volume),
			Kind::App => {
				add(action, Resource::Application);
				for f in &change.fields {
					let collection = f.field.split_once('.').map(|(p, _)| p);
					let (create, resource) = match collection {
						Some("env") => (true, Resource::EnvVar),
						Some("domain") => (true, Resource::Domain),
						Some("volume") => (true, Resource::Volume),
						Some("mount") => {
							add(Do::Update, Resource::Application);
							add(Do::Read, Resource::Volume);
							continue;
						}
						Some("link") => {
							add(Do::Update, Resource::Application);
							add(Do::Read, Resource::Model);
							continue;
						}
						_ => continue,
					};
					if create {
						add(
							if f.to.is_some() {
								Do::Create
							} else {
								Do::Delete
							},
							resource,
						);
					}
				}
			}
		}
		if deploy && change.will_redeploy {
			match change.kind {
				Kind::App => add(Do::Create, Resource::Deployment),
				Kind::Stack => add(Do::Update, Resource::Stack),
				_ => {}
			}
		}
	}
	list
}

pub(crate) async fn authorize_plan(
	state: &AppState,
	user: UserId,
	team: TeamId,
	plan: &Plan,
	deploy: bool,
) -> AppResult<()> {
	for (action, resource) in needed(plan, deploy) {
		authorize(&state.db, user, team, action, resource).await?;
	}
	Ok(())
}

/// The outcome of an apply that did not run because the plan has issues.
#[derive(Debug)]
pub enum Outcome {
	/// The plan had issues; nothing changed.
	Refused(Box<Plan>),
	Done(Box<Applied>),
}

/// Applies `input.text` to the project.
///
/// # Errors
/// As [`plan`]; `Forbidden` when any change in the plan needs a permission the caller lacks,
/// before any of it runs.
pub async fn apply(
	state: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	input: &Input,
) -> AppResult<Outcome> {
	let prepared = prepare(state, user, team, project, input).await?;
	if prepared.plan.has_issues() {
		return Ok(Outcome::Refused(Box::new(prepared.plan)));
	}
	authorize_plan(state, user, team, &prepared.plan, input.deploy).await?;
	let mut cx = Cx {
		state,
		user,
		team,
		project: prepared.project.id,
		doc: &prepared.desired,
		secrets: &input.secrets,
		lookup: &prepared.lookup,
		ids: prepared.snapshot.ids.clone(),
	};
	let report = audit::quiet(apply::run(
		&mut cx,
		&prepared.plan,
		Options {
			deploy: input.deploy,
		},
	))
	.await;
	// One event for the whole apply: what it changed is in the report, not in 30 rows.
	audit::log(
		&state.db,
		user,
		team,
		"iac.apply",
		audit::Target::new("project", prepared.project.id)
			.named(&prepared.project.slug)
			.in_project(prepared.project.id),
		Diff::new()
			.set("applied", report.applied.len())
			.set("not_run", report.not_run.len())
			.set("deploys", report.deployed.len())
			.set("failed", report.failed.is_some())
			.set("deploy", input.deploy)
			.set("prune", input.prune)
			.secret("secrets"),
	)
	.await;
	Ok(Outcome::Done(Box::new(Applied {
		plan: prepared.plan,
		report,
	})))
}

// ----- team-level import

/// The plan of one project of an import.
#[derive(Debug, Clone, serde::Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct ProjectPlan {
	pub slug: String,
	pub name: String,
	pub plan: Plan,
}

/// The plan of making `desired` as a new project `slug`, against what `lookup` says the
/// team has. No database is read: it is the plan an import shows, for a check that has no
/// team to ask.
#[must_use]
pub fn plan_of_new(slug: &str, desired: &ProjectDoc, lookup: &Lookup, secrets: Secrets) -> Plan {
	let input = Input {
		text: String::new(),
		secrets,
		prune: true,
		deploy: false,
	};
	compare_docs(
		&fresh_project(&desired.name),
		&Secrets::default(),
		desired,
		lookup,
		&input,
		Some(slug.to_owned()),
	)
}

/// What the default environment of a new project looks like.
fn fresh_project(name: &str) -> ProjectDoc {
	let mut environments = std::collections::BTreeMap::new();
	environments.insert(
		"production".to_owned(),
		EnvironmentDoc {
			name: "production".to_owned(),
			apps: std::collections::BTreeMap::new(),
			databases: std::collections::BTreeMap::new(),
			stacks: std::collections::BTreeMap::new(),
			models: std::collections::BTreeMap::new(),
			cron: std::collections::BTreeMap::new(),
			volumes: std::collections::BTreeMap::new(),
		},
	);
	ProjectDoc {
		name: name.to_owned(),
		environments,
		networks: Vec::new(),
	}
}

async fn existing_slugs(state: &AppState, team: TeamId) -> AppResult<BTreeSet<String>> {
	Ok(crate::projects::list_by_team(&state.db, team)
		.await?
		.into_iter()
		.map(|p| p.project.slug)
		.collect())
}

/// Plans a file that makes new projects: each is compared with a project that has only its
/// default environment.
///
/// # Errors
/// `Forbidden` without `create project` and read access; `Validation` for an unreadable file.
pub async fn import_plan(
	state: &AppState,
	user: UserId,
	team: TeamId,
	input: &Input,
) -> AppResult<Vec<ProjectPlan>> {
	authorize_reads(state, user, team).await?;
	authorize(&state.db, user, team, Do::Create, Resource::Project).await?;
	let mut doc = doc::parse(&input.text).map_err(bad)?;
	if doc.projects.is_empty() {
		return Err(bad("the file describes no project"));
	}
	let lookup = Lookup::load(state, user, team).await?;
	let taken = existing_slugs(state, team).await?;
	let mut plans = Vec::new();
	for (slug, desired) in &mut doc.projects {
		fill_limits(state, team, desired).await?;
		let mut forced = input.clone();
		forced.prune = true;
		let mut fresh = fresh_project(&desired.name);
		let (reused, issues) = existing_networks(
			state,
			team,
			desired,
			&lookup,
			&std::collections::BTreeMap::new(),
		)
		.await?;
		fresh.networks = reused.into_iter().map(|(_, network)| network).collect();
		let mut plan = compare_docs(
			&fresh,
			&Secrets::default(),
			desired,
			&lookup,
			&forced,
			Some(slug.clone()),
		);
		plan.issues.extend(issues);
		let ids = snapshot::Ids::default();
		let issues = refused_domains(state, team, desired, &lookup, &ids, &plan).await?;
		plan.issues.extend(issues);
		if taken.contains(slug) {
			plan.issues.push(Issue::new(
				format!("projects.{slug}"),
				"a project with this slug already exists; import makes new projects, so open it and apply the file there",
			));
		}
		if !crate::validate::slug(slug) {
			plan.issues.push(Issue::new(
				format!("projects.{slug}"),
				"a project is named by a slug: lowercase letters, digits and hyphens",
			));
		}
		if desired.name.trim().is_empty() {
			plan.issues.push(Issue::new(
				format!("projects.{slug}.name"),
				"the name is empty",
			));
		}
		plans.push(ProjectPlan {
			slug: slug.clone(),
			name: desired.name.clone(),
			plan,
		});
	}
	Ok(plans)
}

/// The result of an import: the projects made, each with its apply.
#[derive(Debug, Clone, serde::Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Imported {
	pub slug: String,
	pub project_id: ProjectId,
	pub applied: Applied,
}

#[derive(Debug)]
pub enum ImportOutcome {
	Refused(Vec<ProjectPlan>),
	Done(Vec<Imported>),
}

/// Makes the projects of a file and applies each to its new project, stopping at the first
/// failure.
///
/// # Errors
/// As [`import_plan`]; a failing project is reported in its own report, and the projects
/// after it are not made.
pub async fn import_apply(
	state: &AppState,
	user: UserId,
	team: TeamId,
	input: &Input,
) -> AppResult<ImportOutcome> {
	let plans = import_plan(state, user, team, input).await?;
	if plans.iter().any(|p| p.plan.has_issues()) {
		return Ok(ImportOutcome::Refused(plans));
	}
	for p in &plans {
		let mut forced = Input {
			prune: true,
			..input.clone()
		};
		forced.prune = true;
		authorize_plan(state, user, team, &p.plan, input.deploy).await?;
	}
	let doc = doc::parse(&input.text).map_err(bad)?;
	let done = Box::pin(audit::quiet(async {
		let mut done = Vec::new();
		for (slug, desired) in doc.projects {
			let made =
				crate::projects::service::create(&state.db, user, team, &desired.name, &slug)
					.await?;
			let one = Doc {
				version: doc::VERSION,
				projects: [(slug.clone(), desired)].into(),
			};
			let text = doc::render(&one).map_err(bad)?;
			let sub = Input {
				text,
				secrets: input.secrets.clone(),
				prune: true,
				deploy: input.deploy,
			};
			match apply(state, user, team, made.id, &sub).await? {
				Outcome::Done(applied) => {
					let failed = applied.report.failed.is_some();
					done.push(Imported {
						slug,
						project_id: made.id,
						applied: *applied,
					});
					if failed {
						break;
					}
				}
				Outcome::Refused(plan) => {
					// The project exists but the file did not fit it: say so rather than leave it
					// looking like a clean import.
					done.push(Imported {
						slug,
						project_id: made.id,
						applied: Applied {
							plan: *plan,
							report: Report::default(),
						},
					});
					break;
				}
			}
		}
		Ok::<_, crate::error::ServerError>(done)
	}))
	.await?;
	audit::log(
		&state.db,
		user,
		team,
		"iac.import",
		audit::Target::none("project"),
		Diff::new()
			.set(
				"projects",
				done.iter().map(|i| i.slug.clone()).collect::<Vec<_>>(),
			)
			.set("deploy", input.deploy)
			.secret("secrets"),
	)
	.await;
	Ok(ImportOutcome::Done(done))
}

/// The project the Infrastructure as code page is about; needs `read project`.
///
/// # Errors
/// `Forbidden`; `ProjectNotFound` for another team's project.
pub async fn project(
	state: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
) -> AppResult<Project> {
	authorize(&state.db, user, team, Do::Read, Resource::Project).await?;
	scope::project(&state.db, team, project).await
}
