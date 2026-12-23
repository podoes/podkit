//! The project graph: what the canvas draws. Nodes are a project's resources, groups are its
//! environments and the networks they sit on, edges are the links between resources.
//!
//! The graph is computed from the tables that already hold the truth (resources, network
//! memberships, model links, volume mounts, and the env vars an application was given), so the canvas can
//! never disagree with the pages of the resources themselves. The one thing stored for the
//! canvas itself is where the team placed nodes.
//!
//! - `rules`: which two nodes may be wired, what wiring them changes, and what a batch of
//!   staged changes adds up to (pure).
//! - `layout`: the deterministic layout in columns by role (pure).
//! - `positions`: the places the team chose, over the computed layout.
//! - `wire`: applies a plan through the existing services, and undoes it.

pub mod layout;
pub mod positions;
pub mod rules;
pub mod wire;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use super::Project;
use super::overview::{self, Pick, ResourceKind, ResourceStatus};
use crate::auth::permission::{Action, Resource, authorize};
use crate::environments::{self, Environment};
use crate::error::{AppResult, ServerError};
use crate::ids::{ApplicationId, EnvironmentId, NetworkId, ProjectId, ServerId, TeamId, UserId};
use crate::shared_env::resolve;
use crate::state::AppState;
use crate::volumes::{self, VolumeKind};
use crate::{env_vars, scope};

/// A resource of the graph: its kind and id. The wire format is `a-12`, `d-3`, `m-5`, `s-2`
/// (application, database, model, stack), `v-4` a volume; it is what `id="n-…"`, `data-targets` and the
/// signals carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct NodeKey {
	pub kind: ResourceKind,
	pub id: i64,
}

impl NodeKey {
	const KINDS: [ResourceKind; 5] = [
		ResourceKind::Application,
		ResourceKind::Database,
		ResourceKind::Model,
		ResourceKind::Stack,
		ResourceKind::Volume,
	];

	#[must_use]
	pub const fn new(kind: ResourceKind, id: i64) -> Self {
		Self { kind, id }
	}

	const fn prefix(kind: ResourceKind) -> char {
		match kind {
			ResourceKind::Application => 'a',
			ResourceKind::Database => 'd',
			ResourceKind::Model => 'm',
			ResourceKind::Stack => 's',
			ResourceKind::Volume => 'v',
		}
	}

	/// `a-12` back into a key; anything else is `None`.
	#[must_use]
	pub fn parse(text: &str) -> Option<Self> {
		let (prefix, id) = text.split_once('-')?;
		let kind = Self::KINDS
			.into_iter()
			.find(|k| prefix.len() == 1 && prefix.starts_with(Self::prefix(*k)))?;
		let id: i64 = id.parse().ok()?;
		(id > 0).then_some(Self { kind, id })
	}
}

impl TryFrom<String> for NodeKey {
	type Error = &'static str;

	fn try_from(text: String) -> Result<Self, Self::Error> {
		Self::parse(&text).ok_or("not a resource of the canvas")
	}
}

impl From<NodeKey> for String {
	fn from(key: NodeKey) -> Self {
		key.to_string()
	}
}

impl fmt::Display for NodeKey {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "{}-{}", Self::prefix(self.kind), self.id)
	}
}

/// How serious the worst scan finding of an image is. Fed by the image scan (S1); until a
/// resource has a scan, [`Node::scan`] is `None` and the canvas draws no badge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code, reason = "the image scan (S1) constructs the levels")]
pub enum Severity {
	Critical,
	High,
	Medium,
	Low,
}

impl Severity {
	#[must_use]
	pub const fn label(self) -> &'static str {
		match self {
			Self::Critical => "Critical",
			Self::High => "High",
			Self::Medium => "Medium",
			Self::Low => "Low",
		}
	}

	#[must_use]
	pub const fn slug(self) -> &'static str {
		match self {
			Self::Critical => "critical",
			Self::High => "high",
			Self::Medium => "medium",
			Self::Low => "low",
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scan {
	pub level: Severity,
	pub count: u32,
}

/// A network a resource is recorded on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetRef {
	pub id: NetworkId,
	/// What the frame and the lists call it: the Podman name of an environment's network, the
	/// name a person gave a user network.
	pub label: String,
	/// An environment's own network (`auto`), as opposed to one a person made (`user`).
	pub auto: bool,
}

