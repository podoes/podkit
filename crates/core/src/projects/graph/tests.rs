//! Graph tests: nodes, edges and groups from real data; the layout (deterministic, no
//! overlaps, on fixtures and on random graphs); the wiring rules; and every wire through the
//! services (permissions, other team's ids, redeploys, secrets never shown).

use axum::Router;
use serde_json::{Value, json};
use time::OffsetDateTime;

use super::layout::{Layout, Rect, layout};
use super::rules::{self, Change, ExternalInput, Intent, MountInput, Step, Typed, VarPick};
use super::{
	DomainData, Edge, EdgeKind, ExternalData, Graph, NetRef, Node, NodeKey, Scan, Severity,
	VolumeData, build, wire,
};
use crate::auth::permission::{Action, Resource};
use crate::databases;
use crate::deployments::DeploymentStatus;
use crate::deployments::diff::{self, Fingerprint};
use crate::env_vars;
use crate::environments::Environment;
use crate::error::ServerError;
use crate::ids::{
	ApplicationId, DatabaseId, EnvironmentId, NetworkId, ProjectId, ServerId, TeamId, UserId,
};
use crate::projects::Project;
use crate::projects::overview::{ResourceKind, ResourceStatus};
use crate::state::AppState;
use crate::tests::{
	PgPool, call, count, db_test, insert_deployment, member_role, revoke_permission,
	seed_deployment, seed_model, state, user_id, user_with_team,
};
use crate::volumes::VolumeKind;

// --- fixtures without a database -----------------------------------------------------------

fn env(id: i64, name: &str) -> Environment {
	Environment {
		id: EnvironmentId(id),
		project_id: ProjectId(1),
		name: name.to_owned(),
		slug: name.to_lowercase(),
		position: i32::try_from(id).unwrap(),
		created_at: OffsetDateTime::UNIX_EPOCH,
	}
}

fn net(id: i64, label: &str, auto: bool) -> NetRef {
	NetRef {
		id: NetworkId(id),
		label: label.to_owned(),
		auto,
	}
}

