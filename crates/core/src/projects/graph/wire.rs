//! Applying a wire (and undoing one) through the services that already own each change:
//! network attach (N1), env vars, the model link (AI 05) and deploys. The canvas has no
//! write path of its own; this only orders them and checks, before the first change, that
//! the caller may make every one.

use super::rules::{self, Batch, Change, Intent, Plan, Step, Typed, provider_reference};
use super::{Edge, Graph, Node, NodeKey, build};
use crate::audit::{self, Diff, Target};
use crate::auth::permission::authorize;
use crate::error::{AppResult, ServerError};
use crate::ids::{
	ApplicationId, DomainId, ModelId, NetworkId, ProjectId, StackId, TeamId, UserId, VolumeId,
};
use crate::projects::overview::ResourceKind;
use crate::shared_env::resolve;
use crate::state::AppState;
use crate::{deployments, domains, env_vars, links, networks, stacks, volumes};

/// What a plan changed, for the confirmation toast.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
	pub redeployed: Vec<String>,
	/// The consumer and the provider, after any reversal.
	pub ends: (NodeKey, NodeKey),
}

fn node(graph: &Graph, key: NodeKey) -> AppResult<&Node> {
	// A resource of another team, or of another project, is simply not in this graph.
	graph.node(key).ok_or(ServerError::NotFound)
}

/// Every permission the plan needs, before anything changes.
async fn allowed(s: &AppState, user: UserId, team: TeamId, plan: &Plan) -> AppResult<()> {
	for (action, resource) in plan.needs() {
		authorize(&s.db, user, team, action, resource).await?;
	}
	Ok(())
}

/// The plan for wiring `from` to `to`, checked against the caller's permissions: what the
/// popover shows and what the POST will run.
///
/// # Errors
/// `NotFound` for a resource that is not in the project (another team's included),
/// `Validation` with the reason for a refused wire, `Forbidden` for a missing permission.
pub async fn preview(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	from: NodeKey,
	to: NodeKey,
	typed: Option<Typed<'_>>,
) -> AppResult<(Graph, Plan)> {
	let graph = build(s, user, team, project).await?;
	node(&graph, from)?;
	node(&graph, to)?;
	let plan = rules::plan(&graph, from, to, typed).map_err(|r| ServerError::Validation(r.0))?;
	allowed(s, user, team, &plan).await?;
	Ok((graph, plan))
}

/// The plan for removing `edge`, checked like [`preview`].
///
/// # Errors
/// As [`preview`].
pub async fn unpreview(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	edge: &Edge,
) -> AppResult<(Graph, Plan)> {
	let graph = build(s, user, team, project).await?;
	node(&graph, edge.from)?;
	node(&graph, edge.to)?;
	let plan = rules::unplan(&graph, edge).map_err(|r| ServerError::Validation(r.0))?;
	allowed(s, user, team, &plan).await?;
	Ok((graph, plan))
}

/// Wires `from` to `to`: re-validates, then runs the plan.
///
/// # Errors
/// As [`preview`], plus whatever a service refuses on the way.
pub async fn wire(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	from: NodeKey,
	to: NodeKey,
	typed: Option<Typed<'_>>,
) -> AppResult<Applied> {
	let (graph, plan) = preview(s, user, team, project, from, to, typed).await?;
	run(s, user, team, project, &graph, &plan).await
}

/// Removes the link `edge`.
///
/// # Errors
/// As [`unpreview`].
pub async fn unwire(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	edge: &Edge,
) -> AppResult<Applied> {
	let (graph, plan) = unpreview(s, user, team, project, edge).await?;
	run(s, user, team, project, &graph, &plan).await
}

async fn run(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	graph: &Graph,
	plan: &Plan,
) -> AppResult<Applied> {
	let mut redeployed = Vec::new();
	for step in &plan.steps {
		run_step(s, user, team, project, graph, plan.ends(), step).await?;
		if let Step::Redeploy { node: key } = step {
			redeployed.push(node(graph, *key)?.name.clone());
		}
	}
	audit_external(s, user, team, project, graph, plan).await?;
	Ok(Applied {
		redeployed,
		ends: plan.ends(),
	})
}