#[derive(Debug, Clone)]
pub struct Node {
	pub key: NodeKey,
	pub name: String,
	/// The one fact under the name: the repository, the engine and version, `4 services`.
	pub detail: String,
	pub mark: Option<&'static str>,
	pub logo_url: Option<String>,
	pub status: ResourceStatus,
	pub environment: EnvironmentId,
	/// `None` for a file volume, which lives on no server.
	pub server: Option<ServerId>,
	/// The networks it is recorded on, an environment's first.
	pub nets: Vec<NetRef>,
	/// A database's connection variable (`DATABASE_URL`, `REDIS_URL`).
	pub var: Option<String>,
	/// The names of the env vars an application has (never the values).
	pub env_keys: Vec<String>,
	pub scan: Option<Scan>,
	/// Set on a volume.
	pub volume: Option<VolumeData>,
	/// Why an application cannot mount a data volume, in the words of the volumes service.
	pub data_refusal: Option<String>,
}

/// What the rules need to know of a volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeData {
	pub kind: VolumeKind,
	/// Where it was mounted last: the path the next mount starts from.
	pub last_path: Option<String>,
}

impl Node {
	/// Where containers reach it inside the server, when it has a fixed address: a database by
	/// its container's name, a model through the gateway.
	#[must_use]
	pub fn private_address(&self) -> Option<String> {
		match self.key.kind {
			ResourceKind::Database => {
				let port = match self.var.as_deref() {
					Some("MYSQL_URL") => 3306,
					Some("MONGODB_URL") => 27017,
					Some("REDIS_URL") => 6379,
					_ => 5432,
				};
				Some(format!("podkit-db-{}:{port}", self.key.id))
			}
			ResourceKind::Model => Some(
				crate::links::gateway_url()
					.trim_start_matches("http://")
					.to_owned(),
			),
			ResourceKind::Application | ResourceKind::Stack | ResourceKind::Volume => None,
		}
	}

	/// The network the canvas draws the node in: the first one a person made, else its
	/// environment's, else none.
	#[must_use]
	pub fn frame_net(&self) -> Option<&NetRef> {
		self.nets
			.iter()
			.find(|n| !n.auto)
			.or_else(|| self.nets.first())
	}

	#[must_use]
	pub fn is_consumer(&self) -> bool {
		matches!(
			self.key.kind,
			ResourceKind::Application | ResourceKind::Stack
		)
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EdgeKind {
	/// An application got a database's connection variable.
	#[serde(rename = "env")]
	Variable,
	/// An application reaches a model through the podkit gateway.
	Gateway,
	/// Two resources share a network a person made, drawn when they sit in different frames.
	Network,
	/// An application mounts a volume.
	Mount,
}

impl EdgeKind {
	#[must_use]
	pub const fn slug(self) -> &'static str {
		match self {
			Self::Variable => "env",
			Self::Gateway => "gateway",
			Self::Network => "network",
			Self::Mount => "mount",
		}
	}

	#[must_use]
	pub fn from_slug(slug: &str) -> Option<Self> {
		[Self::Variable, Self::Gateway, Self::Network, Self::Mount]
			.into_iter()
			.find(|k| k.slug() == slug)
	}
}

/// A link, always consumer to provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edge {
	pub from: NodeKey,
	pub to: NodeKey,
	pub kind: EdgeKind,
	/// The variable name, `gateway`, the network's name, or the mount path.
	pub label: String,
	/// A mount that only reads.
	pub read_only: bool,
	/// Set on a network edge: the network it is about.
	pub network: Option<NetworkId>,
}

impl Edge {
	/// A stable id for the DOM: `e-a-1-d-2-env`.
	#[must_use]
	pub fn dom_id(&self) -> String {
		format!("e-{}-{}-{}", self.from, self.to, self.kind.slug())
	}
}

