//! What may be wired to what, and what wiring changes. Pure: the same rules answer the
//! popover's preview, the POST that applies it, and the `data-targets` the canvas lights up.
//! The client's copy of the rules is a convenience; this is the check.

use serde::{Deserialize, Serialize};

use super::{Edge, EdgeKind, Graph, NetRef, Node, NodeKey, external_edges, network_edges};
use crate::auth::permission::{Action, Resource};
use crate::ids::NetworkId;
use crate::projects::overview::{ResourceKind, ResourceStatus};
use crate::shared_env::resolve;
use crate::validate;
use crate::volumes::{VolumeKind, service::BAD_PATH};

/// Why two nodes cannot be wired. The text is what the person reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal(pub String);

/// The most changes one batch holds; the list comes from the client.
pub const MAX_CHANGES: usize = 50;
/// The most variables one external wire takes.
const MAX_VARS: usize = crate::external_resources::service::MAX_VARS;

/// One staged change as the client keeps it and sends it back. A new kind of intent is one
/// more variant, or one more field for what a person typed about it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase", deny_unknown_fields)]
pub enum Change {
	Wire {
		from: NodeKey,
		to: NodeKey,
		/// What a mount was given; `None` takes the volume's last path, read and write.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		mount: Option<MountInput>,
		/// What an application takes from an external resource; `None` takes every variable
		/// under its own name.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		vars: Option<ExternalInput>,
		/// An application gets the database's pooled URL instead of the direct one.
		#[serde(default, skip_serializing_if = "std::ops::Not::not")]
		pooled: bool,
	},
	Unwire {
		from: NodeKey,
		to: NodeKey,
		kind: EdgeKind,
		label: String,
	},
}

/// What a person typed about a mount. Untrusted, like the rest of a [`Change`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MountInput {
	pub path: String,
	#[serde(default)]
	pub read_only: bool,
}

/// Which variables of an external resource a person picked. Untrusted, like the rest of a
/// [`Change`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalInput {
	/// Put before every name.
	#[serde(default)]
	pub prefix: String,
	pub vars: Vec<VarPick>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VarPick {
	/// The resource's variable.
	pub key: String,
	/// What it is called in the application, before the prefix.
	pub name: String,
}

/// What a person typed about one wire.
#[derive(Debug, Clone, Copy)]
pub enum Typed<'a> {
	Mount(&'a MountInput),
	Vars(&'a ExternalInput),
	/// The pooled URL of a database.
	Pooled,
}

impl<'a> Typed<'a> {
	#[must_use]
	pub fn of(
		mount: Option<&'a MountInput>,
		vars: Option<&'a ExternalInput>,
		pooled: bool,
	) -> Option<Self> {
		mount
			.map(Self::Mount)
			.or_else(|| vars.map(Self::Vars))
			.or_else(|| pooled.then_some(Self::Pooled))
	}
}

/// The staged list the client sent; empty text is an empty list.
pub fn parse_changes(text: &str) -> Result<Vec<Change>, Refusal> {
	if text.is_empty() {
		return Ok(Vec::new());
	}
	match serde_json::from_str::<Vec<Change>>(text) {
		Ok(changes) if changes.len() <= MAX_CHANGES => Ok(changes),
		_ => refuse("The staged changes could not be read"),
	}
}

/// What a wire means, with the consumer first (a reverse drop is flipped).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Intent {
	/// An application gets the database's connection variable.
	Variable {
		consumer: NodeKey,
		provider: NodeKey,
		/// Its pooled URL rather than the direct one.
		pooled: bool,
	},
	/// An application or stack reads variables of an external resource.
	External {
		consumer: NodeKey,
		provider: NodeKey,
		/// The resource's variable and the consumer's name for it.
		vars: Vec<(String, String)>,
	},
	/// An application reaches the model through the gateway.
	Gateway { app: NodeKey, model: NodeKey },
	/// A domain leads to the application.
	Route { domain: NodeKey, app: NodeKey },
	/// An application mounts the volume.
	Mount {
		app: NodeKey,
		volume: NodeKey,
		path: String,
		read_only: bool,
	},
	/// Stacks that are not on the environment's network yet join it.
	Network {
		a: NodeKey,
		b: NodeKey,
		join: Vec<NodeKey>,
		network: String,
	},
}