/// `external.link` or `external.unlink` (`bucket.…` for a storage bucket), once the plan's
/// changes are made.
async fn audit_external(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	graph: &Graph,
	plan: &Plan,
) -> AppResult<()> {
	let Intent::External {
		consumer, provider, ..
	} = &plan.intent
	else {
		return Ok(());
	};
	let mut names = Vec::new();
	let bucket = provider.kind == ResourceKind::Bucket;
	let mut action = if bucket {
		"bucket.link"
	} else {
		"external.link"
	};
	for step in &plan.steps {
		match step {
			Step::SetVariable { key, .. } => names.push(key.as_str()),
			Step::RemoveVariable { key, .. } => {
				action = if bucket {
					"bucket.unlink"
				} else {
					"external.unlink"
				};
				names.push(key.as_str());
			}
			_ => {}
		}
	}
	audit::log(
		&s.db,
		user,
		team,
		action,
		Target::new(if bucket { "bucket" } else { "external" }, provider.id)
			.named(&node(graph, *provider)?.name)
			.in_project(project),
		Diff::new()
			.set("consumer", node(graph, *consumer)?.name.clone())
			.set("variables", names.join(", ")),
	)
	.await;
	Ok(())
}

/// One variable of a stack set or removed, through the service that owns its variables.
async fn stack_env(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	stack: StackId,
	set: Option<(String, String)>,
	unset: Vec<String>,
) -> AppResult<()> {
	let body = stacks::service::UpdateInput {
		name: None,
		compose_yaml: None,
		env_set: set.into_iter().collect(),
		env_unset: unset,
		registry: crate::change::Change::Keep,
	};
	stacks::service::update(s, user, team, project, stack, body).await?;
	Ok(())
}

#[allow(
	clippy::too_many_lines,
	reason = "one flat match over the steps reads better than six helpers"
)]
async fn run_step(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	graph: &Graph,
	ends: (NodeKey, NodeKey),
	step: &Step,
) -> AppResult<()> {
	match step {
		Step::JoinNetwork { node: key, .. } => {
			let n = node(graph, *key)?;
			let server = n.server.ok_or(ServerError::NotFound)?;
			let net = networks::ensure_environment(&s.db, n.environment, server).await?;
			networks::service::attach(s, user, team, net.id, net_kind(*key), key.id, &[]).await?;
		}
		Step::LeaveNetwork { node: key, network } => {
			let n = node(graph, *key)?;
			let net = n
				.nets
				.iter()
				.find(|m| !m.auto && &m.label == network)
				.ok_or(ServerError::NotFound)?;
			networks::service::detach(s, user, team, NetworkId(net.id.0), net_kind(*key), key.id)
				.await?;
		}
		Step::SetVariable {
			node: key,
			key: name,
			from,
		} => {
			let (consumer, provider) = ends;
			debug_assert_eq!(consumer, *key);
			let provider = &node(graph, provider)?.name;
			let reference = if ends.1.kind == ResourceKind::Database {
				resolve::database_reference(provider, from.as_deref().unwrap_or("url"))
			} else {
				from.as_deref()
					.and_then(|var| provider_reference(ends.1.kind, provider, var))
			}
			.ok_or_else(|| {
				ServerError::Validation(format!(
					"{provider} can't be referenced: its name holds {{ or }}."
				))
			})?;
			if key.kind == ResourceKind::Stack {
				let set = Some((name.clone(), reference));
				return stack_env(s, user, team, project, StackId(key.id), set, Vec::new()).await;
			}
			env_vars::service::upsert(
				s,
				user,
				team,
				project,
				ApplicationId(key.id),
				name,
				&reference,
			)
			.await?;
		}
		Step::RemoveVariable {
			node: key,
			key: name,
		} => {
			if key.kind == ResourceKind::Stack {
				let unset = vec![name.clone()];
				return stack_env(s, user, team, project, StackId(key.id), None, unset).await;
			}
			let vars =
				env_vars::service::list(&s.db, user, team, project, ApplicationId(key.id)).await?;
			let id = vars
				.iter()
				.find(|v| &v.key == name)
				.map(|v| v.id)
				.ok_or(ServerError::EnvVarNotFound)?;
			env_vars::service::remove(&s.db, user, team, project, ApplicationId(key.id), id)
				.await?;
		}
		Step::AttachVolume {
			app,
			volume,
			path,
			read_only,
		} => {
			volumes::service::attach(
				&s.db,
				user,
				team,
				project,
				ApplicationId(app.id),
				VolumeId(volume.id),
				path,
				*read_only,
			)
			.await?;
		}
		Step::DetachVolume { app, volume } => {
			volumes::service::unlink(
				&s.db,
				user,
				team,
				project,
				ApplicationId(app.id),
				VolumeId(volume.id),
			)
			.await?;
		}
		Step::MoveDomain {
			domain, from, to, ..
		} => {
			domains::service::repoint(
				s,
				user,
				team,
				project,
				DomainId(domain.id),
				ApplicationId(from.id),
				ApplicationId(to.id),
			)
			.await?;
		}
		Step::LinkModel { app, model } => {
			links::service::link(
				s,
				user,
				team,
				project,
				ApplicationId(app.id),
				ModelId(model.id),
				false,
			)
			.await?;
		}
		Step::UnlinkModel { app, model } => {
			links::service::unlink(
				s,
				user,
				team,
				project,
				ApplicationId(app.id),
				ModelId(model.id),
			)
			.await?;
		}
		Step::Redeploy { node: key } => match key.kind {
			ResourceKind::Stack => {
				stacks::service::deploy(s, user, team, project, StackId(key.id)).await?;
			}
			_ => {
				deployments::service::deploy(s, user, team, project, ApplicationId(key.id)).await?;
			}
		},
	}
	Ok(())
}

