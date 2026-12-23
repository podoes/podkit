//! The canvas layout: where every node, frame and link goes, computed on the server so the
//! client never measures anything. Deterministic: the same graph gives the same pixels, and
//! a status change moves nothing.
//!
//! Columns are roles, from left to right: the domains that lead in, the applications and
//! stacks, the databases and volumes, the models. A column taller than [`column_rows`] continues in the
//! next one over, so an environment is wider than it is tall however much it holds. Inside a
//! column the connected resources come first, each level with what uses it where there is
//! room, and the unconnected ones follow in the order they were made, so adding one moves
//! nothing else. Rows are banded per network, and a network frame is the bounding box of its
//! band: bands share a height only where their columns do not meet, so a frame can never
//! overlap a node that is not in it. Resources on no network fill what is left, column by
//! column.
//!
//! A node the team placed ([`Graph::placed`]) stays where it was put. The others keep the
//! computed place unless a placed node covers it, and then step down their column to the first
//! free one. A network frame with a moved member is the bounding box of its members, and may
//! overlap other nodes.

use std::collections::{HashMap, HashSet};

use super::{DomainNode, Graph, NetRef, Node, NodeKey};
use crate::ids::EnvironmentId;
use crate::projects::overview::ResourceKind;

/// Node size, at zoom 1.
pub const NODE_W: i32 = 208;
pub const NODE_H: i32 = 92;
const ROW_GAP: i32 = 16;
/// Between two columns; the link label sits in it.
pub const COL_GAP: i32 = 96;
const ENV_PAD: i32 = 16;
const NET_PAD: i32 = 14;
const ENV_HEAD: i32 = 44;
const NET_HEAD: i32 = 30;
const BAND_GAP: i32 = 20;
const ENV_GAP: i32 = 28;
/// Environments side by side that need more than this would have to be zoomed far out on a
/// desktop screen: stack them instead.
const SIDE_BY_SIDE_MAX: i32 = 1600;
/// The grid placed nodes sit on, and the bounds of a place within its environment's frame:
/// inside the padding, under the title, and no further than any real project needs.
pub const SNAP: i32 = 8;
pub const MIN_PLACE_X: i32 = ENV_PAD;
pub const MIN_PLACE_Y: i32 = (ENV_HEAD / SNAP + 1) * SNAP;
pub const MAX_PLACE: i32 = 10_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rect {
	pub x: i32,
	pub y: i32,
	pub w: i32,
	pub h: i32,
}

#[cfg(test)]
impl Rect {
	#[must_use]
	pub fn overlaps(&self, other: &Self) -> bool {
		self.x < other.x + other.w
			&& other.x < self.x + self.w
			&& self.y < other.y + other.h
			&& other.y < self.y + self.h
	}