/// A hostname that leads to an application. Drawn beside it; it is not a resource, so it
/// takes no part in wiring.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DomainNode {
	pub id: i64,
	pub app: NodeKey,
	pub host: String,
	/// The path it serves; empty is the whole host.
	pub path: String,
	/// How its certificate comes: `HTTP-01`, `DNS-01`, a wildcard, or a tunnel.
	pub detail: &'static str,
}

impl DomainNode {
	/// Its id on the canvas, beside the nodes' `a-1`.
	#[must_use]
	pub fn dom_id(&self) -> String {
		format!("w-{}", self.id)
	}
}

#[derive(Debug, Clone)]
pub struct Graph {
	pub project: Project,
	pub environments: Vec<Environment>,
	pub nodes: Vec<Node>,
	/// Sorted by (from, to, kind, label), so the output is the same for the same data.
	pub edges: Vec<Edge>,
	/// By hostname and path.
	pub domains: Vec<DomainNode>,
	/// Where the team placed nodes, relative to their environment's frame.
	pub placed: HashMap<NodeKey, (i32, i32)>,
}

impl Graph {
	#[must_use]
	pub fn node(&self, key: NodeKey) -> Option<&Node> {
		self.nodes.iter().find(|n| n.key == key)
	}

	#[must_use]
	pub fn environment(&self, id: EnvironmentId) -> Option<&Environment> {
		self.environments.iter().find(|e| e.id == id)
	}

	/// What one environment holds, for a canvas that shows one at a time.
	#[must_use]
	pub fn only(mut self, env: EnvironmentId) -> Self {
		self.environments.retain(|e| e.id == env);
		self.nodes.retain(|n| n.environment == env);
		let here: Vec<NodeKey> = self.nodes.iter().map(|n| n.key).collect();
		self.edges
			.retain(|e| here.contains(&e.from) && here.contains(&e.to));
		self.domains.retain(|d| here.contains(&d.app));
		self
	}

	/// The edges with `key` at either end.
	pub fn edges_of(&self, key: NodeKey) -> impl Iterator<Item = &Edge> {
		self.edges
			.iter()
			.filter(move |e| e.from == key || e.to == key)
	}
}

/// The connection variable a database of `engine` offers an application.
#[must_use]
pub fn engine_var(engine: &str) -> &'static str {
	match engine {
		"mysql" => "MYSQL_URL",
		"mongodb" => "MONGODB_URL",
		"redis" => "REDIS_URL",
		_ => "DATABASE_URL",
	}
}

struct Home {
	key: NodeKey,
	server: ServerId,
	engine: Option<String>,
}

/// Where each resource of the project runs, and a database's engine.
async fn homes(s: &AppState, project: ProjectId) -> Result<Vec<Home>, sqlx::Error> {
	let rows: Vec<(String, i64, i64, Option<String>)> = sqlx::query_as(
		"SELECT 'application', id, server_id, NULL::text FROM applications WHERE project_id = $1
		UNION ALL SELECT 'database', id, server_id, engine::text FROM databases WHERE project_id = $1
		UNION ALL SELECT 'model', id, server_id, NULL::text FROM models WHERE project_id = $1
		UNION ALL SELECT 'stack', id, server_id, NULL::text FROM stacks WHERE project_id = $1",
	)
	.bind(project)
	.fetch_all(&s.db)
	.await?;
	Ok(rows
		.into_iter()
		.filter_map(|(kind, id, server, engine)| {
			let kind = ResourceKind::from_slug(&kind)?;
			Some(Home {
				key: NodeKey::new(kind, id),
				server: ServerId(server),
				engine,
			})
		})
		.collect())
}