/// A batch worked out against the project as it is now.
#[derive(Debug)]
pub struct Staging {
	/// The project before any of the batch.
	pub graph: Graph,
	pub batch: Batch,
	/// The first change that cannot run, by its place in `batch.changes`, and why.
	pub refused: Option<(usize, ServerError)>,
}

/// Works `changes` out against a fresh graph and the caller's permissions. Changes nothing.
///
/// # Errors
/// As [`build`].
pub async fn stage(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	changes: &[Change],
) -> AppResult<Staging> {
	let graph = build(s, user, team, project).await?;
	let batch = rules::batch(&graph, changes);
	let mut refused = None;
	for (at, item) in batch.items.iter().enumerate() {
		match allowed(s, user, team, &item.plan).await {
			Ok(()) => {}
			Err(e @ ServerError::Forbidden) => {
				refused = Some((at, e));
				break;
			}
			Err(e) => return Err(e),
		}
	}
	let refused = refused.or_else(|| {
		batch
			.refused
			.as_ref()
			.map(|r| (batch.items.len(), ServerError::Validation(r.0.clone())))
	});
	Ok(Staging {
		graph,
		batch,
		refused,
	})
}

/// How applying a batch went. Changes before `applied` are made, the one at `applied` is the
/// one that `failed`, and those after it did not run. A refused batch ran nothing.
#[derive(Debug)]
pub struct Outcome {
	pub staging: Staging,
	pub applied: usize,
	pub failed: Option<ServerError>,
	pub redeployed: Vec<String>,
	/// Redeploys that did not start, although their changes are made.
	pub redeploy_failed: Vec<(String, ServerError)>,
}

impl Outcome {
	/// The changes still to be made.
	#[must_use]
	pub fn remaining(&self) -> &[Change] {
		&self.staging.batch.changes[self.applied..]
	}
}

/// Re-validates the whole batch and every permission it needs, then runs it: the changes in
/// order, then one redeploy of each resource whose changes ran. A failing change stops the
/// ones after it; what is made stays, and is still redeployed.
///
/// # Errors
/// As [`build`]. A change that fails is part of the [`Outcome`].
pub async fn apply_batch(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	changes: &[Change],
) -> AppResult<Outcome> {
	let staging = stage(s, user, team, project, changes).await?;
	let mut applied = 0;
	let mut failed = None;
	let mut touched = Vec::new();
	if staging.refused.is_none() {
		'batch: for item in &staging.batch.items {
			for step in &item.plan.steps {
				if matches!(step, Step::Redeploy { .. }) {
					continue;
				}
				let ends = item.plan.ends();
				if let Err(e) = run_step(s, user, team, project, &staging.graph, ends, step).await {
					failed = Some(e);
					break 'batch;
				}
				touched.push(step.node());
			}
			applied += 1;
		}
	}
	let mut redeployed = Vec::new();
	let mut redeploy_failed = Vec::new();
	for key in staging.batch.redeploys() {
		if !touched.contains(&key) {
			continue;
		}
		let name = node(&staging.graph, key)?.name.clone();
		let step = Step::Redeploy { node: key };
		match run_step(s, user, team, project, &staging.graph, (key, key), &step).await {
			Ok(()) => redeployed.push(name),
			Err(e) => redeploy_failed.push((name, e)),
		}
	}
	Ok(Outcome {
		staging,
		applied,
		failed,
		redeployed,
		redeploy_failed,
	})
}

fn net_kind(key: NodeKey) -> networks::ResourceKind {
	match key.kind {
		ResourceKind::Application => networks::ResourceKind::Application,
		ResourceKind::Database => networks::ResourceKind::Database,
		ResourceKind::Model => networks::ResourceKind::Model,
		ResourceKind::Stack => networks::ResourceKind::Stack,
		// A volume joins no network: no plan asks.
		ResourceKind::Volume
		| ResourceKind::External
		| ResourceKind::Bucket
		| ResourceKind::Domain => {
			unreachable!("volumes, external resources, buckets and domains are on no network")
		}
	}
}