fn node(kind: ResourceKind, id: i64, environment: i64, name: &str) -> Node {
	Node {
		pooled: false,
		key: NodeKey::new(kind, id),
		name: name.to_owned(),
		detail: String::new(),
		mark: None,
		logo_url: None,
		status: ResourceStatus::Deployment(DeploymentStatus::Running),
		environment: EnvironmentId(environment),
		server: Some(ServerId(1)),
		nets: Vec::new(),
		var: (kind == ResourceKind::Database).then(|| "DATABASE_URL".to_owned()),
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

fn app(id: i64, environment: i64, name: &str) -> Node {
	node(ResourceKind::Application, id, environment, name)
}

fn dbn(id: i64, environment: i64, name: &str) -> Node {
	node(ResourceKind::Database, id, environment, name)
}

fn edge(from: &Node, to: &Node, kind: EdgeKind, label: &str) -> Edge {
	Edge {
		from: from.key,
		to: to.key,
		kind,
		label: label.to_owned(),
		read_only: false,
		network: None,
	}
}

fn graph(envs: &[(i64, &str)], nodes: Vec<Node>, mut edges: Vec<Edge>) -> Graph {
	edges.sort_by(|a, b| (a.from, a.to, a.kind, &a.label).cmp(&(b.from, b.to, b.kind, &b.label)));
	Graph {
		project: Project {
			id: ProjectId(1),
			team_id: TeamId(1),
			name: "shop".to_owned(),
			slug: "shop".to_owned(),
		},
		environments: envs.iter().map(|(id, name)| env(*id, name)).collect(),
		nodes,
		edges,
		placed: std::collections::HashMap::new(),
	}
}

/// Puts a domain node on the graph, leading to `app` under `path`.
fn route_to(g: &mut Graph, id: i64, app: NodeKey, host: &str, path: &str) {
	let key = w(id);
	if g.node(key).is_none() {
		let mut n = g.node(app).unwrap().clone();
		(n.key, n.name, n.nets) = (key, host.to_owned(), Vec::new());
		n.domain = Some(DomainData { app, tunnel: false });
		g.nodes.push(n);
	}
	g.edges.push(Edge {
		from: key,
		to: app,
		kind: EdgeKind::Route,
		label: path.to_owned(),
		read_only: false,
		network: None,
	});
}

fn w(id: i64) -> NodeKey {
	NodeKey::new(ResourceKind::Domain, id)
}
fn a(id: i64) -> NodeKey {
	NodeKey::new(ResourceKind::Application, id)
}
fn d(id: i64) -> NodeKey {
	NodeKey::new(ResourceKind::Database, id)
}
fn m(id: i64) -> NodeKey {
	NodeKey::new(ResourceKind::Model, id)
}
fn s(id: i64) -> NodeKey {
	NodeKey::new(ResourceKind::Stack, id)
}

/// The D1 mockup's project: two environments, a stack, a model, links and two networks.
/// Production: apps 1 (storefront-api) and 2 (checkout-worker), databases 1 and 2, model 1,
/// stack 1. Staging: app 3, database 3.
fn storefront() -> Graph {
	let mut api = app(1, 1, "storefront-api");
	api.scan = Some(Scan {
		level: Severity::Critical,
		count: 1,
	});
	let mut worker = app(2, 1, "checkout-worker");
	worker.nets = vec![net(10, "Production (shop)", true)];
	let mut pg = dbn(1, 1, "postgres-16");
	pg.nets = vec![net(10, "Production (shop)", true)];
	let mut redis = dbn(2, 1, "redis-cache");
	redis.var = Some("REDIS_URL".to_owned());
	redis.nets = vec![net(10, "Production (shop)", true)];
	let qwen = node(ResourceKind::Model, 1, 1, "qwen3-4b");
	let obs = node(ResourceKind::Stack, 1, 1, "observability");
	let mut sapi = app(3, 2, "storefront-api");
	sapi.nets = vec![net(20, "Staging (shop)", true)];
	let mut spg = dbn(3, 2, "postgres-16");
	spg.nets = vec![net(20, "Staging (shop)", true)];
	let edges = vec![
		edge(&api, &qwen, EdgeKind::Gateway, "gateway"),
		edge(&worker, &pg, EdgeKind::Variable, "DATABASE_URL"),
		edge(&worker, &redis, EdgeKind::Variable, "REDIS_URL"),
		edge(&sapi, &spg, EdgeKind::Variable, "DATABASE_URL"),
	];
	graph(
		&[(1, "Production"), (2, "Staging")],
		vec![api, obs, qwen, worker, pg, redis, sapi, spg],
		edges,
	)
}

/// A chain, a diamond and a cycle in one environment.
fn shapes() -> Graph {
	let n: Vec<Node> = (1..=9).map(|i| app(i, 1, &format!("n{i}"))).collect();
	let e = |x: usize, y: usize| edge(&n[x], &n[y], EdgeKind::Variable, "X");
	let edges = vec![
		// chain 1 -> 2 -> 3
		e(0, 1),
		e(1, 2),
		// diamond 4 -> 5, 4 -> 6, 5 -> 7, 6 -> 7
		e(3, 4),
		e(3, 5),
		e(4, 6),
		e(5, 6),
		// cycle 8 -> 9 -> 8
		e(7, 8),
		e(8, 7),
	];
	graph(&[(1, "Production")], n, edges)
}

fn rects(g: &Graph, l: &Layout) -> Vec<(NodeKey, Rect)> {
	g.nodes
		.iter()
		.map(|n| (n.key, l.rect_of(n.key).expect("every node is placed")))
		.collect()
}

/// The invariants of a layout: nodes never overlap, a frame holds exactly its members, an
/// environment frame holds its nodes and no other environment's, and every link is routed.
fn assert_clean(g: &Graph, l: &Layout) {
	let nodes = rects(g, l);
	for (i, (x, rx)) in nodes.iter().enumerate() {
		for (y, ry) in &nodes[i + 1..] {
			assert!(!rx.overlaps(ry), "{x} overlaps {y}: {rx:?} {ry:?}");
		}
	}
	for frame in &l.envs {
		for (key, r) in &nodes {
			let node = g.node(*key).unwrap();
			if node.environment == frame.env {
				assert!(frame.rect.contains(r), "{key} is outside its environment");
			} else {
				assert!(!frame.rect.overlaps(r), "{key} sits in another environment");
			}
		}
	}
	for (i, x) in l.envs.iter().enumerate() {
		for y in &l.envs[i + 1..] {
			assert!(!x.rect.overlaps(&y.rect), "environments overlap");
		}
	}
	for frame in &l.nets {
		for (key, r) in &nodes {
			let node = g.node(*key).unwrap();
			let member = node.environment == frame.env
				&& node.frame_net().map(|n| n.id) == Some(frame.net.id);
			if member {
				assert!(
					frame.rect.contains(r),
					"{key} is outside {}",
					frame.net.label
				);
			} else {
				assert!(
					!frame.rect.overlaps(r),
					"{key} overlaps {}, which it is not in",
					frame.net.label
				);
			}
		}
		for other in &l.nets {
			if other.env == frame.env && other.net.id != frame.net.id {
				assert!(
					!frame.rect.overlaps(&other.rect),
					"two network frames overlap"
				);
			}
		}
	}
	assert_eq!(l.edges.len(), g.edges.len());
	assert!(l.edges.iter().all(|e| e.d.starts_with('M')));
}

// --- keys ---------------------------------------------------------------------------------

#[test]
fn graph_node_keys_round_trip_and_garbage_is_refused() {
	for kind in [
		ResourceKind::Application,
		ResourceKind::Database,
		ResourceKind::Model,
		ResourceKind::Stack,
		ResourceKind::External,
	] {
		let key = NodeKey::new(kind, 42);
		assert_eq!(NodeKey::parse(&key.to_string()), Some(key));
	}
	assert_eq!(d(7).to_string(), "d-7");
	for bad in [
		"", "a", "a-", "a-0", "a--1", "y-1", "ab-1", "a-1 ", "a-1;b-2", "a-<b>", "-1",
	] {
		assert_eq!(NodeKey::parse(bad), None, "{bad:?}");
	}
}

// --- layout ---------------------------------------------------------------------------------

#[test]
fn graph_layout_puts_a_consumer_left_of_its_provider() {
	let g = storefront();
	let l = layout(&g);
	let x = |key: NodeKey| l.pos[&key].0;
	assert!(x(a(2)) < x(d(1)));
	assert!(x(a(2)) < x(d(2)));
	assert!(x(a(1)) < x(m(1)));
	assert!(x(a(3)) < x(d(3)));
	// Environments sit side by side, the first on the left.
	assert!(l.envs[0].rect.x < l.envs[1].rect.x);
}

#[test]
fn graph_layout_puts_roles_in_columns_from_left_to_right() {
	let api = app(1, 1, "api");
	let web = app(2, 1, "web");
	let pg = dbn(3, 1, "postgres");
	let llm = node(ResourceKind::Model, 4, 1, "llm");
	let edges = vec![edge(&api, &pg, EdgeKind::Variable, "DATABASE_URL")];
	let mut g = graph(&[(1, "Production")], vec![llm, pg, web, api], edges);
	route_to(&mut g, 7, a(1), "api.example.com", "");
	route_to(&mut g, 8, a(1), "example.com", "");
	let l = layout(&g);
	assert_clean(&g, &l);
	// Domains, applications, databases, models: connected or not.
	assert!(l.pos[&w(7)].0 < l.pos[&a(1)].0);
	assert_eq!(l.pos[&a(1)].0, l.pos[&a(2)].0);
	assert!(l.pos[&a(1)].0 < l.pos[&d(3)].0);
	assert!(l.pos[&d(3)].0 < l.pos[&m(4)].0);
	// What is connected comes first and level with what it uses.
	assert_eq!(l.pos[&a(1)].1, l.pos[&d(3)].1);
	assert!(l.pos[&a(1)].1 < l.pos[&a(2)].1);
	assert_eq!(l.pos[&w(7)].1, l.pos[&a(1)].1);
}

#[test]
fn graph_layout_wraps_unconnected_resources_into_a_landscape_grid() {
	for count in [30, 100] {
		let nodes = (1..=count).map(|i| app(i, 1, &format!("a{i}"))).collect();
		let g = graph(&[(1, "Production")], nodes, Vec::new());
		let l = layout(&g);
		assert_clean(&g, &l);
		let columns: std::collections::HashSet<i32> = l.pos.values().map(|p| p.0).collect();
		assert!(columns.len() > 1, "{count} nodes in one column");
		assert!(l.width >= l.height, "{count}: {}x{}", l.width, l.height);
	}
}

#[test]
fn graph_layout_adding_a_resource_moves_no_other() {
	let mut g = storefront();
	let before = layout(&g);
	// On no network: that band is drawn last, column by column, so it grows downwards.
	g.nodes.push(app(900, 1, "new"));
	g.nodes.push(dbn(901, 1, "new-db"));
	let after = layout(&g);
	for (key, at) in &before.pos {
		// The second environment moves aside as a whole when the first one grows.
		if g.node(*key).unwrap().environment == EnvironmentId(1) {
			assert_eq!(after.pos[key], *at, "{key} moved");
		}
	}
}

#[test]
fn graph_layout_levels_providers_with_consumers_and_loops_inside_a_column() {
	let one = app(1, 1, "one");
	let two = app(2, 1, "two");
	let first = dbn(3, 1, "first");
	let second = dbn(4, 1, "second");
	// Wired the other way round from their age: the providers follow their consumers.
	let edges = vec![
		edge(&one, &second, EdgeKind::Variable, "A"),
		edge(&two, &first, EdgeKind::Variable, "B"),
		edge(&one, &two, EdgeKind::Network, "shared"),
	];
	let g = graph(&[(1, "Production")], vec![one, two, first, second], edges);
	let l = layout(&g);
	assert_clean(&g, &l);
	assert_eq!(l.pos[&d(4)].1, l.pos[&a(1)].1);
	assert_eq!(l.pos[&d(3)].1, l.pos[&a(2)].1);
	let at = g
		.edges
		.iter()
		.position(|e| e.kind == EdgeKind::Network)
		.unwrap();
	assert!(
		l.edges[at].mid.0 > l.pos[&a(1)].0 + 208,
		"the loop goes out to the right"
	);
}

#[test]
fn graph_shows_one_environment_at_a_time() {
	let g = storefront().only(EnvironmentId(2));
	assert_eq!(g.environments.len(), 1);
	assert_eq!(g.nodes.len(), 2);
	assert_eq!(g.edges.len(), 1);
}

#[test]
fn graph_layout_is_deterministic_and_a_status_change_moves_nothing() {
	let g = storefront();
	let first = layout(&g);
	assert_eq!(first, layout(&g));
	let mut changed = g;
	changed.nodes[0].status = ResourceStatus::Deployment(DeploymentStatus::Building);
	changed.nodes[4].status = ResourceStatus::Deployment(DeploymentStatus::Failed);
	assert_eq!(
		first,
		layout(&changed),
		"a status change must not move a node"
	);
}

#[test]
fn graph_layout_has_no_overlaps_on_the_fixtures() {
	for g in [storefront(), shapes()] {
		assert_clean(&g, &layout(&g));
	}
	// Networks: two frames in one environment, resources on none in a band of their own.
	let mut g = shapes();
	for (i, n) in g.nodes.iter_mut().enumerate() {
		match i % 3 {
			0 => n.nets = vec![net(1, "front", false)],
			1 => n.nets = vec![net(2, "back", false)],
			_ => {}
		}
	}
	let l = layout(&g);
	assert_eq!(l.nets.len(), 2);
	assert_clean(&g, &l);
}

#[test]
fn graph_layout_stacks_environments_when_side_by_side_would_be_too_wide() {
	// Four columns per environment: far wider than two of them side by side may be.
	let mut nodes = Vec::new();
	for env in 1..=2 {
		for i in 0..20 {
			nodes.push(app(env * 100 + i, env, &format!("e{env}-{i}")));
		}
	}
	let g = graph(&[(1, "Production"), (2, "Staging")], nodes, Vec::new());
	let l = layout(&g);
	assert_eq!(
		l.envs[0].rect.x, l.envs[1].rect.x,
		"stacked, not side by side"
	);
	assert!(l.envs[0].rect.y < l.envs[1].rect.y);
	assert_clean(&g, &l);
}

/// A small deterministic generator, so the property test needs no dependency.
struct Lcg(u64);
impl Lcg {
	fn next(&mut self, n: u64) -> u64 {
		self.0 = self
			.0
			.wrapping_mul(6_364_136_223_846_793_005)
			.wrapping_add(1_442_695_040_888_963_407);
		(self.0 >> 33) % n
	}
}

#[test]
fn graph_layout_random_graphs_never_overlap_and_are_stable() {
	let mut rng = Lcg(7);
	for round in 0..40 {
		let envs = 1 + i64::try_from(rng.next(3)).unwrap();
		let total = 1 + i64::try_from(rng.next(100)).unwrap();
		let mut nodes = Vec::new();
		for i in 1..=total {
			let kind = [
				ResourceKind::Application,
				ResourceKind::Database,
				ResourceKind::Model,
				ResourceKind::Stack,
			][usize::try_from(rng.next(4)).unwrap()];
			let environment = 1 + i64::try_from(rng.next(u64::try_from(envs).unwrap())).unwrap();
			let mut n = node(kind, i, environment, &format!("n{i}"));
			match rng.next(4) {
				0 => n.nets = vec![net(1, "one", false)],
				1 => n.nets = vec![net(2, "two", false)],
				2 => n.nets = vec![net(50 + environment, "auto", true)],
				_ => {}
			}
			nodes.push(n);
		}
		let mut edges = Vec::new();
		for _ in 0..rng.next(150) {
			let x = usize::try_from(rng.next(u64::try_from(total).unwrap())).unwrap();
			let y = usize::try_from(rng.next(u64::try_from(total).unwrap())).unwrap();
			if x != y && nodes[x].environment == nodes[y].environment {
				edges.push(edge(&nodes[x], &nodes[y], EdgeKind::Variable, "X"));
			}
		}
		let names: Vec<(i64, String)> = (1..=envs).map(|e| (e, format!("env{e}"))).collect();
		let names: Vec<(i64, &str)> = names.iter().map(|(i, n)| (*i, n.as_str())).collect();
		let mut g = graph(&names, nodes, edges);
		for i in 0..i64::try_from(rng.next(8)).unwrap() {
			let n = usize::try_from(rng.next(u64::try_from(total).unwrap())).unwrap();
			if g.nodes[n].key.kind == ResourceKind::Application {
				let app = g.nodes[n].key;
				route_to(&mut g, i + 1, app, "x.example.com", "");
			}
		}
		let l = layout(&g);
		assert_clean(&g, &l);
		assert_eq!(l, layout(&g), "round {round}");
	}
}

// --- rules ----------------------------------------------------------------------------------

fn why(g: &Graph, from: NodeKey, to: NodeKey) -> String {
	rules::check(g, g.node(from).unwrap(), g.node(to).unwrap())
		.expect_err("should be refused")
		.0
}

#[test]
fn graph_rules_say_why_a_wire_is_refused() {
	let g = storefront();
	assert_eq!(why(&g, a(1), a(1)), "Pick a different resource");
	assert_eq!(
		why(&g, m(1), d(1)),
		"A model can only be linked from an app"
	);
	assert_eq!(why(&g, d(1), m(1)), "Only apps can use a model");
	assert_eq!(why(&g, s(1), m(1)), "Only apps can use a model");
	assert_eq!(
		why(&g, a(2), d(1)),
		"Already connected through DATABASE_URL"
	);
	assert_eq!(
		why(&g, a(1), m(1)),
		"Already linked through the model gateway"
	);
	assert_eq!(why(&g, d(1), d(2)), "Already on network Production (shop)");
	assert_eq!(why(&g, a(1), a(2)), "Already on network Production (shop)");
	// Another environment, by name.
	assert_eq!(
		why(&g, a(1), d(3)),
		"postgres-16 is in Staging. Wiring stays inside one environment"
	);
}

#[test]
fn graph_rules_refuse_another_server() {
	let mut g = storefront();
	let at = g.nodes.iter().position(|n| n.key == d(2)).unwrap();
	g.nodes[at].server = Some(ServerId(2));
	assert!(why(&g, a(1), d(2)).contains("another server"));
	// The check runs for a model too: the gateway only reaches models on the app's server.
	let at = g.nodes.iter().position(|n| n.key == m(1)).unwrap();
	g.nodes[at].server = Some(ServerId(2));
	assert!(why(&g, a(2), m(1)).contains("another server"));
}

#[test]
fn graph_rules_a_reverse_drop_is_the_same_wire_flipped() {
	let g = storefront();
	let (api, redis) = (g.node(a(1)).unwrap(), g.node(d(2)).unwrap());
	let forward = rules::check(&g, api, redis).unwrap();
	assert_eq!(forward, rules::check(&g, redis, api).unwrap());
	assert_eq!(
		forward,
		Intent::Variable {
			pooled: false,
			consumer: a(1),
			provider: d(2)
		}
	);
	let (model, worker) = (g.node(m(1)).unwrap(), g.node(a(2)).unwrap());
	assert_eq!(
		rules::check(&g, model, worker).unwrap(),
		Intent::Gateway {
			app: a(2),
			model: m(1)
		}
	);
}

#[test]
fn graph_rules_a_stack_joins_the_environment_network() {
	let mut g = storefront();
	let (stack, pg) = (g.node(s(1)).unwrap(), g.node(d(1)).unwrap());
	let Intent::Network { join, network, .. } = rules::check(&g, stack, pg).unwrap() else {
		panic!("a stack and a database are wired by network");
	};
	assert_eq!(join, vec![s(1)]);
	assert_eq!(network, "Production (shop)");
	// Once it is on the environment's network there is nothing left to do.
	let at = g.nodes.iter().position(|n| n.key == s(1)).unwrap();
	g.nodes[at].nets = vec![net(10, "Production (shop)", true)];
	assert_eq!(why(&g, s(1), d(1)), "Already on network Production (shop)");
}

#[test]
fn graph_rules_targets_are_exactly_what_check_allows() {
	let g = storefront();
	let targets = rules::targets(&g, g.node(s(1)).unwrap());
	assert!(targets.contains(&d(1)) && targets.contains(&a(1)));
	assert!(!targets.contains(&d(3)), "another environment");
	assert!(!targets.contains(&m(1)), "a stack cannot use a model");
	assert!(!targets.contains(&s(1)), "not itself");
	for n in &g.nodes {
		for t in rules::targets(&g, n) {
			assert!(
				rules::check(&g, n, g.node(t).unwrap()).is_ok(),
				"{} -> {t}",
				n.key
			);
		}
	}
}

#[test]
fn graph_variable_name_falls_back_when_the_usual_one_is_taken() {
	let g = storefront();
	let mut consumer = g.node(a(1)).unwrap().clone();
	let pg = g.node(d(1)).unwrap();
	assert_eq!(rules::variable_key(&consumer, pg), "DATABASE_URL");
	consumer.env_keys = vec!["DATABASE_URL".to_owned()];
	assert_eq!(rules::variable_key(&consumer, pg), "POSTGRES_16_URL");
}

#[test]
fn graph_plans_skip_the_redeploy_of_a_resource_that_never_ran() {
	let mut g = storefront();
	let plan = rules::plan(&g, a(1), d(1), None).unwrap();
	assert_eq!(
		plan.steps,
		vec![
			Step::SetVariable {
				node: a(1),
				key: "DATABASE_URL".to_owned(),
				from: None
			},
			Step::Redeploy { node: a(1) },
		]
	);
	let at = g.nodes.iter().position(|n| n.key == a(1)).unwrap();
	g.nodes[at].status = ResourceStatus::NotDeployed;
	let plan = rules::plan(&g, a(1), d(1), None).unwrap();
	assert_eq!(plan.steps.len(), 1, "applies on its first deploy");
}

#[test]
fn graph_a_plan_names_every_permission_before_it_runs() {
	let g = storefront();
	let needs = rules::plan(&g, a(1), d(1), None).unwrap().needs();
	for need in [
		(Action::Read, Resource::Project),
		(Action::Create, Resource::EnvVar),
		(Action::Update, Resource::Database),
		(Action::Create, Resource::Deployment),
	] {
		assert!(needs.contains(&need), "{need:?}");
	}
	// Undoing a link is planned from the link itself, and only if it exists.
	let existing = g
		.edges
		.iter()
		.find(|e| e.kind == EdgeKind::Variable)
		.unwrap();
	assert!(!rules::unplan(&g, existing).unwrap().steps.is_empty());
	let invented = Edge {
		label: "NOPE".to_owned(),
		..existing.clone()
	};
	assert!(rules::unplan(&g, &invented).is_err());
}

// --- from the database ------------------------------------------------------------------------

struct F {
	state: AppState,
	app: Router,
	token: String,
	db: PgPool,
	team: i64,
	project: i64,
	server: i64,
	user: UserId,
}

impl F {
	async fn new(db: PgPool) -> Self {
		let state = state(db.clone());
		let app = crate::routes::routes(state.clone()).await.unwrap();
		let (token, team) = user_with_team(&app, "alice").await;
		let (_, project) = call(
			&app,
			"POST",
			&format!("/api/v1/teams/{team}/projects"),
			Some(&token),
			Some(json!({ "name": "shop", "slug": "shop" })),
		)
		.await;
		let (_, servers) = call(
			&app,
			"GET",
			&format!("/api/v1/teams/{team}/servers"),
			Some(&token),
			None,
		)
		.await;
		let user = UserId(user_id(&db, "alice").await);
		Self {
			state,
			app,
			token,
			team,
			project: project["id"].as_i64().unwrap(),
			server: servers[0]["id"].as_i64().unwrap(),
			user,
			db,
		}
	}

	fn t(&self) -> TeamId {
		TeamId(self.team)
	}

	fn p(&self) -> ProjectId {
		ProjectId(self.project)
	}

	async fn post(&self, rest: &str, body: Value) -> Value {
		let (status, v) = call(
			&self.app,
			"POST",
			&format!(
				"/api/v1/teams/{}/projects/{}/{rest}",
				self.team, self.project
			),
			Some(&self.token),
			Some(body),
		)
		.await;
		assert!(status.is_success(), "{rest}: {status} {v}");
		v
	}

	async fn application(&self, name: &str, environment: Option<i64>) -> i64 {
		let mut body = json!({
			"name": name, "slug": name, "server_id": self.server,
			"repo_url": "https://github.com/acme/x", "git_ref": "main", "container_port": 3000,
		});
		if let Some(e) = environment {
			body["environment_id"] = json!(e);
		}
		self.post("applications", body).await["id"]
			.as_i64()
			.unwrap()
	}

	async fn database(&self, name: &str, environment: Option<i64>) -> i64 {
		let mut body = json!({ "name": name, "engine": "postgres", "server_id": self.server });
		if let Some(e) = environment {
			body["environment_id"] = json!(e);
		}
		self.post("databases", body).await["id"].as_i64().unwrap()
	}

	async fn environment(&self, name: &str) -> i64 {
		self.post(
			"environments",
			json!({ "name": name, "slug": name.to_lowercase() }),
		)
		.await["id"]
			.as_i64()
			.unwrap()
	}

	/// Makes the application look deployed, so wiring it redeploys.
	async fn deployed(&self, application: i64) {
		seed_deployment(&self.db, application, "running").await;
	}

	/// The stored value of the one variable called `key`.
	async fn value(&self, key: &str) -> String {
		let stored: Vec<u8> = sqlx::query_scalar("SELECT value FROM env_vars WHERE key = $1")
			.bind(key)
			.fetch_one(&self.db)
			.await
			.unwrap();
		self.state.secrets.decrypt(&stored).unwrap()
	}

	/// Sets a variable of `application` as a person would.
	async fn set(&self, application: i64, key: &str, value: &str) {
		env_vars::service::upsert(
			&self.state,
			self.user,
			self.t(),
			self.p(),
			ApplicationId(application),
			key,
			value,
		)
		.await
		.unwrap();
	}

	/// The connection string of database `id` as it is stored.
	async fn url(&self, id: i64) -> String {
		let database = crate::databases::find_by_id(&self.db, DatabaseId(id))
			.await
			.unwrap()
			.unwrap();
		crate::databases::internal_url(&self.state.secrets, &database).unwrap()
	}

	async fn graph(&self) -> Graph {
		build(&self.state, self.user, self.t(), self.p())
			.await
			.unwrap()
	}

	async fn wire(&self, from: NodeKey, to: NodeKey) -> Result<wire::Applied, ServerError> {
		wire::wire(&self.state, self.user, self.t(), self.p(), from, to, None).await
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn graph_is_built_from_the_projects_resources(db: PgPool) {
	let f = F::new(db).await;
	let staging = f.environment("Staging").await;
	let web = f.application("web", None).await;
	let pg = f.database("main", None).await;
	let staged = f.application("web-staging", Some(staging)).await;
	let (_, model) = seed_model(&f.db, f.team, f.project, "qwen", "running", None).await;

	let g = f.graph().await;
	assert_eq!(g.environments.len(), 2, "production and staging");
	let keys: Vec<NodeKey> = g.nodes.iter().map(|n| n.key).collect();
	assert_eq!(keys.len(), 4);
	for key in [a(web), d(pg), a(staged), m(model)] {
		assert!(keys.contains(&key), "{key}");
	}
	let staged_node = g.node(a(staged)).unwrap();
	assert_eq!(
		g.environment(staged_node.environment).unwrap().name,
		"Staging"
	);
	assert_eq!(g.node(d(pg)).unwrap().var.as_deref(), Some("DATABASE_URL"));
	assert!(g.edges.is_empty(), "nothing is linked yet");

	// Wiring draws the links the rules describe.
	f.wire(a(web), d(pg)).await.unwrap();
	f.wire(a(web), m(model)).await.unwrap();
	let g = f.graph().await;
	let links: Vec<(NodeKey, NodeKey, EdgeKind, &str)> = g
		.edges
		.iter()
		.map(|e| (e.from, e.to, e.kind, e.label.as_str()))
		.collect();
	assert_eq!(
		links,
		vec![
			(a(web), d(pg), EdgeKind::Variable, "DATABASE_URL"),
			(a(web), m(model), EdgeKind::Gateway, "gateway"),
		]
	);
	assert_eq!(g.node(a(web)).unwrap().env_keys, vec!["DATABASE_URL"]);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn graph_wiring_a_database_writes_the_variable_encrypted_and_redeploys(db: PgPool) {
	let f = F::new(db).await;
	let web = f.application("web", None).await;
	let pg = f.database("main", None).await;
	f.deployed(web).await;
	let before = count(&f.db, "deployments").await;

	let done = f.wire(a(web), d(pg)).await.unwrap();
	assert_eq!(done.redeployed, vec!["web"]);
	assert_eq!(
		count(&f.db, "deployments").await,
		before + 1,
		"a deploy was queued"
	);
	assert_eq!(count(&f.db, "env_vars").await, 1);

	// The stored value is a reference to the database, not a copy of its connection string.
	assert_eq!(f.value("DATABASE_URL").await, "${{db.main.url}}");

	// The same wire twice, and the wire the other way round, are refused.
	for (from, to) in [(a(web), d(pg)), (d(pg), a(web))] {
		let err = f.wire(from, to).await.unwrap_err();
		assert!(
			matches!(&err, ServerError::Validation(m) if m == "Already connected through DATABASE_URL"),
			"{err:?}"
		);
	}
	assert_eq!(count(&f.db, "env_vars").await, 1);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn graph_wiring_an_app_that_never_ran_only_sets_the_variable(db: PgPool) {
	let f = F::new(db).await;
	let web = f.application("web", None).await;
	let pg = f.database("main", None).await;
	let done = f.wire(a(web), d(pg)).await.unwrap();
	assert!(done.redeployed.is_empty());
	assert_eq!(
		count(&f.db, "deployments").await,
		0,
		"no first deploy as a side effect"
	);
	assert_eq!(count(&f.db, "env_vars").await, 1);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn graph_wiring_across_environments_is_refused(db: PgPool) {
	let f = F::new(db).await;
	let staging = f.environment("Staging").await;
	let web = f.application("web", None).await;
	let pg = f.database("staging-db", Some(staging)).await;
	let err = f.wire(a(web), d(pg)).await.unwrap_err();
	assert!(
		matches!(&err, ServerError::Validation(m) if m == "staging-db is in Staging. Wiring stays inside one environment"),
		"{err:?}"
	);
	assert_eq!(count(&f.db, "env_vars").await, 0);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn graph_wiring_a_model_links_it_through_the_gateway(db: PgPool) {
	let f = F::new(db).await;
	let web = f.application("web", None).await;
	let (_, model) = seed_model(&f.db, f.team, f.project, "qwen", "running", None).await;
	f.deployed(web).await;
	// Dropped from the model onto the app: the same wire, flipped.
	let done = f.wire(m(model), a(web)).await.unwrap();
	assert_eq!(done.redeployed, vec!["web"]);
	let links = crate::links::list(&f.db, ApplicationId(web)).await.unwrap();
	assert_eq!(links.len(), 1);
	assert_eq!(links[0].model_id.0, model);
	let err = f.wire(a(web), m(model)).await.unwrap_err();
	assert!(
		matches!(&err, ServerError::Validation(text) if text.contains("Already linked")),
		"{err:?}"
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn graph_unwiring_removes_what_wiring_added(db: PgPool) {
	let f = F::new(db).await;
	let web = f.application("web", None).await;
	let pg = f.database("main", None).await;
	let (_, model) = seed_model(&f.db, f.team, f.project, "qwen", "running", None).await;
	f.wire(a(web), d(pg)).await.unwrap();
	f.wire(a(web), m(model)).await.unwrap();
	let edges = f.graph().await.edges;
	assert_eq!(edges.len(), 2);

	for e in &edges {
		wire::unwire(&f.state, f.user, f.t(), f.p(), e)
			.await
			.unwrap();
	}
	assert!(f.graph().await.edges.is_empty());
	assert_eq!(count(&f.db, "env_vars").await, 0);
	assert!(
		crate::links::list(&f.db, ApplicationId(web))
			.await
			.unwrap()
			.is_empty()
	);
	// A link that is already gone is refused, not silently ignored.
	assert!(
		wire::unwire(&f.state, f.user, f.t(), f.p(), &edges[0])
			.await
			.is_err()
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn graph_a_missing_permission_stops_the_wire_before_anything_changes(db: PgPool) {
	let f = F::new(db).await;
	let web = f.application("web", None).await;
	let pg = f.database("main", None).await;
	f.deployed(web).await;
	let role = member_role(&f.db, f.team, "alice").await;
	// The last step is the redeploy; without it not even the variable may be written.
	revoke_permission(&f.db, role, "create", "deployment").await;
	let err = f.wire(a(web), d(pg)).await.unwrap_err();
	assert!(matches!(err, ServerError::Forbidden), "{err:?}");
	assert_eq!(
		count(&f.db, "env_vars").await,
		0,
		"nothing was half-applied"
	);

	revoke_permission(&f.db, role, "read", "project").await;
	let err = build(&f.state, f.user, f.t(), f.p()).await.unwrap_err();
	assert!(matches!(err, ServerError::Forbidden), "{err:?}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn graph_another_teams_project_and_resources_are_not_found(db: PgPool) {
	let f = F::new(db).await;
	let web = f.application("web", None).await;
	let pg = f.database("main", None).await;
	let (bob_token, bob_team) = user_with_team(&f.app, "bob").await;
	let (_, bob_project) = call(
		&f.app,
		"POST",
		&format!("/api/v1/teams/{bob_team}/projects"),
		Some(&bob_token),
		Some(json!({ "name": "mine", "slug": "mine" })),
	)
	.await;
	let bob = UserId(user_id(&f.db, "bob").await);
	let bob_team = TeamId(bob_team);
	let bob_project = ProjectId(bob_project["id"].as_i64().unwrap());

	// Alice's project through Bob's team is not there.
	let err = build(&f.state, bob, bob_team, f.p()).await.unwrap_err();
	assert!(matches!(err, ServerError::ProjectNotFound), "{err:?}");
	// Alice's resources named inside Bob's own project are not in its graph: 404, no change.
	let err = wire::wire(&f.state, bob, bob_team, bob_project, a(web), d(pg), None)
		.await
		.unwrap_err();
	assert!(matches!(err, ServerError::NotFound), "{err:?}");
	// Alice's project through Alice's team, by Bob (not a member): refused.
	assert!(
		wire::wire(&f.state, bob, f.t(), f.p(), a(web), d(pg), None)
			.await
			.is_err()
	);
	assert_eq!(count(&f.db, "env_vars").await, 0);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn graph_a_literal_copy_draws_the_edge_converts_and_unwires(db: PgPool) {
	let f = F::new(db).await;
	let web = f.application("web", None).await;
	let pg = f.database("main", None).await;
	f.set(web, "OLD_URL", &f.url(pg).await).await;
	f.set(web, "OTHER", "postgres://elsewhere/app").await;
	let edge = |g: Graph| {
		g.edges
			.iter()
			.map(|e| (e.from, e.to, e.label.clone()))
			.collect::<Vec<_>>()
	};
	let linked = vec![(a(web), d(pg), "OLD_URL".to_owned())];
	assert_eq!(edge(f.graph().await), linked, "the literal is a wire");

	let app = ApplicationId(web);
	let copies = env_vars::service::copies(&f.state, f.user, f.t(), f.p(), app)
		.await
		.unwrap();
	assert_eq!(
		copies.into_iter().collect::<Vec<_>>(),
		[("OLD_URL".to_owned(), "main".to_owned())]
	);
	let id = env_vars::list(&f.db, app)
		.await
		.unwrap()
		.into_iter()
		.find(|v| v.key == "OLD_URL")
		.unwrap()
		.id;
	env_vars::service::convert(&f.state, f.user, f.t(), f.p(), app, id)
		.await
		.unwrap();
	assert_eq!(f.value("OLD_URL").await, "${{db.main.url}}");
	let g = f.graph().await;
	assert_eq!(edge(g.clone()), linked, "the reference is the same wire");
	wire::unwire(&f.state, f.user, f.t(), f.p(), &g.edges[0])
		.await
		.unwrap();
	assert!(f.graph().await.edges.is_empty());

	// And a literal is unwired like a reference.
	f.set(web, "OLD_URL", &f.url(pg).await).await;
	let g = f.graph().await;
	wire::unwire(&f.state, f.user, f.t(), f.p(), &g.edges[0])
		.await
		.unwrap();
	assert!(f.graph().await.edges.is_empty());
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn graph_a_new_password_flags_referencing_applications_until_they_deploy(db: PgPool) {
	let f = F::new(db).await;
	let web = f.application("web", None).await;
	let pg = f.database("main", None).await;
	f.deployed(web).await;
	f.set(web, "DATABASE_URL", "${{db.main.url}}").await;
	let application = crate::applications::find_by_id(&f.db, ApplicationId(web))
		.await
		.unwrap()
		.unwrap();
	// What a successful deploy records.
	let deploy = async || {
		let env = crate::deployments::run::load_env(&f.state, &application)
			.await
			.unwrap();
		let ran = Fingerprint {
			env: env
				.iter()
				.map(|(k, v)| (k.clone(), diff::env_tag(&f.state.secrets, v)))
				.collect(),
			..Fingerprint::default()
		};
		sqlx::query("UPDATE deployments SET deployed_config = $1")
			.bind(sqlx::types::Json(ran))
			.execute(&f.db)
			.await
			.unwrap();
		env
	};
	let outdated = async || {
		databases::service::outdated_consumers(&f.state, f.user, f.t(), f.p(), DatabaseId(pg))
			.await
			.unwrap()
			.into_iter()
			.map(|c| c.name)
			.collect::<Vec<_>>()
	};
	deploy().await;
	assert!(outdated().await.is_empty());

	let credentials = serde_json::json!({
		"username": "podkit", "password": "rotated-password", "database": "podkit",
	});
	sqlx::query("UPDATE databases SET credentials = $2 WHERE id = $1")
		.bind(pg)
		.bind(f.state.secrets.encrypt(&credentials.to_string()).unwrap())
		.execute(&f.db)
		.await
		.unwrap();
	assert_eq!(outdated().await, ["web"]);
	// A deploy that fails records nothing, so the application stays flagged.
	insert_deployment(&f.db, web, 7, "failed", None, None).await;
	assert_eq!(outdated().await, ["web"]);

	let env = deploy().await;
	let (_, url) = env.iter().find(|(k, _)| k == "DATABASE_URL").unwrap();
	assert!(url.contains(":rotated-password@"), "{url}");
	assert!(outdated().await.is_empty());
}

// --- staged batches -----------------------------------------------------------------------------

fn wires(from: NodeKey, to: &[NodeKey]) -> Vec<Change> {
	to.iter()
		.map(|to| Change::Wire {
			pooled: false,
			from,
			to: *to,
			mount: None,
			vars: None,
		})
		.collect()
}

#[test]
fn graph_batch_judges_each_change_against_the_ones_before_it() {
	let api = app(1, 1, "api");
	let g = graph(
		&[(1, "Production")],
		vec![api, dbn(1, 1, "main"), dbn(2, 1, "reports")],
		Vec::new(),
	);
	let b = rules::batch(&g, &wires(a(1), &[d(1), d(2)]));
	assert_eq!(b.refused, None);
	let redeploy = Step::Redeploy { node: a(1) };
	assert_eq!(
		b.steps(),
		vec![
			Step::SetVariable {
				node: a(1),
				key: "DATABASE_URL".to_owned(),
				from: None
			},
			Step::SetVariable {
				node: a(1),
				key: "REPORTS_URL".to_owned(),
				from: None
			},
			redeploy,
		]
	);
	// The same wire twice clashes with the staged one, not with anything stored.
	let twice = rules::batch(&g, &wires(a(1), &[d(1), d(1)]));
	assert_eq!(twice.items.len(), 1);
	assert_eq!(
		twice.refused.unwrap().0,
		"Already connected through DATABASE_URL"
	);
	// A name already in use is never overwritten.
	let mut taken = g;
	taken.nodes[0].env_keys = vec!["DATABASE_URL".to_owned(), "REPORTS_URL".to_owned()];
	assert_eq!(
		rules::batch(&taken, &wires(a(1), &[d(2)])).steps()[0],
		Step::SetVariable {
			node: a(1),
			key: "REPORTS_2_URL".to_owned(),
			from: None
		}
	);
}

#[test]
fn graph_batch_a_wire_and_its_unwire_cancel() {
	let g = graph(
		&[(1, "Production")],
		vec![app(1, 1, "api"), dbn(1, 1, "main"), dbn(2, 1, "reports")],
		Vec::new(),
	);
	let mut list = wires(a(1), &[d(1), d(2)]);
	list.push(Change::Unwire {
		from: a(1),
		to: d(1),
		kind: EdgeKind::Variable,
		label: "DATABASE_URL".to_owned(),
	});
	let b = rules::batch(&g, &list);
	assert_eq!(b.changes, wires(a(1), &[d(2)]));
	assert_eq!(b.refused, None);
	// With the first wire gone, the second takes the usual name.
	assert_eq!(
		b.steps()[0],
		Step::SetVariable {
			node: a(1),
			key: "DATABASE_URL".to_owned(),
			from: None
		}
	);
}

#[test]
fn graph_batch_unwires_a_network_link_named_by_its_label() {
	let mut one = app(1, 1, "one");
	one.nets = vec![net(1, "left", false), net(2, "right", false)];
	let mut two = app(2, 1, "two");
	two.nets = vec![net(2, "right", false)];
	let edges = super::network_edges(&[one.clone(), two.clone()]);
	assert_eq!(edges.len(), 1, "drawn across two frames");
	let g = graph(&[(1, "Production")], vec![one, two], edges);
	let b = rules::batch(
		&g,
		&[Change::Unwire {
			from: a(1),
			to: a(2),
			kind: EdgeKind::Network,
			label: "right".to_owned(),
		}],
	);
	assert_eq!(b.refused, None);
	assert!(b.graph.edges.is_empty());
}

#[test]
fn graph_batch_the_clients_list_is_parsed_strictly() {
	let ok = r#"[{"op":"wire","from":"a-1","to":"d-2"}]"#;
	assert_eq!(rules::parse_changes(ok).unwrap(), wires(a(1), &[d(2)]));
	let too_long = format!(
		"[{}]",
		vec![r#"{"op":"wire","from":"a-1","to":"d-2"}"#; rules::MAX_CHANGES + 1].join(",")
	);
	for bad in [
		r#"[{"op":"wire","from":"a-1","to":"d-2","path":"/x"}]"#,
		r#"[{"op":"drop","from":"a-1","to":"d-2"}]"#,
		r#"[{"op":"wire","from":"y-1","to":"d-2"}]"#,
		"{}",
		"<script>",
		&too_long,
	] {
		assert!(rules::parse_changes(bad).is_err(), "{bad}");
	}
}

impl F {
	async fn apply(&self, changes: &[Change]) -> wire::Outcome {
		wire::apply_batch(&self.state, self.user, self.t(), self.p(), changes)
			.await
			.unwrap()
	}

	/// Makes every insert into `table` fail, to stop a change part of the way.
	async fn break_inserts(&self, table: &str) {
		sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
			"CREATE FUNCTION broken() RETURNS trigger LANGUAGE plpgsql AS
				$$ BEGIN RAISE EXCEPTION 'broken'; END $$;
			CREATE TRIGGER broken BEFORE INSERT ON {table} FOR EACH ROW EXECUTE FUNCTION broken();"
		)))
		.execute(&self.db)
		.await
		.unwrap();
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn graph_batch_applies_three_wires_with_one_redeploy(db: PgPool) {
	let f = F::new(db).await;
	let web = f.application("web", None).await;
	let dbs = [
		d(f.database("main", None).await),
		d(f.database("reports", None).await),
		d(f.database("audit", None).await),
	];
	f.deployed(web).await;
	let before = count(&f.db, "deployments").await;

	let done = f.apply(&wires(a(web), &dbs)).await;
	assert_eq!(done.applied, 3);
	assert!(done.failed.is_none() && done.staging.refused.is_none());
	assert_eq!(done.redeployed, vec!["web"]);
	assert_eq!(count(&f.db, "deployments").await, before + 1);
	// What the preview named is what was written.
	assert_eq!(f.value("DATABASE_URL").await, "${{db.main.url}}");
	assert_eq!(f.value("REPORTS_URL").await, "${{db.reports.url}}");
	assert_eq!(f.value("AUDIT_URL").await, "${{db.audit.url}}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn graph_batch_a_missing_permission_for_one_change_runs_none(db: PgPool) {
	let f = F::new(db).await;
	let web = f.application("web", None).await;
	let pg = f.database("main", None).await;
	let (_, model) = seed_model(&f.db, f.team, f.project, "qwen", "running", None).await;
	let role = member_role(&f.db, f.team, "alice").await;
	// Only the model link needs it; the database wire alone would be allowed.
	revoke_permission(&f.db, role, "update", "application").await;

	let done = f.apply(&wires(a(web), &[d(pg), m(model)])).await;
	assert!(
		matches!(done.staging.refused, Some((1, ServerError::Forbidden))),
		"{:?}",
		done.staging.refused
	);
	assert_eq!(done.applied, 0);
	assert_eq!(count(&f.db, "env_vars").await, 0);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn graph_batch_a_failing_change_stops_the_rest_and_keeps_what_ran(db: PgPool) {
	let f = F::new(db).await;
	let web = f.application("web", None).await;
	let pg = f.database("main", None).await;
	let later = f.database("later", None).await;
	let (_, model) = seed_model(&f.db, f.team, f.project, "qwen", "running", None).await;
	f.deployed(web).await;
	f.break_inserts("application_models").await;
	let before = count(&f.db, "deployments").await;

	let list = wires(a(web), &[d(pg), m(model), d(later)]);
	let done = f.apply(&list).await;
	assert_eq!(done.applied, 1);
	assert!(done.failed.is_some());
	assert_eq!(done.remaining(), &list[1..]);
	assert_eq!(count(&f.db, "env_vars").await, 1, "the third did not run");
	// The change that ran is still redeployed.
	assert_eq!(done.redeployed, vec!["web"]);
	assert_eq!(count(&f.db, "deployments").await, before + 1);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn graph_batch_reports_a_redeploy_that_fails_after_its_changes(db: PgPool) {
	let f = F::new(db).await;
	let web = f.application("web", None).await;
	let pg = f.database("main", None).await;
	f.deployed(web).await;
	f.break_inserts("deployments").await;

	let done = f.apply(&wires(a(web), &[d(pg)])).await;
	assert_eq!(done.applied, 1);
	assert!(done.failed.is_none() && done.redeployed.is_empty());
	assert_eq!(done.redeploy_failed.len(), 1);
	assert_eq!(done.redeploy_failed[0].0, "web");
	assert_eq!(count(&f.db, "env_vars").await, 1);
}

// --- saved places ---------------------------------------------------------------------------

/// Where a node is relative to its environment's frame.
fn within(g: &Graph, l: &Layout, key: NodeKey) -> (i32, i32) {
	let env = g.node(key).unwrap().environment;
	let frame = &l.envs.iter().find(|f| f.env == env).unwrap().rect;
	(l.pos[&key].0 - frame.x, l.pos[&key].1 - frame.y)
}

#[test]
fn graph_layout_a_saved_place_wins_and_a_covered_node_takes_a_free_one() {
	let mut g = storefront();
	let before = layout(&g);
	// api is dropped onto what worker computes to.
	let taken = within(&g, &before, a(2));
	g.placed.insert(a(1), taken);
	let after = layout(&g);
	assert_eq!(within(&g, &after, a(1)), taken);
	let api = after.rect_of(a(1)).unwrap();
	for n in g.nodes.iter().filter(|n| n.key != a(1)) {
		let r = after.rect_of(n.key).unwrap();
		assert!(!api.overlaps(&r), "{} is under the placed node", n.key);
	}
	// Only what it covered gave way, down its own column.
	assert_eq!(within(&g, &after, a(2)).0, taken.0);
	assert!(within(&g, &after, a(2)).1 > taken.1);
	assert_eq!(within(&g, &after, d(1)), within(&g, &before, d(1)));
	assert_eq!(after, layout(&g), "the same input gives the same output");
	// A place is relative to its frame: one environment alone shows what all of them do.
	g.placed.insert(a(3), (400, 200));
	let one = g.clone().only(EnvironmentId(2));
	assert_eq!(within(&one, &layout(&one), a(3)), (400, 200));
	assert_eq!(within(&g, &layout(&g), a(3)), (400, 200));
}

#[test]
fn graph_layout_frames_follow_placed_nodes_and_environments_stay_apart() {
	let mut g = shapes();
	for n in &mut g.nodes {
		n.nets = vec![net(1, "front", false)];
	}
	let keys: Vec<NodeKey> = g.nodes.iter().map(|n| n.key).collect();
	let computed = layout(&g);
	let mut rng = Lcg(11);
	for _ in 0..40 {
		g.placed.clear();
		for key in &keys {
			if rng.next(3) == 0 {
				let x = i32::try_from(rng.next(3000)).unwrap();
				let y = i32::try_from(rng.next(2000)).unwrap();
				g.placed.insert(*key, super::positions::snap(x, y));
			}
		}
		let l = layout(&g);
		for (key, at) in &g.placed {
			assert_eq!(within(&g, &l, *key), *at);
		}
		for (i, x) in keys.iter().enumerate() {
			let rx = l.rect_of(*x).unwrap();
			let env = g.node(*x).unwrap().environment;
			let frame = &l.envs.iter().find(|f| f.env == env).unwrap().rect;
			assert!(frame.contains(&rx), "{x} left its environment");
			let net = l.nets.iter().find(|f| f.env == env).unwrap();
			assert!(net.rect.contains(&rx), "{x} left its network");
			for y in &keys[i + 1..] {
				if !(g.placed.contains_key(x) && g.placed.contains_key(y)) {
					assert!(!rx.overlaps(&l.rect_of(*y).unwrap()), "{x} overlaps {y}");
				}
			}
		}
		for (i, x) in l.envs.iter().enumerate() {
			for y in &l.envs[i + 1..] {
				assert!(!x.rect.overlaps(&y.rect), "environments overlap");
			}
		}
	}
	g.placed.clear();
	assert_eq!(layout(&g), computed);
}

impl F {
	async fn place(&self, key: NodeKey, x: i32, y: i32) -> crate::error::AppResult<(i32, i32)> {
		super::positions::save(&self.state, self.user, self.t(), self.p(), key, x, y).await
	}

	/// One node of every kind, each placed.
	async fn placed_nodes(&self) -> [NodeKey; 4] {
		let web = self.application("web", None).await;
		let pg = self.database("main", None).await;
		let (_, model) =
			seed_model(&self.db, self.team, self.project, "qwen", "running", None).await;
		sqlx::query(
			"INSERT INTO stacks (id, project_id, server_id, name, slug, compose_yaml, env)
			VALUES (7001, $1, $2, 'cache', 'cache', 'services: {}', ''::bytea)",
		)
		.bind(self.project)
		.bind(self.server)
		.execute(&self.db)
		.await
		.unwrap();
		let keys = [a(web), d(pg), m(model), s(7001)];
		for key in keys {
			self.place(key, 640, 320).await.unwrap();
		}
		keys
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn graph_a_saved_place_is_snapped_bounded_and_replaced(db: PgPool) {
	let f = F::new(db).await;
	let web = a(f.application("web", None).await);
	assert_eq!(f.place(web, 101, 3).await.unwrap(), (104, 48));
	assert_eq!(f.graph().await.placed[&web], (104, 48));
	assert_eq!(
		f.place(web, i32::MAX, i32::MIN).await.unwrap(),
		(10_000, 48)
	);
	assert_eq!(f.graph().await.placed[&web], (10_000, 48));
	assert_eq!(count(&f.db, "canvas_positions").await, 1);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn graph_deleting_a_resource_of_any_kind_removes_its_place(db: PgPool) {
	let f = F::new(db).await;
	let keys = f.placed_nodes().await;
	assert_eq!(f.graph().await.placed.len(), 4);
	for (left, key) in (0..4).rev().zip(keys) {
		sqlx::query(sqlx::AssertSqlSafe(format!(
			"DELETE FROM {} WHERE id = $1",
			super::positions::table(key.kind)
		)))
		.bind(key.id)
		.execute(&f.db)
		.await
		.unwrap();
		assert_eq!(count(&f.db, "canvas_positions").await, left, "{key}");
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn graph_every_node_kind_has_the_trigger_that_forgets_its_place(db: PgPool) {
	for kind in NodeKey::KINDS {
		let table = super::positions::table(kind);
		let args: Option<Vec<u8>> = sqlx::query_scalar(
			"SELECT tgargs FROM pg_trigger WHERE tgname = $1 AND tgrelid = $2::regclass",
		)
		.bind(format!("{table}_forget_canvas_position"))
		.bind(table)
		.fetch_optional(&db)
		.await
		.unwrap();
		assert_eq!(
			args,
			Some(format!("{}\0", kind.slug()).into_bytes()),
			"{table}"
		);
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn graph_placing_and_tidying_need_update_project_and_the_projects_own_node(db: PgPool) {
	let f = F::new(db).await;
	let web = a(f.application("web", None).await);
	f.place(web, 640, 320).await.unwrap();

	let (bob_token, bob_team) = user_with_team(&f.app, "bob").await;
	let (_, project) = call(
		&f.app,
		"POST",
		&format!("/api/v1/teams/{bob_team}/projects"),
		Some(&bob_token),
		Some(json!({ "name": "mine", "slug": "mine" })),
	)
	.await;
	let bob = UserId(user_id(&f.db, "bob").await);
	let theirs = ProjectId(project["id"].as_i64().unwrap());
	// Alice's node named inside Bob's own project, and Alice's project by Bob.
	let err = super::positions::save(&f.state, bob, TeamId(bob_team), theirs, web, 8, 8)
		.await
		.unwrap_err();
	assert!(matches!(err, ServerError::NotFound), "{err:?}");
	super::positions::tidy(&f.state, bob, TeamId(bob_team), theirs, None)
		.await
		.unwrap();
	assert!(
		super::positions::tidy(&f.state, bob, f.t(), f.p(), None)
			.await
			.is_err()
	);

	let role = member_role(&f.db, f.team, "alice").await;
	revoke_permission(&f.db, role, "update", "project").await;
	let err = f.place(web, 8, 8).await.unwrap_err();
	assert!(matches!(err, ServerError::Forbidden), "{err:?}");
	let err = super::positions::tidy(&f.state, f.user, f.t(), f.p(), None)
		.await
		.unwrap_err();
	assert!(matches!(err, ServerError::Forbidden), "{err:?}");
	assert_eq!(f.graph().await.placed[&web], (640, 320));
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn graph_tidy_forgets_one_environments_places_only(db: PgPool) {
	let f = F::new(db).await;
	let staging = f.environment("Staging").await;
	let web = a(f.application("web", None).await);
	let other = a(f.application("other", Some(staging)).await);
	f.place(web, 640, 320).await.unwrap();
	f.place(other, 640, 320).await.unwrap();
	super::positions::tidy(&f.state, f.user, f.t(), f.p(), Some(EnvironmentId(staging)))
		.await
		.unwrap();
	let placed = f.graph().await.placed;
	assert_eq!(placed.keys().copied().collect::<Vec<_>>(), [web]);
}

// --- volumes --------------------------------------------------------------------------------

fn vol(id: i64, environment: i64, name: &str, kind: VolumeKind) -> Node {
	let mut n = node(ResourceKind::Volume, id, environment, name);
	n.status = ResourceStatus::Volume;
	n.server = (kind == VolumeKind::Data).then_some(ServerId(1));
	n.volume = Some(VolumeData {
		source: None,
		kind,
		last_path: None,
	});
	n
}

fn v(id: i64) -> NodeKey {
	NodeKey::new(ResourceKind::Volume, id)
}

fn mount_wire(from: NodeKey, to: NodeKey, path: &str) -> Change {
	Change::Wire {
		pooled: false,
		from,
		to,
		vars: None,
		mount: Some(MountInput {
			path: path.to_owned(),
			read_only: false,
		}),
	}
}

#[test]
fn graph_a_drop_on_a_volume_attaches_then_redeploys_from_either_end() {
	let g = graph(
		&[(1, "Production")],
		vec![app(1, 1, "api"), vol(1, 1, "uploads", VolumeKind::Data)],
		Vec::new(),
	);
	let steps = vec![
		Step::AttachVolume {
			app: a(1),
			volume: v(1),
			path: "/data".to_owned(),
			read_only: false,
		},
		Step::Redeploy { node: a(1) },
	];
	for (from, to) in [(a(1), v(1)), (v(1), a(1))] {
		assert_eq!(rules::plan(&g, from, to, None).unwrap().steps, steps);
	}
}

#[test]
fn graph_a_mount_is_refused_with_its_reason() {
	let mut other = vol(2, 1, "far", VolumeKind::Data);
	other.server = Some(ServerId(2));
	let mut stuck = app(2, 1, "failing-over");
	stuck.data_refusal = Some("a volume prevents failover".to_owned());
	let g = graph(
		&[(1, "Production"), (2, "Staging")],
		vec![
			app(1, 1, "api"),
			stuck,
			vol(1, 1, "uploads", VolumeKind::Data),
			other,
			vol(3, 2, "staged", VolumeKind::File),
			vol(4, 1, "conf", VolumeKind::File),
			node(ResourceKind::Stack, 1, 1, "stack"),
		],
		Vec::new(),
	);
	let why = |from, to, path: &str| {
		rules::plan(
			&g,
			from,
			to,
			Some(Typed::Mount(&MountInput {
				path: path.to_owned(),
				read_only: false,
			})),
		)
		.unwrap_err()
		.0
	};
	assert!(why(a(1), v(2), "/x").contains("another server"));
	assert!(why(a(1), v(3), "/x").contains("Staging"));
	assert!(why(s(1), v(1), "/x").contains("Only apps"));
	assert!(why(a(2), v(1), "/x").contains("prevents failover"));
	assert!(why(a(1), v(4), "data").contains("absolute path"));
	assert!(why(a(1), v(4), "/a/../etc").contains("absolute path"));
	// A file volume asks nothing of the server or the failover setting.
	assert!(rules::plan(&g, a(2), v(4), None).is_ok());
}

#[test]
fn graph_two_staged_mounts_on_one_path_are_refused_with_both_named() {
	let g = graph(
		&[(1, "Production")],
		vec![
			app(1, 1, "api"),
			vol(1, 1, "uploads", VolumeKind::Data),
			vol(2, 1, "conf", VolumeKind::File),
		],
		Vec::new(),
	);
	let batch = rules::batch(
		&g,
		&[
			mount_wire(a(1), v(1), "/srv"),
			mount_wire(a(1), v(2), "/srv"),
		],
	);
	assert_eq!(batch.items.len(), 1);
	assert_eq!(
		batch.refused.unwrap().0,
		"api already mounts uploads at /srv, so conf can't go there too"
	);
	// Unlinking the staged mount takes both lines out.
	let undone = rules::batch(
		&g,
		&[
			mount_wire(a(1), v(1), "/srv"),
			Change::Unwire {
				from: a(1),
				to: v(1),
				kind: EdgeKind::Mount,
				label: "/srv".to_owned(),
			},
		],
	);
	assert!(undone.changes.is_empty());
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn graph_a_mount_is_drawn_applied_and_unlinked_keeping_the_volume(db: PgPool) {
	let f = F::new(db).await;
	let web = f.application("web", None).await;
	let volume = f
		.post(
			"volumes",
			json!({ "name": "nginx.conf", "kind": "file", "content": "x" }),
		)
		.await["id"]
		.as_i64()
		.unwrap();
	let input = MountInput {
		path: "/etc/nginx/nginx.conf".to_owned(),
		read_only: true,
	};
	wire::wire(
		&f.state,
		f.user,
		f.t(),
		f.p(),
		a(web),
		v(volume),
		Some(Typed::Mount(&input)),
	)
	.await
	.unwrap();
	let g = f.graph().await;
	assert_eq!(g.node(v(volume)).unwrap().detail, "File \u{b7} 1 B");
	let edge = g.edges.iter().find(|e| e.kind == EdgeKind::Mount).unwrap();
	assert_eq!(
		(edge.from, edge.to, edge.label.as_str(), edge.read_only),
		(a(web), v(volume), "/etc/nginx/nginx.conf", true)
	);
	wire::unwire(&f.state, f.user, f.t(), f.p(), edge)
		.await
		.unwrap();
	let g = f.graph().await;
	assert!(g.node(v(volume)).is_some(), "the volume stays");
	assert!(g.edges.is_empty());
}

// --- domains --------------------------------------------------------------------------------

#[test]
fn graph_a_drop_of_a_domain_on_an_app_moves_the_route() {
	let mut g = graph(
		&[(1, "Production")],
		vec![app(1, 1, "old"), app(2, 1, "new")],
		Vec::new(),
	);
	route_to(&mut g, 5, a(1), "example.com", "");
	let moved = Step::MoveDomain {
		domain: w(5),
		path: String::new(),
		from: a(1),
		to: a(2),
	};
	for (from, to) in [(w(5), a(2)), (a(2), w(5))] {
		assert_eq!(
			rules::plan(&g, from, to, None).unwrap().steps,
			vec![moved.clone(), Step::Redeploy { node: a(2) }]
		);
	}
	// A target that never ran has nothing to redeploy.
	g.nodes[1].status = ResourceStatus::NotDeployed;
	assert_eq!(
		rules::plan(&g, w(5), a(2), None).unwrap().steps,
		vec![moved]
	);
	// Staged, the route leads to the new application.
	let staged = rules::batch(&g, &wires(w(5), &[a(2)])).graph;
	assert_eq!(
		staged.edges_of(w(5)).map(|e| e.to).collect::<Vec<_>>(),
		[a(2)]
	);
}

#[test]
fn graph_a_domain_move_that_cannot_work_is_refused() {
	let mut far = app(3, 1, "far");
	far.server = Some(ServerId(2));
	let mut edged = app(4, 1, "edged");
	edged.edge_served = true;
	let mut g = graph(
		&[(1, "Production"), (2, "Staging")],
		vec![
			app(1, 1, "old"),
			app(2, 2, "staged"),
			far,
			edged,
			app(5, 1, "new"),
			dbn(1, 1, "main"),
		],
		Vec::new(),
	);
	route_to(&mut g, 5, a(1), "one.example.com", "");
	route_to(&mut g, 6, a(1), "two.example.com", "");
	route_to(&mut g, 6, a(5), "two.example.com", "/api");
	assert!(why(&g, w(5), a(2)).contains("Staging"));
	assert!(why(&g, w(5), a(3)).contains("another server"));
	assert!(why(&g, w(5), a(4)).contains("edge"));
	assert!(why(&g, w(5), d(1)).contains("only point at an app"));
	assert!(why(&g, w(5), a(1)).contains("already points"));
	assert!(why(&g, w(6), a(5)).contains("domain's page"));
	// Nor can a route be disconnected.
	let route = g.edges.iter().find(|e| e.from == w(5)).unwrap().clone();
	assert!(
		rules::unplan(&g, &route)
			.unwrap_err()
			.0
			.contains("has to point somewhere")
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn graph_a_moved_domain_is_served_by_the_old_app_until_the_new_one_runs(db: PgPool) {
	let f = F::new(db).await;
	let old = f.application("old", None).await;
	let new = f.application("new", None).await;
	f.deployed(old).await;
	f.deployed(new).await;
	sqlx::query("UPDATE deployments SET image_tag = 'img:1'")
		.execute(&f.db)
		.await
		.unwrap();
	f.post(
		&format!("applications/{old}/domains"),
		json!({ "hostname": "shop.example.com" }),
	)
	.await;
	let g = f.graph().await;
	let key = g
		.nodes
		.iter()
		.find(|n| n.key.kind == ResourceKind::Domain)
		.unwrap()
		.key;
	f.wire(key, a(new)).await.unwrap();

	let route = |g: &Graph| g.edges_of(key).map(|e| e.to).collect::<Vec<_>>();
	assert_eq!(route(&f.graph().await), [a(new)]);
	let served = |app: i64| {
		let db = f.db.clone();
		async move {
			crate::domains::served(&db, ApplicationId(app))
				.await
				.unwrap()
				.len()
		}
	};
	assert_eq!((served(old).await, served(new).await), (1, 1));

	// A deployment of the new one that does not carry the host releases nothing.
	let mut routing = proto::Routing {
		http_hosts: Vec::new(),
		https_hosts: Vec::new(),
		dns_hosts: Vec::new(),
		paths: Vec::new(),
		www: Vec::new(),
		https_port: None,
		access: None,
		edge_hosts: Vec::new(),
		tunnel_hosts: Vec::new(),
		request_log: false,
	};
	crate::domains::release_moved(&f.state, ApplicationId(new), &routing)
		.await
		.unwrap();
	assert_eq!(served(old).await, 1);

	let before = count(&f.db, "deployments").await;
	routing.https_hosts.push("shop.example.com".to_owned());
	crate::domains::release_moved(&f.state, ApplicationId(new), &routing)
		.await
		.unwrap();
	assert_eq!((served(old).await, served(new).await), (0, 1));
	assert_eq!(
		count(&f.db, "deployments").await,
		before + 1,
		"old redeploys"
	);
}

fn x(id: i64) -> NodeKey {
	NodeKey::new(ResourceKind::External, id)
}

/// An external resource with the variables `keys`.
fn ext(id: i64, environment: i64, name: &str, keys: &[&str]) -> Node {
	let mut n = node(ResourceKind::External, id, environment, name);
	n.server = None;
	n.nets = Vec::new();
	n.external = Some(ExternalData {
		keys: keys.iter().map(|k| (*k).to_owned()).collect(),
	});
	n
}

fn billing() -> Graph {
	let mut web = app(1, 1, "web");
	web.env_keys = vec!["PGHOST".to_owned()];
	graph(
		&[(1, "Production"), (2, "Staging")],
		vec![
			web,
			app(2, 1, "worker"),
			ext(1, 1, "billing-db", &["PGHOST", "PGPASSWORD"]),
			ext(2, 2, "staging-db", &["PGHOST"]),
			vol(1, 1, "uploads", VolumeKind::File),
			node(ResourceKind::Model, 1, 1, "qwen"),
		],
		Vec::new(),
	)
}

fn picked(prefix: &str, vars: &[(&str, &str)]) -> ExternalInput {
	ExternalInput {
		prefix: prefix.to_owned(),
		vars: vars
			.iter()
			.map(|(key, name)| VarPick {
				key: (*key).to_owned(),
				name: (*name).to_owned(),
			})
			.collect(),
	}
}

fn set_from(node: NodeKey, name: &str, var: &str) -> Step {
	Step::SetVariable {
		node,
		key: name.to_owned(),
		from: Some(var.to_owned()),
	}
}

#[test]
fn graph_external_wire_sets_each_variable_and_redeploys_either_way_round() {
	let g = billing();
	let expected = vec![
		set_from(a(2), "PGHOST", "PGHOST"),
		set_from(a(2), "PGPASSWORD", "PGPASSWORD"),
		Step::Redeploy { node: a(2) },
	];
	assert_eq!(rules::plan(&g, a(2), x(1), None).unwrap().steps, expected);
	assert_eq!(rules::plan(&g, x(1), a(2), None).unwrap().steps, expected);
	let needs = rules::plan(&g, a(2), x(1), None).unwrap().needs();
	for need in [
		(Action::Update, Resource::Application),
		(Action::Read, Resource::ExternalResource),
		(Action::Create, Resource::Deployment),
		(Action::Create, Resource::EnvVar),
	] {
		assert!(needs.contains(&need), "{need:?}");
	}
}

#[test]
fn graph_external_wire_is_refused_with_its_reason() {
	let g = billing();
	assert_eq!(
		why(&g, a(1), x(2)),
		"staging-db is in Staging. Wiring stays inside one environment"
	);
	for other in [m(1), v(1)] {
		assert_eq!(
			why(&g, other, x(1)),
			"Only apps and stacks can use an external resource"
		);
	}
	// `web` has a PGHOST of its own: nothing overwrites it.
	let refused = |input: Option<&ExternalInput>| {
		rules::plan(&g, a(1), x(1), input.map(Typed::Vars))
			.unwrap_err()
			.0
	};
	assert_eq!(
		refused(None),
		"web already has a variable PGHOST. Rename it or set a prefix"
	);
	assert_eq!(
		refused(Some(&picked("", &[("NOPE", "NOPE")]))),
		"billing-db has no variable NOPE"
	);
	assert_eq!(
		refused(Some(&picked("", &[]))),
		"Pick at least one variable"
	);
	let twice = picked("", &[("PGHOST", "A"), ("PGPASSWORD", "A")]);
	assert_eq!(refused(Some(&twice)), "A is picked twice");
	let prefixed = picked("BILLING_", &[("PGHOST", "PGHOST")]);
	assert_eq!(
		rules::plan(&g, a(1), x(1), Some(Typed::Vars(&prefixed)))
			.unwrap()
			.steps[0],
		set_from(a(1), "BILLING_PGHOST", "PGHOST")
	);
}

#[test]
fn graph_external_link_is_one_edge_and_its_unlink_removes_only_its_variables() {
	let g = billing();
	let wire = |from: NodeKey, to: NodeKey| Change::Wire {
		pooled: false,
		from,
		to,
		mount: None,
		vars: None,
	};
	let batch = rules::batch(&g, &[wire(a(2), x(1))]);
	let edges: Vec<(&NodeKey, &str)> = batch
		.graph
		.edges
		.iter()
		.map(|e| (&e.to, e.label.as_str()))
		.collect();
	assert_eq!(edges, [(&x(1), "PGHOST +1")]);
	// A second wire of the same pair cannot overwrite the first.
	let again = rules::batch(&g, &[wire(a(2), x(1)), wire(a(2), x(1))]);
	assert_eq!(
		again.refused.unwrap().0,
		"worker is already connected to billing-db"
	);

	let mut linked = batch.graph.clone();
	let at = linked.nodes.iter().position(|n| n.key == a(2)).unwrap();
	linked.nodes[at].env_keys.push("OTHER".to_owned());
	let plan = rules::unplan(&linked, &linked.edges[0].clone()).unwrap();
	assert_eq!(
		plan.steps,
		[
			Step::RemoveVariable {
				node: a(2),
				key: "PGHOST".to_owned()
			},
			Step::RemoveVariable {
				node: a(2),
				key: "PGPASSWORD".to_owned()
			},
			Step::Redeploy { node: a(2) },
		]
	);
	// Unlinking what was only staged drops it from the list.
	let unwire = Change::Unwire {
		from: a(2),
		to: x(1),
		kind: EdgeKind::Variable,
		label: "PGHOST +1".to_owned(),
	};
	assert!(
		rules::batch(&g, &[wire(a(2), x(1)), unwire])
			.changes
			.is_empty()
	);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn graph_external_wire_writes_references_into_apps_and_stacks(db: PgPool) {
	let f = F::new(db).await;
	let web = f.application("web", None).await;
	f.set(web, "OWN", "kept").await;
	let billing = f
		.post(
			"external-resources",
			json!({ "name": "billing db.eu", "preset": "postgres",
				"variables": [{ "key": "PGHOST", "value": "h" }, { "key": "PGPORT", "value": "1" }] }),
		)
		.await["id"]
		.as_i64()
		.unwrap();
	let stack = f
		.post(
			"stacks",
			json!({ "name": "st", "slug": "st", "server_id": f.server,
				"compose_yaml": "services:\n  a:\n    image: nginx\n" }),
		)
		.await["id"]
		.as_i64()
		.unwrap();

	f.wire(a(web), x(billing)).await.unwrap();
	f.wire(s(stack), x(billing)).await.unwrap();
	assert_eq!(f.value("PGHOST").await, "${{ext.billing db.eu.PGHOST}}");
	let g = f.graph().await;
	let links: Vec<(NodeKey, &str)> = g
		.edges
		.iter()
		.filter(|e| e.to == x(billing))
		.map(|e| (e.from, e.label.as_str()))
		.collect();
	assert_eq!(links, [(a(web), "PGHOST +1"), (s(stack), "PGHOST +1")]);

	for consumer in [a(web), s(stack)] {
		let edge = rules::named_edge(consumer, x(billing), EdgeKind::Variable, "PGHOST +1");
		wire::unwire(&f.state, f.user, f.t(), f.p(), &edge)
			.await
			.unwrap();
	}
	let left: Vec<String> = sqlx::query_scalar("SELECT key::TEXT FROM env_vars")
		.fetch_all(&f.db)
		.await
		.unwrap();
	assert_eq!(left, ["OWN"]);
	assert!(f.graph().await.edges.iter().all(|e| e.to != x(billing)));
	let audit: Vec<String> = sqlx::query_scalar(
		"SELECT action::TEXT FROM audit_events WHERE action LIKE 'external.%link' ORDER BY action",
	)
	.fetch_all(&f.db)
	.await
	.unwrap();
	assert_eq!(
		audit,
		[
			"external.link",
			"external.link",
			"external.unlink",
			"external.unlink"
		]
	);

	// Without the names in use, a wire into a stack could take one and overwrite its value.
	let role = member_role(&f.db, f.team, "alice").await;
	revoke_permission(&f.db, role, "read", "env_var").await;
	let err = f.wire(s(stack), x(billing)).await.unwrap_err();
	assert!(matches!(err, ServerError::Forbidden), "{err:?}");
}

#[test]
fn graph_rules_a_wire_takes_the_pooled_url_only_of_a_pooled_database() {
	let mut g = storefront();
	let refused = rules::plan(&g, a(1), d(2), Some(Typed::Pooled)).unwrap_err();
	assert!(
		refused.0.contains("Connection pooling is off for"),
		"{}",
		refused.0
	);
	let at = g.nodes.iter().position(|n| n.key == d(2)).unwrap();
	g.nodes[at].pooled = true;
	let sets = |typed| {
		rules::plan(&g, a(1), d(2), typed)
			.unwrap()
			.steps
			.into_iter()
			.find_map(|s| match s {
				Step::SetVariable { from, .. } => Some(from),
				_ => None,
			})
			.unwrap()
	};
	assert_eq!(sets(Some(Typed::Pooled)).as_deref(), Some("pooled_url"));
	assert_eq!(sets(None), None);
}