/// One change, in the order it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
	JoinNetwork {
		node: NodeKey,
		network: String,
	},
	SetVariable {
		node: NodeKey,
		key: String,
		/// The variable of an external resource it refers to; of a database, `None` is its
		/// URL and `pooled_url` the one through its pooler.
		from: Option<String>,
	},
	LinkModel {
		app: NodeKey,
		model: NodeKey,
	},
	AttachVolume {
		app: NodeKey,
		volume: NodeKey,
		path: String,
		read_only: bool,
	},
	/// Takes the mount away; the volume and its data stay.
	DetachVolume {
		app: NodeKey,
		volume: NodeKey,
	},
	/// Points the domain's route at another application. The old one keeps answering until
	/// the new one runs, then is redeployed.
	MoveDomain {
		domain: NodeKey,
		/// The path the route serves; empty is the whole host.
		path: String,
		from: NodeKey,
		to: NodeKey,
	},
	/// Rolling redeploy (a first deploy for a resource that never ran is skipped, the
	/// change applies when it does).
	Redeploy {
		node: NodeKey,
	},
	RemoveVariable {
		node: NodeKey,
		key: String,
	},
	UnlinkModel {
		app: NodeKey,
		model: NodeKey,
	},
	LeaveNetwork {
		node: NodeKey,
		network: String,
	},
}