/// The networks the project's resources are recorded on.
async fn memberships(
	s: &AppState,
	team: TeamId,
	project: ProjectId,
) -> Result<Vec<(NodeKey, NetRef)>, sqlx::Error> {
	let rows: Vec<(String, i64, NetworkId, String, String)> = sqlx::query_as(
		"SELECT rn.resource_kind, rn.resource_id, n.id, n.kind, n.name
		FROM resource_networks rn JOIN networks n ON n.id = rn.network_id
		WHERE n.team_id = $1 AND (
			(rn.resource_kind = 'application' AND rn.resource_id IN
				(SELECT id FROM applications WHERE project_id = $2))
			OR (rn.resource_kind = 'database' AND rn.resource_id IN
				(SELECT id FROM databases WHERE project_id = $2))
			OR (rn.resource_kind = 'model' AND rn.resource_id IN
				(SELECT id FROM models WHERE project_id = $2))
			OR (rn.resource_kind = 'stack' AND rn.resource_id IN
				(SELECT id FROM stacks WHERE project_id = $2)))
		ORDER BY (n.kind <> 'environment'), n.name, n.id",
	)
	.bind(team)
	.bind(project)
	.fetch_all(&s.db)
	.await?;
	Ok(rows
		.into_iter()
		.filter_map(|(kind, id, net, net_kind, name)| {
			let kind = ResourceKind::from_slug(&kind)?;
			let auto = net_kind == crate::networks::KIND_ENVIRONMENT;
			Some((
				NodeKey::new(kind, id),
				NetRef {
					id: net,
					label: name,
					auto,
				},
			))
		})
		.collect())
}

/// Application to model links among the project's applications.
async fn model_links(s: &AppState, project: ProjectId) -> Result<Vec<(i64, i64)>, sqlx::Error> {
	sqlx::query_as(
		"SELECT am.application_id, am.model_id FROM application_models am
		JOIN applications a ON a.id = am.application_id
		WHERE a.project_id = $1 ORDER BY am.application_id, am.model_id",
	)
	.bind(project)
	.fetch_all(&s.db)
	.await
}

/// The domains of the project's applications, by hostname and path.
async fn domains(s: &AppState, project: ProjectId) -> Result<Vec<DomainNode>, sqlx::Error> {
	let rows: Vec<(i64, i64, String, String, bool, bool, bool)> = sqlx::query_as(
		"SELECT d.id, d.application_id, d.hostname::TEXT, d.path_prefix::TEXT, d.via_tunnel,
			d.wildcard IS NOT NULL, d.dns_provider_id IS NOT NULL
		FROM custom_domains d JOIN applications a ON a.id = d.application_id
		WHERE a.project_id = $1 ORDER BY d.hostname, d.path_prefix",
	)
	.bind(project)
	.fetch_all(&s.db)
	.await?;
	Ok(rows
		.into_iter()
		.map(|(id, app, host, path, tunnel, wildcard, dns)| DomainNode {
			id,
			app: NodeKey::new(ResourceKind::Application, app),
			host,
			path,
			detail: if tunnel {
				"Tunnel"
			} else if wildcard {
				"Wildcard certificate"
			} else if dns {
				"DNS-01"
			} else {
				"HTTP-01"
			},
		})
		.collect())
}

fn node_of(card: overview::ResourceCard, environment: EnvironmentId, home: &Home) -> Node {
	Node {
		key: NodeKey::new(card.kind, card.id),
		name: card.name,
		detail: card.detail,
		mark: card.mark,
		logo_url: card.logo_url,
		status: card.status,
		environment,
		server: Some(home.server),
		nets: Vec::new(),
		var: home
			.engine
			.as_deref()
			.map(|e| engine_var(e).to_owned())
			.filter(|_| card.kind == ResourceKind::Database),
		env_keys: Vec::new(),
		scan: None,
		volume: None,
		data_refusal: None,
	}
}

