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
use time::OffsetDateTime;

use super::Project;
use super::overview::{self, CertState, Pick, ResourceKind, ResourceStatus};
use crate::auth::permission::{Action, Resource, authorize};
use crate::environments::{self, Environment};
use crate::error::{AppResult, ServerError};
use crate::external_resources::{self, Preset};
use crate::ids::StackId;
use crate::ids::{ApplicationId, EnvironmentId, NetworkId, ProjectId, ServerId, TeamId, UserId};
use crate::shared_env::resolve;
use crate::stacks;
use crate::state::AppState;
use crate::uptime;
use crate::volumes::{self, VolumeKind};
use crate::{env_vars, scope};

/// A resource of the graph: its kind and id. The wire format is `a-12`, `d-3`, `m-5`, `s-2`
/// (application, database, model, stack), `v-4` a volume, `x-3` an external resource, `b-6` a
/// storage bucket, `w-7` a domain (the id of its oldest route in one environment); it is what `id="n-…"`, `data-targets` and the
/// signals carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct NodeKey {
	pub kind: ResourceKind,
	pub id: i64,
}

impl NodeKey {
	const KINDS: [ResourceKind; 8] = [
		ResourceKind::Application,
		ResourceKind::Database,
		ResourceKind::Model,
		ResourceKind::Stack,
		ResourceKind::Volume,
		ResourceKind::External,
		ResourceKind::Bucket,
		ResourceKind::Domain,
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
			ResourceKind::External => 'x',
			ResourceKind::Bucket => 'b',
			ResourceKind::Domain => 'w',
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

#[allow(
	clippy::struct_excessive_bools,
	reason = "independent facts about one node"
)]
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
	/// A database with connection pooling on: a wire may pick its pooled URL.
	pub pooled: bool,
	/// The names of the env vars an application has (never the values).
	pub env_keys: Vec<String>,
	pub scan: Option<Scan>,
	/// Set on an external resource and a storage bucket.
	pub external: Option<ExternalData>,
	/// What an application or stack reads from external resources: the resource and the
	/// name of the node's own variable, in order.
	pub wired: Vec<(NodeKey, String)>,
	/// Set on a volume.
	pub volume: Option<VolumeData>,
	/// Why an application cannot mount a data volume, in the words of the volumes service.
	pub data_refusal: Option<String>,
	/// Set on a domain.
	pub domain: Option<DomainData>,
	/// An application answered by another server's proxy.
	pub edge_served: bool,
	/// An application with access rules on the caller's address, which a tunnel cannot keep.
	pub address_rules: bool,
	/// A secret the running deployment read from a provider is no longer the same.
	pub secret_changed: bool,
}

/// What the rules and the pages need to know of a domain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DomainData {
	/// The application of the route the node's id names: the domain's page is under it.
	pub app: NodeKey,
	/// Served through the server's Cloudflare Tunnel.
	pub tunnel: bool,
}

/// What the rules and the pages need to know of a resource that provides variables: an external
/// resource or a storage bucket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalData {
	/// The names of its variables, in order.
	pub keys: Vec<String>,
}

/// One link per external resource `node` reads, named after the first variable and how many
/// more there are.
pub(super) fn external_edges(node: &Node) -> impl Iterator<Item = Edge> + '_ {
	node.wired.chunk_by(|a, b| a.0 == b.0).map(|group| Edge {
		from: node.key,
		to: group[0].0,
		kind: EdgeKind::Variable,
		label: match group.len() {
			1 => group[0].1.clone(),
			n => format!("{} +{}", group[0].1, n - 1),
		},
		read_only: false,
		network: None,
	})
}

/// What the rules need to know of a volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeData {
	pub kind: VolumeKind,
	/// The volume source a data volume is a folder of.
	pub source: Option<String>,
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
			ResourceKind::Application
			| ResourceKind::Stack
			| ResourceKind::Volume
			| ResourceKind::External
			| ResourceKind::Bucket
			| ResourceKind::Domain => None,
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
	/// A domain leads to an application.
	Route,
}