	#[must_use]
	pub fn contains(&self, other: &Self) -> bool {
		self.x <= other.x
			&& self.y <= other.y
			&& other.x + other.w <= self.x + self.w
			&& other.y + other.h <= self.y + self.h
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvFrame {
	pub env: EnvironmentId,
	pub rect: Rect,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetFrame {
	pub env: EnvironmentId,
	pub net: NetRef,
	pub rect: Rect,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EdgeGeom {
	/// The SVG path, from the consumer's out handle to the provider's in handle.
	pub d: String,
	/// Where the label sits.
	pub mid: (i32, i32),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Layout {
	pub width: i32,
	pub height: i32,
	pub envs: Vec<EnvFrame>,
	pub nets: Vec<NetFrame>,
	pub pos: HashMap<NodeKey, (i32, i32)>,
	/// One per edge of the graph, in the graph's order.
	pub edges: Vec<EdgeGeom>,
	/// Where each domain goes, by its id.
	pub domains: HashMap<i64, (i32, i32)>,
	/// The line from each domain to its application, in the graph's order.
	pub routes: Vec<EdgeGeom>,
}

#[cfg(test)]
impl Layout {
	#[must_use]
	pub fn rect_of(&self, key: NodeKey) -> Option<Rect> {
		self.pos.get(&key).map(|&(x, y)| Rect {
			x,
			y,
			w: NODE_W,
			h: NODE_H,
		})
	}
}

/// One environment laid out around its own origin.
struct Local {
	env: EnvironmentId,
	/// The width without the placed nodes.
	computed_w: i32,
	w: i32,
	h: i32,
	pos: Vec<(NodeKey, i32, i32)>,
	domains: Vec<(i64, i32, i32)>,
	nets: Vec<(NetRef, Rect)>,
}

/// The roles that have a column of their own, after the domains'.
const ROLES: usize = 3;

const fn role(kind: ResourceKind) -> usize {
	match kind {
		ResourceKind::Application | ResourceKind::Stack => 0,
		ResourceKind::Database | ResourceKind::Volume => 1,
		ResourceKind::Model => 2,
	}
}

/// How many nodes a column holds before it continues beside itself. In steps, so that one
/// more resource does not move the others.
const fn column_rows(total: usize) -> usize {
	match total {
		0..=20 => 6,
		21..=40 => 8,
		41..=70 => 10,
		_ => 13,
	}
}

/// The nodes of one band, each with its column within its role and its row.
type Slots = HashMap<NodeKey, (usize, usize)>;

/// Gives every member of a band its place. Applications go first, so what they use can line
/// up with them.
fn place(graph: &Graph, members: &[&Node], rows: usize) -> Slots {
	let linked = |k: NodeKey| {
		graph.edges.iter().any(|e| e.from == k || e.to == k)
			|| graph.domains.iter().any(|d| d.app == k)
	};
	let mut slots = Slots::new();
	for r in 0..ROLES {
		let mut column: Vec<(bool, usize, NodeKey)> = members
			.iter()
			.filter(|n| role(n.key.kind) == r)
			.map(|n| {
				// The mean row of its consumers in this band.
				let near: Vec<usize> = graph
					.edges
					.iter()
					.filter(|e| e.to == n.key && e.from != n.key)
					.filter_map(|e| slots.get(&e.from).map(|&(_, row)| row))
					.collect();
				let wanted = near.iter().sum::<usize>() / near.len().max(1);
				(!linked(n.key), wanted, n.key)
			})
			.collect();
		// Connected first, in the order of what they hang from; then the rest by age, so a
		// new resource is added at the end.
		column.sort_by_key(|&(loose, wanted, key)| {
			(loose, if loose { 0 } else { wanted }, key.id, key.kind)
		});
		let mut next = 0;
		for (loose, wanted, key) in column {
			let slot = if !loose && wanted > next && wanted < rows {
				wanted
			} else {
				next
			};
			slots.insert(key, (slot / rows, slot % rows));
			// An application with two domains leaves room beside itself for both.
			next = slot + graph.domains.iter().filter(|d| d.app == key).count().max(1);
		}
	}
	slots
}

/// The domains of one band's applications, each on its application's row or the next free one.
fn domain_rows(domains: &[&DomainNode], slots: &Slots) -> Vec<(i64, usize)> {
	let mut wanted: Vec<(usize, i64)> = domains
		.iter()
		.filter_map(|d| slots.get(&d.app).map(|&(_, row)| (row, d.id)))
		.collect();
	wanted.sort_unstable();
	let mut free = 0;
	wanted
		.into_iter()
		.map(|(row, id)| {
			let row = row.max(free);
			free = row + 1;
			(id, row)
		})
		.collect()
}

fn x_of(col: usize) -> i32 {
	ENV_PAD + NET_PAD + n32(col) * (NODE_W + COL_GAP)
}

/// One environment being filled, band by band.
struct Sheet {
	/// How far down each column is taken.
	taken: Vec<i32>,
	/// The first column of the applications, right of the domains'.
	apps: usize,
	pos: Vec<(NodeKey, i32, i32)>,
	domains: Vec<(i64, i32, i32)>,
	nets: Vec<(NetRef, Rect)>,
}

const STEP: i32 = NODE_H + ROW_GAP;

impl Sheet {
	/// A network's band: its members keep their rows together under the frame's title, as
	/// high as the columns the frame spans are free. `members` are column, row and key.
	fn framed(
		&mut self,
		net: &NetRef,
		members: &[(usize, usize, NodeKey)],
		routes: &[(i64, usize)],
	) {
		let cmin = members.iter().map(|m| m.0).min().unwrap_or(0);
		let cmax = members.iter().map(|m| m.0).max().unwrap_or(0);
		// The frame spans these columns, and its domains stand in the first.
		let mut covers: Vec<usize> = (cmin..=cmax).collect();
		if !routes.is_empty() {
			covers.push(0);
		}
		let y = covers
			.iter()
			.map(|&c| self.taken[c])
			.max()
			.unwrap_or(ENV_HEAD);
		let row_y = |row: usize| y + NET_HEAD + n32(row) * STEP;
		let mut used = 0;
		for &(col, row, key) in members {
			used = used.max(row + 1);
			self.pos.push((key, x_of(col), row_y(row)));
		}
		for &(id, row) in routes {
			used = used.max(row + 1);
			self.domains.push((id, x_of(0), row_y(row)));
		}
		let h = NET_HEAD + n32(used) * STEP - ROW_GAP + NET_PAD;
		self.nets.push((
			net.clone(),
			Rect {
				x: x_of(cmin) - NET_PAD,
				y,
				w: n32(cmax - cmin) * (NODE_W + COL_GAP) + NODE_W + 2 * NET_PAD,
				h,
			},
		));
		for c in covers {
			self.taken[c] = y + h + BAND_GAP;
		}
	}

	/// The resources on no network fill each column from where it is free, except that the
	/// domains and the applications they lead to start level with each other.
	fn loose(&mut self, members: &[(usize, usize, NodeKey)], routes: &[(i64, usize)]) {
		let apps = self.apps;
		let level = (!routes.is_empty()).then(|| self.taken[0].max(self.taken[apps]));
		let top: Vec<i32> = (0..self.taken.len())
			.map(|c| match level {
				Some(level) if c == 0 || c == apps => level,
				_ => self.taken[c],
			})
			.collect();
		for &(col, row, key) in members {
			let y = top[col] + n32(row) * STEP;
			self.taken[col] = self.taken[col].max(y + STEP);
			self.pos.push((key, x_of(col), y));
		}
		for &(id, row) in routes {
			let y = top[0] + n32(row) * STEP;
			self.taken[0] = self.taken[0].max(y + STEP);
			self.domains.push((id, x_of(0), y));
		}
	}
}

fn local(graph: &Graph, env: EnvironmentId) -> Local {
	let nodes: Vec<&Node> = graph
		.nodes
		.iter()
		.filter(|n| n.environment == env)
		.collect();
	let domains: Vec<&DomainNode> = graph
		.domains
		.iter()
		.filter(|d| nodes.iter().any(|n| n.key == d.app))
		.collect();
	let rows = column_rows(nodes.len());

	// Bands: one per network by name, then the resources on no network.
	let mut named: Vec<&NetRef> = nodes.iter().filter_map(|n| n.frame_net()).collect();
	named.sort_by(|a, b| (&a.label, a.id.0).cmp(&(&b.label, b.id.0)));
	named.dedup_by_key(|n| n.id);
	let bands = named.into_iter().map(Some).chain([None]);

	let placed: Vec<(Option<&NetRef>, Vec<&Node>, Slots)> = bands
		.filter_map(|band| {
			let members: Vec<&Node> = nodes
				.iter()
				.copied()
				.filter(|n| n.frame_net().map(|f| f.id) == band.map(|b| b.id))
				.collect();
			let slots = place(graph, &members, rows);
			(!members.is_empty()).then_some((band, members, slots))
		})
		.collect();

	// Each role is as wide as its widest band; a role nobody has takes no column.
	let lead = usize::from(!domains.is_empty());
	let mut widths = [0usize; ROLES];
	for (_, members, slots) in &placed {
		for n in members {
			let r = role(n.key.kind);
			widths[r] = widths[r].max(slots[&n.key].0 + 1);
		}
	}
	let start = |r: usize| lead + widths[..r].iter().sum::<usize>();
	let ncols = start(ROLES).max(1);
	let mut sheet = Sheet {
		taken: vec![ENV_HEAD; ncols],
		apps: start(0),
		pos: Vec::new(),
		domains: Vec::new(),
		nets: Vec::new(),
	};
	for (band, members, slots) in &placed {
		let members: Vec<(usize, usize, NodeKey)> = members
			.iter()
			.map(|n| {
				let (sub, row) = slots[&n.key];
				(start(role(n.key.kind)) + sub, row, n.key)
			})
			.collect();
		let routes = domain_rows(&domains, slots);
		match band {
			Some(net) => sheet.framed(net, &members, &routes),
			None => sheet.loose(&members, &routes),
		}
	}
	// Every column ends with the gap that would separate it from what came next.
	let bottom = sheet.taken.iter().copied().max().unwrap_or(ENV_HEAD);
	let computed_w = 2 * (ENV_PAD + NET_PAD) + n32(ncols) * (NODE_W + COL_GAP) - COL_GAP;
	let mut out = Local {
		env,
		computed_w,
		w: computed_w,
		h: (bottom - ROW_GAP + ENV_PAD).max(ENV_HEAD + NODE_H + ENV_PAD),
		pos: sheet.pos,
		domains: sheet.domains,
		nets: sheet.nets,
	};
	settle(&graph.placed, &nodes, &mut out);
	out
}

/// Moves the placed nodes to their places, the nodes they cover out of the way, and grows the
/// frames to hold them. Without a placed node nothing changes.
fn settle(placed: &HashMap<NodeKey, (i32, i32)>, nodes: &[&Node], local: &mut Local) {
	let mut taken: Vec<(i32, i32)> = Vec::new();
	let mut moved = HashSet::new();
	for (key, x, y) in &mut local.pos {
		if let Some(&at) = placed.get(key) {
			(*x, *y) = at;
			taken.push(at);
			moved.insert(*key);
		}
	}
	if moved.is_empty() {
		return;
	}
	let free = |taken: &[(i32, i32)], x: i32, y: i32| {
		!taken
			.iter()
			.any(|&(a, b)| (a - x).abs() < NODE_W && (b - y).abs() < NODE_H)
	};
	// Those nothing landed on stay put, so they are taken before anyone steps down.
	let fixed = taken.clone();
	let mut covered = Vec::new();
	let spots = local
		.pos
		.iter_mut()
		.filter(|(key, ..)| !placed.contains_key(key))
		.map(|(key, x, y)| (Some(*key), x, y))
		.chain(local.domains.iter_mut().map(|(_, x, y)| (None, x, y)));
	for (key, x, y) in spots {
		if free(&fixed, *x, *y) {
			taken.push((*x, *y));
		} else {
			covered.push((key, x, y));
		}
	}
	for (key, x, y) in covered {
		while !free(&taken, *x, *y) {
			*y += STEP;
		}
		taken.push((*x, *y));
		moved.extend(key);
	}

	for (key, x, y) in &local.pos {
		if moved.contains(key) {
			local.w = local.w.max(x + NODE_W + NET_PAD + ENV_PAD);
			local.h = local.h.max(y + NODE_H + ENV_PAD);
		}
	}
	for (_, x, y) in &local.domains {
		local.w = local.w.max(x + NODE_W + NET_PAD + ENV_PAD);
		local.h = local.h.max(y + NODE_H + ENV_PAD);
	}
	for (net, rect) in &mut local.nets {
		let members: HashSet<NodeKey> = nodes
			.iter()
			.filter(|n| n.frame_net().is_some_and(|f| f.id == net.id))
			.map(|n| n.key)
			.collect();
		if members.is_disjoint(&moved) {
			continue;
		}
		let at = || {
			local
				.pos
				.iter()
				.filter(|(key, ..)| members.contains(key))
				.map(|&(_, x, y)| (x, y))
		};
		let (Some(left), Some(top)) = (at().map(|p| p.0).min(), at().map(|p| p.1).min()) else {
			continue;
		};
		let right = at().map(|p| p.0).max().unwrap_or(left) + NODE_W;
		let bottom = at().map(|p| p.1).max().unwrap_or(top) + NODE_H;
		*rect = Rect {
			x: left - NET_PAD,
			y: top - NET_HEAD,
			w: right - left + 2 * NET_PAD,
			h: bottom - top + NET_HEAD + NET_PAD,
		};
		local.w = local.w.max(rect.x + rect.w + ENV_PAD);
		local.h = local.h.max(rect.y + rect.h + ENV_PAD);
	}
}

/// The path from `from` to `to`. Left to right it leaves the out handle and enters the in
/// handle; a link back to the left mirrors that, and one inside a column loops out to the
/// right so it does not cross the nodes between.
#[must_use]
pub fn route(from: (i32, i32), to: (i32, i32)) -> EdgeGeom {
	let (y0, y1) = (from.1 + NODE_H / 2, to.1 + NODE_H / 2);
	if from.0 == to.0 {
		let x = from.0 + NODE_W;
		let out = x + COL_GAP / 2;
		return EdgeGeom {
			d: format!("M{x} {y0}C{out} {y0} {out} {y1} {x} {y1}"),
			mid: (x + COL_GAP * 3 / 8, i32::midpoint(y0, y1)),
		};
	}
	let (x0, x1, dir) = if from.0 < to.0 {
		(from.0 + NODE_W, to.0, 1)
	} else {
		(from.0, to.0 + NODE_W, -1)
	};
	let d = if y0 == y1 {
		format!("M{x0} {y0}L{x1} {y1}")
	} else {
		let dx = dir * 40.max((x1 - x0).abs() / 2);
		format!("M{x0} {y0}C{} {y0} {} {y1} {x1} {y1}", x0 + dx, x1 - dx)
	};
	EdgeGeom {
		d,
		mid: (i32::midpoint(x0, x1), i32::midpoint(y0, y1)),
	}
}

/// Lays out `graph`.
#[must_use]
pub fn layout(graph: &Graph) -> Layout {
	let locals: Vec<Local> = graph
		.environments
		.iter()
		.map(|e| local(graph, e.id))
		.filter(|l| !l.pos.is_empty())
		.collect();
	// Judged on the computed widths, so dragging a node never rearranges the environments.
	let total: i32 =
		locals.iter().map(|l| l.computed_w).sum::<i32>() + ENV_GAP * (n32(locals.len()) - 1).max(0);
	let stacked = total > SIDE_BY_SIDE_MAX;

	let mut out = Layout::default();
	let (mut ox, mut oy) = (0, 0);
	for l in &locals {
		out.envs.push(EnvFrame {
			env: l.env,
			rect: Rect {
				x: ox,
				y: oy,
				w: l.w,
				h: l.h,
			},
		});
		for (key, x, y) in &l.pos {
			out.pos.insert(*key, (ox + x, oy + y));
		}
		for (id, x, y) in &l.domains {
			out.domains.insert(*id, (ox + x, oy + y));
		}
		for (net, r) in &l.nets {
			out.nets.push(NetFrame {
				env: l.env,
				net: net.clone(),
				rect: Rect {
					x: ox + r.x,
					y: oy + r.y,
					w: r.w,
					h: r.h,
				},
			});
		}
		out.width = out.width.max(ox + l.w);
		out.height = out.height.max(oy + l.h);
		if stacked {
			oy += l.h + ENV_GAP;
		} else {
			ox += l.w + ENV_GAP;
		}
	}
	out.edges = graph
		.edges
		.iter()
		.map(|e| match (out.pos.get(&e.from), out.pos.get(&e.to)) {
			(Some(&a), Some(&b)) => route(a, b),
			_ => EdgeGeom {
				d: String::new(),
				mid: (0, 0),
			},
		})
		.collect();
	// Two links between the same pair share a path: their labels stand under each other.
	let mut seen: HashMap<(NodeKey, NodeKey), i32> = HashMap::new();
	for (e, geom) in graph.edges.iter().zip(&mut out.edges) {
		let n = seen.entry((e.from, e.to)).or_insert(0);
		geom.mid.1 += *n * 24;
		*n += 1;
	}
	out.routes = graph
		.domains
		.iter()
		.map(|d| match (out.domains.get(&d.id), out.pos.get(&d.app)) {
			(Some(&a), Some(&b)) => route(a, b),
			_ => EdgeGeom {
				d: String::new(),
				mid: (0, 0),
			},
		})
		.collect();
	out
}

fn n32(n: usize) -> i32 {
	i32::try_from(n).unwrap_or(i32::MAX)
}