impl Step {
	/// The resource the step changes.
	#[must_use]
	pub const fn node(&self) -> NodeKey {
		match self {
			Self::JoinNetwork { node, .. }
			| Self::SetVariable { node, .. }
			| Self::Redeploy { node }
			| Self::RemoveVariable { node, .. }
			| Self::LeaveNetwork { node, .. } => *node,
			Self::LinkModel { app, .. }
			| Self::UnlinkModel { app, .. }
			| Self::AttachVolume { app, .. }
			| Self::DetachVolume { app, .. } => *app,
			Self::MoveDomain { to, .. } => *to,
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
	pub intent: Intent,
	pub steps: Vec<Step>,
}

impl Plan {
	/// The consumer and the provider.
	#[must_use]
	pub fn ends(&self) -> (NodeKey, NodeKey) {
		match &self.intent {
			Intent::Variable {
				consumer, provider, ..
			}
			| Intent::External {
				consumer, provider, ..
			} => (*consumer, *provider),
			Intent::Gateway { app, model } => (*app, *model),
			Intent::Mount { app, volume, .. } => (*app, *volume),
			Intent::Route { domain, app } => (*domain, *app),
			Intent::Network { a, b, .. } => (*a, *b),
		}
	}

	/// What the caller must be allowed to do for the plan to run to the end, checked before
	/// the first step so a refusal cannot leave half of it done.
	#[must_use]
	pub fn needs(&self) -> Vec<(Action, Resource)> {
		let mut out = vec![(Action::Read, Resource::Project)];
		let external = matches!(self.intent, Intent::External { .. });
		if external {
			let consumer = self.ends().0.kind;
			let provider = self.ends().1.kind;
			out.push((Action::Read, permission(provider)));
			out.push((Action::Update, permission(consumer)));
		}
		for step in &self.steps {
			let more = match step {
				// A stack's variables are its own: changing the stack covers them. Reading the
				// names in use keeps the wire from overwriting one.
				Step::SetVariable { node, .. } | Step::RemoveVariable { node, .. }
					if node.kind == ResourceKind::Stack =>
				{
					vec![(Action::Read, Resource::EnvVar)]
				}
				Step::SetVariable { .. } if external => vec![
					(Action::Read, Resource::EnvVar),
					(Action::Create, Resource::EnvVar),
				],
				Step::JoinNetwork { node, .. } | Step::LeaveNetwork { node, .. } => {
					vec![(Action::Update, permission(node.kind))]
				}
				Step::SetVariable { .. } => vec![
					// Without the names in use, the wire could take one and overwrite its value.
					(Action::Read, Resource::EnvVar),
					(Action::Create, Resource::EnvVar),
					(Action::Read, Resource::Database),
					(Action::Update, Resource::Database),
				],
				Step::RemoveVariable { .. } => {
					vec![
						(Action::Read, Resource::EnvVar),
						(Action::Delete, Resource::EnvVar),
					]
				}
				Step::LinkModel { .. } => vec![
					(Action::Update, Resource::Application),
					(Action::Read, Resource::Model),
				],
				Step::UnlinkModel { .. } => vec![(Action::Update, Resource::Application)],
				Step::AttachVolume { .. } | Step::DetachVolume { .. } => vec![
					(Action::Update, Resource::Application),
					(Action::Read, Resource::Volume),
				],
				// The application that had it is redeployed later, without anyone asking.
				Step::MoveDomain { .. } => vec![
					(Action::Update, Resource::Domain),
					(Action::Create, Resource::Deployment),
				],
				Step::Redeploy { node } => match node.kind {
					ResourceKind::Stack => vec![(Action::Update, Resource::Stack)],
					_ => vec![(Action::Create, Resource::Deployment)],
				},
			};
			for need in more {
				if !out.contains(&need) {
					out.push(need);
				}
			}
		}
		out
	}
}

const fn permission(kind: ResourceKind) -> Resource {
	match kind {
		ResourceKind::Application => Resource::Application,
		ResourceKind::Database => Resource::Database,
		ResourceKind::Model => Resource::Model,
		ResourceKind::Stack => Resource::Stack,
		ResourceKind::Volume => Resource::Volume,
		ResourceKind::External => Resource::ExternalResource,
		ResourceKind::Bucket => Resource::Bucket,
		ResourceKind::Domain => Resource::Domain,
	}
}

/// The reference a variable of an external resource or a storage bucket is written as.
pub(super) fn provider_reference(kind: ResourceKind, name: &str, key: &str) -> Option<String> {
	match kind {
		ResourceKind::Bucket => resolve::bucket_reference(name, key),
		_ => resolve::external_reference(name, key),
	}
}

fn refuse<T>(text: impl Into<String>) -> Result<T, Refusal> {
	Err(Refusal(text.into()))
}

/// The name of an environment's own network, as the lists show it: `production (shop)`, the
/// same name the network is made with.
fn env_network(graph: &Graph, node: &Node) -> String {
	let env = graph
		.environment(node.environment)
		.map_or("environment", |e| e.name.as_str());
	format!("{env} ({})", graph.project.name)
		.chars()
		.take(60)
		.collect()
}

fn on_env_network(node: &Node) -> bool {
	node.nets.iter().any(|n| n.auto)
}

/// Whether two nodes already share a network, by name. An application, database or model
/// of one environment on one server is on its environment's network from its first deploy
/// (a resource not yet deployed will be); a stack only when it was attached to it.
fn shared_network(graph: &Graph, a: &Node, b: &Node) -> Option<String> {
	if let Some(net) = a
		.nets
		.iter()
		.find(|n| !n.auto && b.nets.iter().any(|m| m.id == n.id))
	{
		return Some(net.label.clone());
	}
	let a_env = a.key.kind != ResourceKind::Stack || on_env_network(a);
	let b_env = b.key.kind != ResourceKind::Stack || on_env_network(b);
	(a_env && b_env).then(|| env_network(graph, a))
}

/// Decides what wiring `a` to `b` would do, or why not. The order of the checks is the
/// order of the refusals a person meets: same node, environment, server, then the kinds.
pub fn check(graph: &Graph, a: &Node, b: &Node) -> Result<Intent, Refusal> {
	if a.key == b.key {
		return refuse("Pick a different resource");
	}
	if a.environment != b.environment {
		let env = graph
			.environment(b.environment)
			.map_or("another environment", |e| e.name.as_str());
		return refuse(format!(
			"{} is in {env}. Wiring stays inside one environment",
			b.name
		));
	}
	if a.key.kind == ResourceKind::Domain {
		return route(graph, a, b);
	}
	if b.key.kind == ResourceKind::Domain {
		return route(graph, b, a);
	}
	// The arrow always points at the provider: a database or a model dropped on an
	// application is the same wire, flipped.
	let (a, b) = if !a.is_consumer() && b.is_consumer() {
		(b, a)
	} else {
		(a, b)
	};
	if a.key.kind.provides_variables() || b.key.kind.provides_variables() {
		return external(a, b);
	}
	if b.key.kind == ResourceKind::Volume || a.key.kind == ResourceKind::Volume {
		return mount(graph, a, b);
	}
	if a.server != b.server {
		return refuse(format!(
			"{} runs on another server than {}. Wiring needs both on one server",
			b.name, a.name
		));
	}
	match (a.key.kind, b.key.kind) {
		(ResourceKind::Model, _) => refuse("A model can only be linked from an app"),
		(_, ResourceKind::Model) => {
			if a.key.kind != ResourceKind::Application {
				return refuse("Only apps can use a model");
			}
			if graph
				.edges
				.iter()
				.any(|e| e.kind == EdgeKind::Gateway && e.from == a.key && e.to == b.key)
			{
				return refuse("Already linked through the model gateway");
			}
			Ok(Intent::Gateway {
				app: a.key,
				model: b.key,
			})
		}
		(ResourceKind::Application, ResourceKind::Database) => {
			if let Some(e) = graph
				.edges
				.iter()
				.find(|e| e.kind == EdgeKind::Variable && e.from == a.key && e.to == b.key)
			{
				return refuse(format!("Already connected through {}", e.label));
			}
			Ok(Intent::Variable {
				consumer: a.key,
				provider: b.key,
				pooled: false,
			})
		}
		_ => {
			if let Some(net) = shared_network(graph, a, b) {
				return refuse(format!("Already on network {net}"));
			}
			let join: Vec<NodeKey> = [a, b]
				.into_iter()
				.filter(|n| n.key.kind == ResourceKind::Stack && !on_env_network(n))
				.map(|n| n.key)
				.collect();
			Ok(Intent::Network {
				a: a.key,
				b: b.key,
				join,
				network: env_network(graph, a),
			})
		}
	}
}

/// Whether `a` may read from external resource `b`, taking every variable under its own
/// name: [`plan`] checks the names.
fn external(a: &Node, b: &Node) -> Result<Intent, Refusal> {
	let Some(data) = b.external.as_ref().filter(|_| a.is_consumer()) else {
		return refuse(match b.key.kind {
			ResourceKind::Bucket => "Only apps and stacks can use a storage bucket",
			_ => "Only apps and stacks can use an external resource",
		});
	};
	if a.wired.iter().any(|(to, _)| *to == b.key) {
		return refuse(format!("{} is already connected to {}", a.name, b.name));
	}
	if data.keys.is_empty() {
		return refuse(format!("{} has no variables yet", b.name));
	}
	Ok(Intent::External {
		consumer: a.key,
		provider: b.key,
		vars: data.keys.iter().map(|k| (k.clone(), k.clone())).collect(),
	})
}

/// The external wire with what the person picked, once every name is one the application can
/// take: no variable it has is overwritten.
fn with_vars(
	graph: &Graph,
	consumer: NodeKey,
	provider: NodeKey,
	all: Vec<(String, String)>,
	input: Option<&ExternalInput>,
) -> Result<Intent, Refusal> {
	let (Some(to), Some(into)) = (graph.node(provider), graph.node(consumer)) else {
		return refuse("That resource is not in this project");
	};
	let vars = match input {
		None => all,
		Some(input) => {
			// The list comes from the client: bounded before it is walked.
			if input.vars.len() > MAX_VARS || input.prefix.len() > 64 {
				return refuse("The staged changes could not be read");
			}
			let mut vars = Vec::with_capacity(input.vars.len());
			for pick in &input.vars {
				if !all.iter().any(|(key, _)| *key == pick.key) {
					return refuse(format!("{} has no variable {}", to.name, pick.key));
				}
				vars.push((pick.key.clone(), format!("{}{}", input.prefix, pick.name)));
			}
			vars
		}
	};
	if vars.is_empty() {
		return refuse("Pick at least one variable");
	}
	for (at, (key, name)) in vars.iter().enumerate() {
		if !validate::env_key(name) || name.len() > 255 {
			return refuse(format!(
				"{name} is not a variable name: letters, digits and underscores, not starting with a digit"
			));
		}
		if into.env_keys.iter().any(|k| k == name) {
			return refuse(format!(
				"{} already has a variable {name}. Rename it or set a prefix",
				into.name
			));
		}
		if vars[..at].iter().any(|(_, n)| n == name) {
			return refuse(format!("{name} is picked twice"));
		}
		if provider_reference(provider.kind, &to.name, key).is_none() {
			return refuse(format!("{} can't be referenced", to.name));
		}
	}
	Ok(Intent::External {
		consumer,
		provider,
		vars,
	})
}

/// Whether the domain may be pointed at `app`. A node with several routes does not say which
/// one is meant, so that is left to the domain's page.
fn route(graph: &Graph, domain: &Node, app: &Node) -> Result<Intent, Refusal> {
	if app.key.kind != ResourceKind::Application {
		return refuse("A domain can only point at an app");
	}
	let routes: Vec<&Edge> = graph
		.edges
		.iter()
		.filter(|e| e.kind == EdgeKind::Route && e.from == domain.key)
		.collect();
	let [route] = routes.as_slice() else {
		return refuse(format!(
			"{} serves {} paths, and a drop does not say which one to move. Change it on the domain's page",
			domain.name,
			routes.len()
		));
	};
	if route.to.kind == ResourceKind::Bucket {
		return refuse(format!(
			"{} belongs to a storage bucket: change it on the bucket's page",
			domain.name
		));
	}
	if route.to == app.key {
		return refuse(format!("{} already points at {}", domain.name, app.name));
	}
	if domain.server != app.server {
		return refuse(format!(
			"{} runs on another server than {}: the DNS record points at that one",
			app.name, domain.name
		));
	}
	if app.edge_served || graph.node(route.to).is_some_and(|n| n.edge_served) {
		return refuse(
			"An application served from another server's edge keeps its domains: add and remove them on its page",
		);
	}
	if app.address_rules && domain.domain.as_ref().is_some_and(|d| d.tunnel) {
		return refuse(crate::cloudflare::ADDRESS_RULES_REFUSED);
	}
	Ok(Intent::Route {
		domain: domain.key,
		app: app.key,
	})
}

/// Whether application `a` may mount volume `b`, short of the path, which the person picks:
/// [`plan`] checks that.
fn mount(graph: &Graph, a: &Node, b: &Node) -> Result<Intent, Refusal> {
	let Some(volume) = b
		.volume
		.as_ref()
		.filter(|_| a.key.kind == ResourceKind::Application)
	else {
		return refuse("Only apps can mount a volume");
	};
	if graph
		.edges
		.iter()
		.any(|e| e.kind == EdgeKind::Mount && e.from == a.key && e.to == b.key)
	{
		return refuse(format!("{} already mounts {}", a.name, b.name));
	}
	if volume.kind == VolumeKind::Data {
		if a.server != b.server {
			return refuse(format!(
				"{} lives on another server than {}. Use a file volume, or move the application",
				b.name, a.name
			));
		}
		if let Some(why) = &a.data_refusal {
			return refuse(why.clone());
		}
	}
	Ok(Intent::Mount {
		app: a.key,
		volume: b.key,
		path: volume
			.last_path
			.clone()
			.unwrap_or_else(|| "/data".to_owned()),
		read_only: false,
	})
}

/// The intent with what the person typed: the variables of an external resource, or a mount's
/// path once it is one the service takes and no other volume of the application has it.
fn with_input(graph: &Graph, intent: Intent, typed: Option<Typed<'_>>) -> Result<Intent, Refusal> {
	if let Intent::External {
		consumer,
		provider,
		vars,
	} = intent
	{
		let input = match typed {
			Some(Typed::Vars(input)) => Some(input),
			_ => None,
		};
		return with_vars(graph, consumer, provider, vars, input);
	}
	if let (
		Intent::Variable {
			consumer, provider, ..
		},
		Some(Typed::Pooled),
	) = (&intent, typed)
	{
		let database = graph.node(*provider);
		if !database.is_some_and(|d| d.pooled) {
			return refuse(format!(
				"Connection pooling is off for {}",
				database.map_or("this database", |d| d.name.as_str())
			));
		}
		return Ok(Intent::Variable {
			consumer: *consumer,
			provider: *provider,
			pooled: true,
		});
	}
	let input = match typed {
		Some(Typed::Mount(input)) => Some(input),
		_ => None,
	};
	let Intent::Mount {
		app,
		volume,
		path,
		read_only,
	} = intent
	else {
		return Ok(intent);
	};
	let (path, read_only) = input.map_or((path, read_only), |i| (i.path.clone(), i.read_only));
	if !validate::abs_path(&path) {
		return refuse(BAD_PATH);
	}
	if let Some(taken) = graph
		.edges
		.iter()
		.find(|e| e.kind == EdgeKind::Mount && e.from == app && e.label == path)
	{
		let name = |k: NodeKey| graph.node(k).map_or("a volume", |n| n.name.as_str());
		return refuse(format!(
			"{} already mounts {} at {path}, so {} can't go there too",
			name(app),
			name(taken.to),
			name(volume)
		));
	}
	Ok(Intent::Mount {
		app,
		volume,
		path,
		read_only,
	})
}

/// Everything `node` may be wired to, in graph order.
#[must_use]
pub fn targets(graph: &Graph, node: &Node) -> Vec<NodeKey> {
	graph
		.nodes
		.iter()
		.filter(|other| check(graph, node, other).is_ok())
		.map(|other| other.key)
		.collect()
}

fn ran(node: &Node) -> bool {
	!matches!(node.status, ResourceStatus::NotDeployed)
}

/// The variable name a consumer gets for a database: the engine's usual one, or one named
/// after the database when the consumer already has that name for something else.
#[must_use]
pub fn variable_key(consumer: &Node, provider: &Node) -> String {
	let usual = provider
		.var
		.clone()
		.unwrap_or_else(|| "DATABASE_URL".to_owned());
	let taken = |key: &str| consumer.env_keys.iter().any(|k| k == key);
	if !taken(&usual) {
		return usual;
	}
	let name: String = provider
		.name
		.chars()
		.map(|c| {
			if c.is_ascii_alphanumeric() {
				c.to_ascii_uppercase()
			} else {
				'_'
			}
		})
		.collect();
	let name = name.trim_matches('_');
	let mut key = format!("{name}_URL");
	let mut n = 2;
	while taken(&key) {
		key = format!("{name}_{n}_URL");
		n += 1;
	}
	key
}

/// The ordered changes behind an [`Intent`].
#[must_use]
pub fn plan_of(graph: &Graph, intent: Intent) -> Plan {
	let mut steps = Vec::new();
	match &intent {
		Intent::Variable {
			consumer,
			provider,
			pooled,
		} => {
			if let (Some(c), Some(p)) = (graph.node(*consumer), graph.node(*provider)) {
				steps.push(Step::SetVariable {
					node: *consumer,
					key: variable_key(c, p),
					from: pooled.then(|| "pooled_url".to_owned()),
				});
				if ran(c) {
					steps.push(Step::Redeploy { node: *consumer });
				}
			}
		}
		Intent::External { consumer, vars, .. } => {
			steps.extend(vars.iter().map(|(key, name)| Step::SetVariable {
				node: *consumer,
				key: name.clone(),
				from: Some(key.clone()),
			}));
			if graph.node(*consumer).is_some_and(ran) {
				steps.push(Step::Redeploy { node: *consumer });
			}
		}
		Intent::Gateway { app, model } => {
			steps.push(Step::LinkModel {
				app: *app,
				model: *model,
			});
			if graph.node(*app).is_some_and(ran) {
				steps.push(Step::Redeploy { node: *app });
			}
		}
		Intent::Route { domain, app } => {
			if let Some(route) = graph
				.edges
				.iter()
				.find(|e| e.kind == EdgeKind::Route && e.from == *domain)
			{
				steps.push(Step::MoveDomain {
					domain: *domain,
					path: route.label.clone(),
					from: route.to,
					to: *app,
				});
				if graph.node(*app).is_some_and(ran) {
					steps.push(Step::Redeploy { node: *app });
				}
			}
		}
		Intent::Mount {
			app,
			volume,
			path,
			read_only,
		} => {
			steps.push(Step::AttachVolume {
				app: *app,
				volume: *volume,
				path: path.clone(),
				read_only: *read_only,
			});
			if graph.node(*app).is_some_and(ran) {
				steps.push(Step::Redeploy { node: *app });
			}
		}
		Intent::Network { join, network, .. } => {
			for node in join {
				steps.push(Step::JoinNetwork {
					node: *node,
					network: network.clone(),
				});
			}
			for node in join {
				if graph.node(*node).is_some_and(ran) {
					steps.push(Step::Redeploy { node: *node });
				}
			}
		}
	}
	Plan { intent, steps }
}

/// The plan for wiring `from` to `to`.
pub fn plan(
	graph: &Graph,
	from: NodeKey,
	to: NodeKey,
	typed: Option<Typed<'_>>,
) -> Result<Plan, Refusal> {
	let (Some(a), Some(b)) = (graph.node(from), graph.node(to)) else {
		return refuse("That resource is not in this project");
	};
	check(graph, a, b)
		.and_then(|intent| with_input(graph, intent, typed))
		.map(|intent| plan_of(graph, intent))
}

/// The plan for undoing the link `edge`, the reverse of what wiring it did.
pub fn unplan(graph: &Graph, edge: &Edge) -> Result<Plan, Refusal> {
	// By what the client can name: a network link's id is the graph's own.
	let same = |e: &Edge| {
		(e.from, e.to, e.kind) == (edge.from, edge.to, edge.kind) && e.label == edge.label
	};
	if !graph.edges.iter().any(same) {
		return refuse("That link no longer exists");
	}
	if edge.kind == EdgeKind::Route {
		return refuse("A domain has to point somewhere. Delete it from its page instead");
	}
	let mut steps = Vec::new();
	let intent = match edge.kind {
		// One link stands for every variable that reads the resource.
		EdgeKind::Variable if edge.to.kind.provides_variables() => {
			let vars: Vec<(String, String)> = graph
				.node(edge.from)
				.map(|n| {
					n.wired
						.iter()
						.filter(|(to, _)| *to == edge.to)
						.map(|(_, name)| (String::new(), name.clone()))
						.collect()
				})
				.unwrap_or_default();
			steps.extend(vars.iter().map(|(_, name)| Step::RemoveVariable {
				node: edge.from,
				key: name.clone(),
			}));
			Intent::External {
				consumer: edge.from,
				provider: edge.to,
				vars,
			}
		}
		EdgeKind::Variable => {
			steps.push(Step::RemoveVariable {
				node: edge.from,
				key: edge.label.clone(),
			});
			Intent::Variable {
				consumer: edge.from,
				provider: edge.to,
				pooled: false,
			}
		}
		EdgeKind::Gateway => {
			steps.push(Step::UnlinkModel {
				app: edge.from,
				model: edge.to,
			});
			Intent::Gateway {
				app: edge.from,
				model: edge.to,
			}
		}
		EdgeKind::Route => unreachable!("refused above"),
		EdgeKind::Mount => {
			steps.push(Step::DetachVolume {
				app: edge.from,
				volume: edge.to,
			});
			Intent::Mount {
				app: edge.from,
				volume: edge.to,
				path: edge.label.clone(),
				read_only: edge.read_only,
			}
		}
		EdgeKind::Network => {
			steps.push(Step::LeaveNetwork {
				node: edge.from,
				network: edge.label.clone(),
			});
			Intent::Network {
				a: edge.from,
				b: edge.to,
				join: Vec::new(),
				network: edge.label.clone(),
			}
		}
	};
	if edge.kind != EdgeKind::Network && graph.node(edge.from).is_some_and(ran) {
		steps.push(Step::Redeploy { node: edge.from });
	}
	Ok(Plan { intent, steps })
}

/// The link `from`/`to` an unwire names.
#[must_use]
pub fn named_edge(from: NodeKey, to: NodeKey, kind: EdgeKind, label: &str) -> Edge {
	Edge {
		from,
		to,
		kind,
		label: label.to_owned(),
		read_only: false,
		network: None,
	}
}

/// Draws again the links of the node at `at` to external resources, from what it now reads.
fn rewire(graph: &mut Graph, at: usize) {
	graph.nodes[at].wired.sort();
	let node = &graph.nodes[at];
	graph
		.edges
		.retain(|e| !(e.from == node.key && e.to.kind.provides_variables()));
	graph.edges.extend(external_edges(node));
}

/// Makes `graph` what it will be once `plan` has run, so the next change is judged against it.
fn overlay(graph: &mut Graph, plan: &Plan) {
	let (_, provider) = plan.ends();
	for step in &plan.steps {
		let key = step.node();
		let at = graph.nodes.iter().position(|n| n.key == key);
		match step {
			Step::SetVariable {
				key: name, from, ..
			} => {
				if let Some(at) = at {
					graph.nodes[at].env_keys.push(name.clone());
					graph.nodes[at].env_keys.sort();
					if from.is_some() {
						graph.nodes[at].wired.push((provider, name.clone()));
						rewire(graph, at);
					}
				}
				if from.is_none() {
					graph
						.edges
						.push(named_edge(key, provider, EdgeKind::Variable, name));
				}
			}
			Step::RemoveVariable { key: name, .. } => {
				graph.edges.retain(|e| {
					!(e.from == key && e.kind == EdgeKind::Variable && &e.label == name)
				});
				if let Some(at) = at {
					graph.nodes[at].env_keys.retain(|k| k != name);
					graph.nodes[at].wired.retain(|(_, n)| n != name);
					rewire(graph, at);
				}
			}
			Step::LinkModel { model, .. } => {
				graph
					.edges
					.push(named_edge(key, *model, EdgeKind::Gateway, "gateway"));
			}
			Step::AttachVolume {
				volume,
				path,
				read_only,
				..
			} => {
				let mut edge = named_edge(key, *volume, EdgeKind::Mount, path);
				edge.read_only = *read_only;
				graph.edges.push(edge);
			}
			Step::MoveDomain {
				domain,
				path,
				from,
				to,
			} => {
				graph
					.edges
					.retain(|e| !(e.from == *domain && e.to == *from && e.kind == EdgeKind::Route));
				graph
					.edges
					.push(named_edge(*domain, *to, EdgeKind::Route, path));
			}
			Step::DetachVolume { volume, .. } => graph
				.edges
				.retain(|e| !(e.from == key && e.to == *volume && e.kind == EdgeKind::Mount)),
			Step::UnlinkModel { model, .. } => graph
				.edges
				.retain(|e| !(e.from == key && e.to == *model && e.kind == EdgeKind::Gateway)),
			Step::JoinNetwork { network, .. } => {
				if let Some(at) = at {
					// The environment's network may not be made yet, so it has no id to give.
					graph.nodes[at].nets.push(NetRef {
						id: NetworkId(0),
						label: network.clone(),
						auto: true,
					});
				}
			}
			Step::LeaveNetwork { network, .. } => {
				if let Some(at) = at {
					graph.nodes[at]
						.nets
						.retain(|n| n.auto || &n.label != network);
				}
				graph.edges.retain(|e| e.kind != EdgeKind::Network);
				graph.edges.extend(network_edges(&graph.nodes));
			}
			Step::Redeploy { .. } => {}
		}
	}
	graph
		.edges
		.sort_by(|a, b| (a.from, a.to, a.kind, &a.label).cmp(&(b.from, b.to, b.kind, &b.label)));
}

/// A change and what it will do, judged after the changes before it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
	pub change: Change,
	pub plan: Plan,
}

/// A list of staged changes, worked out against a graph.
#[derive(Debug, Clone)]
pub struct Batch {
	/// The list as it stands: a wire and the unwire of its own link are both gone.
	pub changes: Vec<Change>,
	/// The changes that can run, in order; all of them unless `refused`.
	pub items: Vec<Item>,
	/// Why `changes[items.len()]` cannot run.
	pub refused: Option<Refusal>,
	/// The graph once `items` have run.
	pub graph: Graph,
}

impl Batch {
	/// What to redeploy when the changes are made: each resource once, in the order the
	/// batch first touches it.
	#[must_use]
	pub fn redeploys(&self) -> Vec<NodeKey> {
		let mut out = Vec::new();
		for step in self.items.iter().flat_map(|i| &i.plan.steps) {
			if let Step::Redeploy { node } = step
				&& !out.contains(node)
			{
				out.push(*node);
			}
		}
		out
	}