/// An application got a database's variable when one of its env vars refers to it, or holds a
/// URL that points at its host. The values are read here and never leave this function; the
/// names are kept on the nodes. For a caller who may read env vars.
async fn variable_edges(s: &AppState, nodes: &mut [Node], edges: &mut Vec<Edge>) -> AppResult<()> {
	let dbs: Vec<(NodeKey, EnvironmentId, String)> = nodes
		.iter()
		.filter(|n| n.key.kind == ResourceKind::Database)
		.map(|n| (n.key, n.environment, n.name.clone()))
		.collect();
	for node in nodes
		.iter_mut()
		.filter(|n| n.key.kind == ResourceKind::Application)
	{
		let vars = env_vars::list(&s.db, ApplicationId(node.key.id)).await?;
		for var in vars {
			node.env_keys.push(var.key.clone());
			let Ok(value) = s.secrets.decrypt(&var.value) else {
				continue;
			};
			let refs = resolve::refs(&value);
			for (db, db_env, name) in &dbs {
				let referred = refs
					.iter()
					.any(|r| r.scope == resolve::RefScope::Db && r.name == name);
				if *db_env == node.environment
					&& (referred || value.contains(&db_host_marker(db.id)))
				{
					edges.push(Edge {
						from: node.key,
						to: *db,
						kind: EdgeKind::Variable,
						label: var.key.clone(),
						read_only: false,
						network: None,
					});
				}
			}
		}
		node.env_keys.sort();
	}
	Ok(())
}

fn size_text(bytes: i32) -> String {
	if bytes < 1024 {
		format!("{bytes} B")
	} else {
		format!("{} KB", bytes.saturating_add(512) / 1024)
	}
}

/// The volumes of the project as nodes, with a mount edge per application that mounts one.
async fn volume_nodes(
	s: &AppState,
	project: ProjectId,
	nodes: &mut Vec<Node>,
	edges: &mut Vec<Edge>,
) -> AppResult<()> {
	let rows = volumes::list_for_environment(&s.db, project, None).await?;
	if rows.is_empty() {
		return Ok(());
	}
	let ids: Vec<i64> = rows.iter().map(|v| v.id.0).collect();
	// Oldest first, so the last one seen is the last used path.
	let mounts: Vec<(i64, i64, String, bool)> = sqlx::query_as(
		"SELECT volume_id, application_id, mount_path::TEXT, read_only FROM volume_mounts
		WHERE volume_id = ANY($1) ORDER BY created_at, application_id",
	)
	.bind(&ids)
	.fetch_all(&s.db)
	.await?;
	// Only a data volume asks anything of the application that mounts it.
	if rows.iter().any(|v| v.kind == VolumeKind::Data) {
		for node in nodes
			.iter_mut()
			.filter(|n| n.key.kind == ResourceKind::Application)
		{
			match volumes::service::data_allowed(&s.db, ApplicationId(node.key.id)).await {
				Ok(()) => {}
				Err(ServerError::Validation(why)) => node.data_refusal = Some(why),
				Err(e) => return Err(e),
			}
		}
	}
	for v in rows {
		let key = NodeKey::new(ResourceKind::Volume, v.id.0);
		let mut apps = 0;
		let mut last_path = None;
		for (_, app, path, read_only) in mounts.iter().filter(|m| m.0 == v.id.0) {
			apps += 1;
			last_path = Some(path.clone());
			let from = NodeKey::new(ResourceKind::Application, *app);
			if nodes.iter().any(|n| n.key == from) {
				edges.push(Edge {
					from,
					to: key,
					kind: EdgeKind::Mount,
					label: path.clone(),
					read_only: *read_only,
					network: None,
				});
			}
		}
		let detail = match v.kind {
			VolumeKind::File => format!("File \u{b7} {}", size_text(v.content_size)),
			VolumeKind::Data => format!(
				"Volume \u{b7} {apps} {}",
				if apps == 1 { "app" } else { "apps" }
			),
		};
		nodes.push(Node {
			key,
			name: v.label,
			detail,
			mark: None,
			logo_url: None,
			status: ResourceStatus::Volume,
			environment: v.environment_id,
			server: v.server_id,
			nets: Vec::new(),
			var: None,
			env_keys: Vec::new(),
			scan: None,
			volume: Some(VolumeData {
				kind: v.kind,
				last_path,
			}),
			data_refusal: None,
		});
	}
	Ok(())
}