impl EdgeKind {
	#[must_use]
	pub const fn slug(self) -> &'static str {
		match self {
			Self::Variable => "env",
			Self::Gateway => "gateway",
			Self::Network => "network",
			Self::Mount => "mount",
			Self::Route => "route",
		}
	}

	#[must_use]
	pub fn from_slug(slug: &str) -> Option<Self> {
		[
			Self::Variable,
			Self::Gateway,
			Self::Network,
			Self::Mount,
			Self::Route,
		]
		.into_iter()
		.find(|k| k.slug() == slug)
	}
}

/// A link, always consumer to provider; a route runs the way the traffic does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edge {
	pub from: NodeKey,
	pub to: NodeKey,
	pub kind: EdgeKind,
	/// The variable name, `gateway`, the network's name, the mount path, or the path a route
	/// serves (empty for the whole host).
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
		let id = format!("e-{}-{}-{}", self.from, self.to, self.kind.slug());
		// One domain may lead to one application under several paths.
		if self.kind == EdgeKind::Route && !self.label.is_empty() {
			return id + &self.label.replace('/', "-");
		}
		id
	}
}

#[derive(Debug, Clone)]
pub struct Graph {
	pub project: Project,
	pub environments: Vec<Environment>,
	pub nodes: Vec<Node>,
	/// Sorted by (from, to, kind, label), so the output is the same for the same data.
	pub edges: Vec<Edge>,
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
		pooled: false,
		env_keys: Vec::new(),
		scan: None,
		external: None,
		wired: Vec::new(),
		volume: None,
		data_refusal: None,
		domain: None,
		edge_served: false,
		address_rules: false,
		secret_changed: false,
	}
}

/// An application got a database's variable when one of its env vars refers to it, or holds a
/// URL that points at its host; an application or stack got an external resource's when one
/// of its variables refers to it. The values are read here and never leave this function; the
/// names are kept on the nodes. For a caller who may read env vars.
async fn variable_edges(s: &AppState, nodes: &mut [Node], edges: &mut Vec<Edge>) -> AppResult<()> {
	let providers = |kind: ResourceKind| -> Vec<(NodeKey, EnvironmentId, String)> {
		nodes
			.iter()
			.filter(|n| n.key.kind == kind)
			.map(|n| (n.key, n.environment, n.name.clone()))
			.collect()
	};
	let dbs = providers(ResourceKind::Database);
	let externals = providers(ResourceKind::External);
	let buckets = providers(ResourceKind::Bucket);
	let provider_of = |r: &resolve::Reference<'_>, environment: EnvironmentId| {
		let of = match r.scope {
			resolve::RefScope::Ext => &externals,
			resolve::RefScope::Bucket => &buckets,
			_ => return None,
		};
		of.iter()
			.find(|(_, e, n)| *e == environment && n == r.name)
			.map(|(key, ..)| *key)
	};
	let database_ids: Vec<i64> = dbs.iter().map(|(key, ..)| key.id).collect();
	let pooled = crate::databases::pooler::pooled(&s.db, &database_ids).await?;
	for node in nodes.iter_mut() {
		node.pooled = node.key.kind == ResourceKind::Database && pooled.contains(&node.key.id);
	}
	for node in nodes.iter_mut().filter(|n| n.is_consumer()) {
		let vars: Vec<(String, String)> = if node.key.kind == ResourceKind::Application {
			env_vars::list(&s.db, ApplicationId(node.key.id))
				.await?
				.into_iter()
				.map(|v| {
					// One that does not open keeps its name taken.
					let value = s.secrets.decrypt(&v.value).unwrap_or_default();
					(v.key, value)
				})
				.collect()
		} else {
			match stacks::find_by_id(&s.db, StackId(node.key.id)).await? {
				Some(stack) => stacks::decrypt_env(&s.secrets, &stack)
					.unwrap_or_default()
					.into_iter()
					.collect(),
				None => Vec::new(),
			}
		};
		for (key, value) in vars {
			node.env_keys.push(key.clone());
			let refs = resolve::refs(&value);
			for r in &refs {
				if let Some(to) = provider_of(r, node.environment) {
					node.wired.push((to, key.clone()));
				}
			}
			if node.key.kind != ResourceKind::Application {
				continue;
			}
			for (db, db_env, name) in &dbs {
				let referred = refs
					.iter()
					.any(|r| r.scope == resolve::RefScope::Db && r.name == name);
				if *db_env == node.environment
					&& (referred
						|| value.contains(&db_host_marker(db.id))
						|| value.contains(&crate::databases::pooler::host_marker(db.id)))
				{
					edges.push(Edge {
						from: node.key,
						to: *db,
						kind: EdgeKind::Variable,
						label: key.clone(),
						read_only: false,
						network: None,
					});
				}
			}
		}
		node.env_keys.sort();
		node.wired.sort();
		node.wired.dedup();
		edges.extend(external_edges(node));
	}
	Ok(())
}