	/// The changes in the order they run, with the redeploys last.
	#[must_use]
	pub fn steps(&self) -> Vec<Step> {
		self.items
			.iter()
			.flat_map(|i| &i.plan.steps)
			.filter(|s| !matches!(s, Step::Redeploy { .. }))
			.cloned()
			.chain(
				self.redeploys()
					.into_iter()
					.map(|node| Step::Redeploy { node }),
			)
			.collect()
	}
}

/// Works out `changes` one after the other, each against the graph the earlier ones leave.
#[must_use]
pub fn batch(graph: &Graph, changes: &[Change]) -> Batch {
	let mut changes = changes.to_vec();
	'again: loop {
		let mut next = graph.clone();
		let mut items: Vec<Item> = Vec::new();
		let mut refused = None;
		for (at, change) in changes.iter().enumerate() {
			let planned = match change {
				Change::Wire {
					from,
					to,
					mount,
					vars,
					pooled,
				} => plan(
					&next,
					*from,
					*to,
					Typed::of(mount.as_ref(), vars.as_ref(), *pooled),
				),
				Change::Unwire {
					from,
					to,
					kind,
					label,
				} => {
					// Unwiring what an earlier change wires leaves nothing to do for either.
					let staged = items.iter().position(|i| {
						matches!(i.change, Change::Wire { .. })
							&& i.plan.ends() == (*from, *to)
							&& match kind {
								EdgeKind::Variable => {
									matches!(i.plan.intent, Intent::External { .. })
										|| i.plan.steps.iter().any(
											|s| matches!(s, Step::SetVariable { key, .. } if key == label),
										)
								}
								EdgeKind::Gateway => {
									matches!(i.plan.intent, Intent::Gateway { .. })
								}
								EdgeKind::Mount => matches!(
									&i.plan.intent,
									Intent::Mount { path, .. } if path == label
								),
								EdgeKind::Network | EdgeKind::Route => false,
							}
					});
					if let Some(wired) = staged {
						changes.remove(at);
						changes.remove(wired);
						continue 'again;
					}
					unplan(&next, &named_edge(*from, *to, *kind, label))
				}
			};
			match planned {
				Ok(plan) => {
					overlay(&mut next, &plan);
					items.push(Item {
						change: change.clone(),
						plan,
					});
				}
				Err(reason) => {
					refused = Some(reason);
					break;
				}
			}
		}
		return Batch {
			changes,
			items,
			refused,
			graph: next,
		};
	}
}