/// The host a database answers to on its environment's network, as it appears in a
/// connection URL after the credentials.
#[must_use]
pub fn db_host_marker(id: i64) -> String {
	format!("@podkit-db-{id}:")
}

/// Builds the graph of a project; needs `read project`. A project of another team is
/// `ProjectNotFound`. A kind of resource the caller may not read is left out, like in the
/// environment view; so are the variable links of a caller who may not read env vars.
///
/// # Errors
/// `Forbidden`, `ProjectNotFound`, or the database failing.
pub async fn build(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
) -> AppResult<Graph> {
	authorize(&s.db, user, team, Action::Read, Resource::Project).await?;
	let project = scope::project(&s.db, team, project).await?;
	let environments = environments::list_by_project(&s.db, project.id).await?;
	let homes = homes(s, project.id).await?;

	let mut nodes = Vec::new();
	for env in &environments {
		let view =
			overview::environment_view(&s.db, user, team, project.id, Pick::Id(env.id)).await?;
		for card in view.resources {
			let key = NodeKey::new(card.kind, card.id);
			if let Some(home) = homes.iter().find(|h| h.key == key) {
				nodes.push(node_of(card, env.id, home));
			}
		}
	}

	for (key, net) in memberships(s, team, project.id).await? {
		if let Some(node) = nodes.iter_mut().find(|n| n.key == key) {
			node.nets.push(net);
		}
	}

	let mut edges = Vec::new();

	if authorize(&s.db, user, team, Action::Read, Resource::EnvVar)
		.await
		.is_ok()
	{
		variable_edges(s, &mut nodes, &mut edges).await?;
	}

	for (app, model) in model_links(s, project.id).await? {
		let from = NodeKey::new(ResourceKind::Application, app);
		let to = NodeKey::new(ResourceKind::Model, model);
		if nodes.iter().any(|n| n.key == from) && nodes.iter().any(|n| n.key == to) {
			edges.push(Edge {
				from,
				to,
				kind: EdgeKind::Gateway,
				label: "gateway".to_owned(),
				read_only: false,
				network: None,
			});
		}
	}

	if authorize(&s.db, user, team, Action::Read, Resource::Volume)
		.await
		.is_ok()
	{
		volume_nodes(s, project.id, &mut nodes, &mut edges).await?;
	}

	edges.extend(network_edges(&nodes));
	edges.sort_by(|a, b| (a.from, a.to, a.kind, &a.label).cmp(&(b.from, b.to, b.kind, &b.label)));
	edges.dedup();

	let mut shown = Vec::new();
	if authorize(&s.db, user, team, Action::Read, Resource::Domain)
		.await
		.is_ok()
	{
		shown = domains(s, project.id).await?;
		shown.retain(|d| nodes.iter().any(|n| n.key == d.app));
	}

	Ok(Graph {
		placed: positions::load(s, project.id, &nodes).await?,
		domains: shown,
		project,
		environments,
		nodes,
		edges,
	})
}

/// A person-made network joins resources that the canvas draws in different frames (one of
/// them is drawn in another such network): a dashed edge from the first member to each of
/// those. Resources in one frame need no edge, the frame is the tie.
pub(crate) fn network_edges(nodes: &[Node]) -> Vec<Edge> {
	let mut by_net: HashMap<NetworkId, (&NetRef, Vec<&Node>)> = HashMap::new();
	for node in nodes {
		for net in node.nets.iter().filter(|n| !n.auto) {
			by_net
				.entry(net.id)
				.or_insert((net, Vec::new()))
				.1
				.push(node);
		}
	}
	let mut out = Vec::new();
	for (net, mut members) in by_net.into_values() {
		members.sort_by_key(|n| n.key);
		let Some((first, rest)) = members.split_first() else {
			continue;
		};
		for other in rest {
			if first.frame_net() != other.frame_net() {
				out.push(Edge {
					from: first.key,
					to: other.key,
					kind: EdgeKind::Network,
					label: net.label.clone(),
					read_only: false,
					network: Some(net.id),
				});
			}
		}
	}
	out
}