/// The external resources of the project as nodes.
async fn external_nodes(s: &AppState, project: ProjectId, nodes: &mut Vec<Node>) -> AppResult<()> {
	for x in external_resources::list(&s.db, project, None).await? {
		let preset = x.resource.preset;
		let mut detail = format!("External \u{b7} {}", preset.slug());
		if !x.resource.detail.is_empty() {
			detail.push_str(" \u{b7} ");
			detail.push_str(&x.resource.detail);
		}
		nodes.push(Node {
			key: NodeKey::new(ResourceKind::External, x.resource.id.0),
			name: x.resource.name,
			detail,
			mark: (preset != Preset::Custom).then(|| preset.slug()),
			logo_url: None,
			status: ResourceStatus::External,
			environment: x.resource.environment_id,
			server: None,
			nets: Vec::new(),
			var: None,
			pooled: false,
			env_keys: Vec::new(),
			scan: None,
			external: Some(ExternalData {
				keys: x.vars.into_iter().map(|v| v.key).collect(),
			}),
			wired: Vec::new(),
			volume: None,
			data_refusal: None,
			domain: None,
			edge_served: false,
			address_rules: false,
			secret_changed: false,
		});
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

/// The storage buckets of the project as nodes, and the domain a public one is reached at.
async fn bucket_nodes(
	s: &AppState,
	project: ProjectId,
	nodes: &mut Vec<Node>,
	edges: &mut Vec<Edge>,
) -> AppResult<()> {
	for bucket in crate::buckets::list(&s.db, project, None).await? {
		let key = NodeKey::new(ResourceKind::Bucket, bucket.id.0);
		let node = Node {
			key,
			name: bucket.name.clone(),
			detail: bucket.space(),
			mark: None,
			logo_url: None,
			status: ResourceStatus::Bucket(bucket.status),
			environment: bucket.environment_id,
			server: Some(bucket.server_id),
			nets: Vec::new(),
			var: None,
			pooled: false,
			env_keys: Vec::new(),
			scan: None,
			external: Some(ExternalData {
				keys: crate::buckets::FIELDS.map(str::to_owned).to_vec(),
			}),
			wired: Vec::new(),
			volume: None,
			data_refusal: None,
			domain: None,
			edge_served: false,
			address_rules: false,
			secret_changed: false,
		};
		if let Some(host) = &bucket.domain {
			// Its own id space is free: a domain's and a bucket's ids never collide.
			let domain = NodeKey::new(ResourceKind::Domain, bucket.id.0);
			nodes.push(Node {
				key: domain,
				name: host.clone(),
				detail: match bucket.public {
					crate::buckets::Public::Read => format!("Read {}", bucket.public_prefix),
					_ => "S3 API".to_owned(),
				},
				status: ResourceStatus::Domain(CertState::Unchecked),
				external: None,
				domain: Some(DomainData {
					app: key,
					tunnel: false,
				}),
				..node.clone()
			});
			edges.push(Edge {
				from: domain,
				to: key,
				kind: EdgeKind::Route,
				label: String::new(),
				read_only: false,
				network: None,
			});
		}
		nodes.push(node);
	}
	Ok(())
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
			VolumeKind::Tmpfs => format!("tmpfs \u{b7} {} MB", v.size_mb.unwrap_or_default()),
			VolumeKind::Data => format!(
				"{} \u{b7} {apps} {}",
				v.source.as_deref().unwrap_or("Volume"),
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
			pooled: false,
			env_keys: Vec::new(),
			scan: None,
			external: None,
			wired: Vec::new(),
			volume: Some(VolumeData {
				kind: v.kind,
				source: v.source,
				last_path,
			}),
			data_refusal: None,
			domain: None,
			edge_served: false,
			address_rules: false,
			secret_changed: false,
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

#[derive(sqlx::FromRow)]
struct DomainRow {
	id: i64,
	app: i64,
	environment: EnvironmentId,
	server: ServerId,
	host: String,
	path: String,
	via_tunnel: bool,
	provider: Option<String>,
}

/// Notes on each application what keeps a domain from being pointed at it.
async fn mark_applications(
	s: &AppState,
	project: ProjectId,
	tunnels: bool,
	nodes: &mut [Node],
) -> AppResult<()> {
	let behind_edge: Vec<i64> = sqlx::query_scalar(
		"SELECT id FROM applications
		WHERE project_id = $1 AND edge_server_id IS NOT NULL AND edge_server_id <> server_id",
	)
	.bind(project)
	.fetch_all(&s.db)
	.await?;
	for node in nodes
		.iter_mut()
		.filter(|n| n.key.kind == ResourceKind::Application)
	{
		node.edge_served = behind_edge.contains(&node.key.id);
		if tunnels {
			node.address_rules = crate::access_rules::rules(&s.db, ApplicationId(node.key.id))
				.await?
				.is_some_and(|r| r.keyed_on_address());
		}
	}
	Ok(())
}

/// How the certificate of a route that is served stands.
fn cert_state(
	route: &DomainRow,
	acme: bool,
	checks: &[uptime::Check],
	now: OffsetDateTime,
) -> CertState {
	if route.via_tunnel {
		return CertState::Cloudflare;
	}
	if !acme {
		return CertState::HttpOnly;
	}
	match uptime::certificate_end(checks, &route.host) {
		Some(end) if end <= now => CertState::Expired,
		Some(_) => CertState::Valid,
		None => CertState::Unchecked,
	}
}

/// How the certificate is proven, and by which DNS provider.
fn challenge(route: &DomainRow) -> String {
	let how = if route.via_tunnel {
		"Cloudflare Tunnel"
	} else if route.host.starts_with("*.") {
		"DNS-01 \u{b7} wildcard"
	} else if route.provider.is_some() {
		"DNS-01"
	} else {
		"HTTP-01"
	};
	match &route.provider {
		Some(provider) => format!("{how} \u{b7} {provider}"),
		None => how.to_owned(),
	}
}

/// The custom domains of the project as nodes, one per hostname and environment, with a route
/// edge per row. The hostnames previews make are left out.
async fn domain_nodes(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	nodes: &mut Vec<Node>,
	edges: &mut Vec<Edge>,
) -> AppResult<()> {
	// Oldest first within a node, so its first row names it for as long as that row lives.
	let rows: Vec<DomainRow> = sqlx::query_as(
		"SELECT d.id, d.application_id AS app, a.environment_id AS environment,
			a.server_id AS server, d.hostname::TEXT AS host, d.path_prefix::TEXT AS path,
			d.via_tunnel, p.name::TEXT AS provider
		FROM custom_domains d
		JOIN applications a ON a.id = d.application_id
		LEFT JOIN dns_providers p ON p.id = d.dns_provider_id
		WHERE a.project_id = $1 AND d.wildcard IS NULL
		ORDER BY d.hostname, a.environment_id, d.id",
	)
	.bind(project)
	.fetch_all(&s.db)
	.await?;
	if rows.is_empty() {
		return Ok(());
	}
	mark_applications(s, project, rows.iter().any(|r| r.via_tunnel), nodes).await?;
	// The expiry an uptime check saw is the only certificate podkit reads.
	let checks = uptime::service::checks(&s.db, user, team)
		.await
		.unwrap_or_default();
	let now = OffsetDateTime::now_utc();
	let acme = s.config.acme_email.is_some();

	let mut at = 0;
	while at < rows.len() {
		let first = &rows[at];
		let group: Vec<&DomainRow> = rows[at..]
			.iter()
			.take_while(|r| r.host == first.host && r.environment == first.environment)
			.collect();
		at += group.len();
		let ran = |app: i64| {
			nodes.iter().any(|n| {
				n.key == NodeKey::new(ResourceKind::Application, app)
					&& !matches!(n.status, ResourceStatus::NotDeployed)
			})
		};
		// Only routes to an application the caller sees.
		let group: Vec<&DomainRow> = group
			.into_iter()
			.filter(|r| {
				let app = NodeKey::new(ResourceKind::Application, r.app);
				nodes.iter().any(|n| n.key == app)
			})
			.collect();
		let Some(first) = group.first() else {
			continue;
		};
		let cert = if group.iter().any(|r| ran(r.app)) {
			cert_state(first, acme, &checks, now)
		} else {
			CertState::Pending
		};
		let key = NodeKey::new(ResourceKind::Domain, first.id);
		for row in &group {
			edges.push(Edge {
				from: key,
				to: NodeKey::new(ResourceKind::Application, row.app),
				kind: EdgeKind::Route,
				label: row.path.clone(),
				read_only: false,
				network: None,
			});
		}
		nodes.push(Node {
			key,
			name: first.host.clone(),
			detail: challenge(first),
			mark: None,
			logo_url: None,
			status: ResourceStatus::Domain(cert),
			environment: first.environment,
			server: Some(first.server),
			nets: Vec::new(),
			var: None,
			pooled: false,
			env_keys: Vec::new(),
			scan: None,
			external: None,
			wired: Vec::new(),
			volume: None,
			data_refusal: None,
			domain: Some(DomainData {
				app: NodeKey::new(ResourceKind::Application, first.app),
				tunnel: first.via_tunnel,
			}),
			edge_served: false,
			address_rules: false,
			secret_changed: false,
		});
	}
	Ok(())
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

	// Before the variables are read: a reference is a link to one of these nodes.
	if authorize(&s.db, user, team, Action::Read, Resource::ExternalResource)
		.await
		.is_ok()
	{
		external_nodes(s, project.id, &mut nodes).await?;
	}
	if authorize(&s.db, user, team, Action::Read, Resource::Bucket)
		.await
		.is_ok()
	{
		bucket_nodes(s, project.id, &mut nodes, &mut edges).await?;
	}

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

	if authorize(&s.db, user, team, Action::Read, Resource::Domain)
		.await
		.is_ok()
	{
		domain_nodes(s, user, team, project.id, &mut nodes, &mut edges).await?;
	}

	edges.extend(network_edges(&nodes));
	edges.sort_by(|a, b| (a.from, a.to, a.kind, &a.label).cmp(&(b.from, b.to, b.kind, &b.label)));
	edges.dedup();

	let changed = crate::secret_providers::drift::changed_applications(&s.db, project.id).await?;
	for node in &mut nodes {
		node.secret_changed = node.key.kind == ResourceKind::Application
			&& changed.contains(&crate::ids::ApplicationId(node.key.id));
	}

	Ok(Graph {
		placed: positions::load(s, project.id, &nodes).await?,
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
