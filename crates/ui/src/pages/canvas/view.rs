//! The canvas, drawn: the world (frames, links, nodes), the list view, the toolbar and the
//! popover shells. Everything here is a pure function of the graph and its layout, so the
//! page, the status poll and the post-wire patch draw the same markup.
//!
//! Every name, label and variable goes through maud, which escapes it; nothing user-made is
//! ever `PreEscaped`. A secret is never here: the graph holds the names of env vars only.

use chadcn::{Attributes, Icon, Id, Label};
use chadcn_components::button::{Button, IconButton, Size, Variant};
use chadcn_components::dialog::Dialog;
use chadcn_components::icon as icons;
use maud::{Markup, Render, html};

use super::batch;
use crate::components::{LogoSize, Priority, Tone, badge, glyph, icon, image_logo, kbd, table};
use crate::pages::apps::app_url;
use crate::pages::projects::cards::{in_flight, resource_logo, status_badge, status_data};
use crate::sse::js_string;
use podkit_core::auth::permission::Action;
use podkit_core::ids::{ApplicationId, ProjectId, TeamId};
use podkit_core::projects::graph::layout::{COL_GAP, Layout, route};
use podkit_core::projects::graph::{Edge, EdgeKind, Graph, Node, NodeKey, rules};
use podkit_core::projects::overview::ResourceKind;

/// What drawing needs besides the graph.
pub struct Cx<'a> {
	pub team: TeamId,
	pub graph: &'a Graph,
	pub layout: &'a Layout,
	/// The caller may change what is wired: handles, Connect and Unlink are drawn.
	pub can_wire: bool,
	/// The caller may place nodes: they drag, and Tidy is drawn.
	pub can_move: bool,
	/// The staged changes, worked out on the whole project.
	pub batch: Option<&'a rules::Batch>,
}

/// Whether a link exists, or a staged change makes or removes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
	Live,
	Added,
	Removed,
}

impl Mark {
	const fn slug(self) -> Option<&'static str> {
		match self {
			Self::Live => None,
			Self::Added => Some("add"),
			Self::Removed => Some("remove"),
		}
	}
}

impl<'a> Cx<'a> {
	/// The project once the staged changes are applied: what may still be wired.
	pub fn next(&self) -> &'a Graph {
		self.batch.map_or(self.graph, |b| &b.graph)
	}

	/// The links in view, then the ones the staged changes would add between them.
	pub fn links(&self) -> Vec<(&'a Edge, Mark)> {
		let next = self.next();
		let mut out: Vec<(&Edge, Mark)> = self
			.graph
			.edges
			.iter()
			.map(|e| {
				let kept = next.edges.contains(e);
				(e, if kept { Mark::Live } else { Mark::Removed })
			})
			.collect();
		if self.batch.is_some() {
			out.extend(
				next.edges
					.iter()
					.filter(|e| {
						!self.graph.edges.contains(e)
							&& self.graph.node(e.from).is_some()
							&& self.graph.node(e.to).is_some()
					})
					.map(|e| (e, Mark::Added)),
			);
		}
		out
	}

	fn targets(&self, key: NodeKey) -> Vec<NodeKey> {
		let next = self.next();
		next.node(key)
			.map_or_else(Vec::new, |n| rules::targets(next, n))
	}

	fn project(&self) -> ProjectId {
		self.graph.project.id
	}

	/// The page of the resource.
	pub fn node_href(&self, key: NodeKey) -> String {
		let base = format!("/teams/{}/projects/{}", self.team, self.project());
		match key.kind {
			ResourceKind::Application => app_url(self.team, self.project(), ApplicationId(key.id)),
			ResourceKind::Database => format!("{base}/databases/{}", key.id),
			ResourceKind::Model => format!("{base}/models/{}", key.id),
			ResourceKind::Stack => format!("{base}/stacks/{}", key.id),
			ResourceKind::Volume => format!("{base}/volumes/{}", key.id),
			ResourceKind::External => format!("{base}/external/{}", key.id),
			ResourceKind::Bucket => format!("{base}/buckets/{}", key.id),
			// The page of the domain, under the application of the route that names it.
			ResourceKind::Domain => self
				.graph
				.node(key)
				.and_then(|n| n.domain.as_ref())
				.map_or_else(String::new, |d| match d.app.kind {
					// A bucket's domain is set on the bucket's page.
					ResourceKind::Bucket => self.node_href(d.app),
					_ => format!("{}/domains/{}", self.node_href(d.app), key.id),
				}),
		}
	}

	fn env_href(&self, slug: &str) -> String {
		format!("/teams/{}/projects/{}/{slug}", self.team, self.project())
	}

	/// Where "open" goes for a link: the variables of the consumer, the model, the networks.
	fn edge_href(&self, e: &podkit_core::projects::graph::Edge) -> String {
		match e.kind {
			EdgeKind::Variable => format!("{}/env", self.node_href(e.from)),
			EdgeKind::Gateway | EdgeKind::Mount => self.node_href(e.to),
			EdgeKind::Route => self.node_href(e.from),
			EdgeKind::Network => self
				.graph
				.node(e.from)
				.and_then(|n| n.server)
				.map_or_else(String::new, |server| {
					format!("/teams/{}/servers/{server}/networks", self.team)
				}),
		}
	}

	pub fn url(&self, tail: &str) -> String {
		format!(
			"/teams/{}/projects/{}/canvas{tail}",
			self.team,
			self.project()
		)
	}
}

/// The canvas's own drawings that sit on chadcn's buttons.
const PLUG: Icon = Icon::new(
	r#"<path d="M12 22v-5" /><path d="M9 8V2" /><path d="M15 8V2" /><path d="M18 8v5a4 4 0 0 1-4 4h-4a4 4 0 0 1-4-4V8Z"/>"#,
);
const ZOOM_LESS: Icon =
	Icon::new(r#"<circle cx="11" cy="11" r="8" /><path d="m21 21-4.3-4.3" /><path d="M8 11h6"/>"#);
const ZOOM_FOCUS: Icon = Icon::new(
	r#"<circle cx="11" cy="11" r="8" /><path d="m21 21-4.3-4.3" /><path d="M11 8v6" /><path d="M8 11h6"/>"#,
);
const FIT: Icon = Icon::new(
	r#"<path d="M8 3H5a2 2 0 0 0-2 2v3" /><path d="M21 8V5a2 2 0 0 0-2-2h-3" /><path d="M3 16v3a2 2 0 0 0 2 2h3" /><path d="M16 21h3a2 2 0 0 0 2-2v-3"/>"#,
);

/// The inline symbols the canvas needs beyond the shared sprite.
pub fn sprite() -> Markup {
	html! {
		svg width="0" height="0" style="position:absolute" aria-hidden="true" focusable="false" {
			defs {
				symbol id="cv-arrow" viewBox="0 0 24 24" { path d="M5 12h14" {} path d="m12 5 7 7-7 7" {} }
				symbol id="cv-list" viewBox="0 0 24 24" { path d="M3 12h.01" {} path d="M3 18h.01" {} path d="M3 6h.01" {} path d="M8 12h13" {} path d="M8 18h13" {} path d="M8 6h13" {} }
				symbol id="cv-plug" viewBox="0 0 24 24" { path d="M12 22v-5" {} path d="M9 8V2" {} path d="M15 8V2" {} path d="M18 8v5a4 4 0 0 1-4 4h-4a4 4 0 0 1-4-4V8Z" {} }
				symbol id="cv-ban" viewBox="0 0 24 24" { circle cx="12" cy="12" r="10" {} path d="m4.9 4.9 14.2 14.2" {} }
				symbol id="cv-unlink" viewBox="0 0 24 24" { path d="m18.84 12.25 1.72-1.71h-.02a5.004 5.004 0 0 0-.12-7.07 5.006 5.006 0 0 0-6.95 0l-1.72 1.71" {} path d="m5.17 11.75-1.71 1.71a5.004 5.004 0 0 0 .12 7.07 5.006 5.006 0 0 0 6.95 0l1.71-1.71" {} path d="M8 2v3" {} path d="M2 8h3" {} path d="M16 19v3" {} path d="M19 16h3" {} }
			}
		}
	}
}

/// A symbol of [`sprite`].
pub fn cv_icon(name: &str) -> Markup {
	html! {
		svg class="ui-icon" aria-hidden="true" focusable="false" { use href={ "#cv-" (name) } {} }
	}
}

fn node_logo(n: &Node) -> Markup {
	if n.domain.is_some() {
		return icon("globe");
	}
	// Only the custom preset has no mark of its own.
	if n.external.is_some() && n.mark.is_none() {
		return icon("cloud");
	}
	if let Some(volume) = &n.volume {
		return icon(crate::pages::backups::volume_kind(volume.kind, volume.source.is_some()).1);
	}
	match &n.logo_url {
		Some(url) => image_logo(url, LogoSize::Sm, Priority::Normal),
		None => resource_logo(n.mark, &n.name, LogoSize::Sm),
	}
}

/// `1 critical finding`, for a screen reader.
fn scan_words(n: &Node) -> Option<String> {
	n.scan.map(|s| {
		format!(
			"{} {} scan finding{}",
			s.count,
			s.level.slug(),
			if s.count == 1 { "" } else { "s" }
		)
	})
}

fn scan_badge(n: &Node) -> Markup {
	html! {
		@if let Some(scan) = n.scan {
			span class="ui-sev ui-cv-sev" data-sev=(scan.level.slug()) title=(scan_words(n).unwrap_or_default()) {
				span class="ui-cv-sev-w" { (scan.level.label()) }
				span class="ui-cv-sev-n" { (scan.count) }
				span class="sr-only" { " scan findings" }
			}
		}
	}
}

/// One node card at its place in the world. `flip` plays the status change animation.
pub fn node(c: &Cx<'_>, n: &Node, flip: bool) -> Markup {
	let (x, y) = c.layout.pos.get(&n.key).copied().unwrap_or((0, 0));
	let id = n.key.to_string();
	let volume = n.key.kind == ResourceKind::Volume;
	let domain = n.key.kind == ResourceKind::Domain;
	let desc = format!(
		"{}{}{}{}. ",
		n.key.kind.label(),
		if volume || n.key.kind == ResourceKind::External {
			String::new()
		} else {
			format!(", {}", status_data(n.status))
		},
		scan_words(n).map(|s| format!(", {s}")).unwrap_or_default(),
		if n.secret_changed {
			", a secret changed"
		} else {
			""
		}
	);
	let redeploys = c.batch.is_some_and(|b| b.redeploys().contains(&n.key));
	let targets = if c.can_wire {
		c.targets(n.key)
			.iter()
			.map(ToString::to_string)
			.collect::<Vec<_>>()
			.join(" ")
	} else {
		String::new()
	};
	let env = c.graph.environment(n.environment);
	html! {
		li class={ "ui-cv-node" @if domain { " ui-cv-dom" } } id={ "n-" (id) } data-id=(id) data-name=(n.name)
			data-kind=(n.key.kind.slug()) data-env=(n.environment) data-env-name=[env.map(|e| e.name.as_str())]
			data-status=(status_data(n.status)) data-href=(c.node_href(n.key))
			data-x=(x) data-y=(y) data-targets=(targets) style={ "--x:" (x) "px;--y:" (y) "px" }
			// Only the status poll flips, and it never moves a node.
			data-preserve-attr=[flip.then_some("style data-x data-y")] {
			span class="ui-cv-ic" { (node_logo(n)) }
			a class="ui-cv-open" href=(c.node_href(n.key)) aria-describedby={ "d-" (id) } { (n.name) }
			(IconButton::new(Label(&format!("Actions for {}", n.name)), icons::ELLIPSIS)
				.variant(Variant::Ghost)
				.size(Size::Small)
				.class("ui-cv-more")
				.attr("tabindex", "-1")
				.attr("aria-haspopup", "menu"))
			span class="ui-cv-sub" id={ "d-" (id) } { span class="sr-only" { (desc) } (n.detail) }
			@if let Some(net) = n.frame_net() {
				span class="ui-cv-tag" title=(net.label) { span class="sr-only" { "Network " } (net.label) }
			}
			div class="ui-cv-foot" {
				(status_badge(n.status, flip)) (scan_badge(n))
				@if n.secret_changed { (badge(Tone::Warning, "Secret changed")) }
				@if redeploys { span class="ui-cv-redeploys" { "Redeploys" } }
			}
			// Traffic only flows out of a domain.
			@if !domain {
				span class="ui-cv-port ui-cv-port-in" aria-hidden="true" {}
			}
			// A volume is only ever mounted: nothing is dragged out of it.
			@if !volume {
				span class="ui-cv-port ui-cv-port-out" aria-hidden="true" {}
			}
		}
	}
}

/// `6 resources · 4 running · 1 failed`.
fn env_summary(graph: &Graph, env: podkit_core::ids::EnvironmentId) -> String {
	use std::fmt::Write as _;
	// A domain's badge is its certificate, not a run state, and it is not one of the resources.
	let nodes: Vec<&Node> = graph
		.nodes
		.iter()
		.filter(|n| n.environment == env && n.key.kind != ResourceKind::Domain)
		.collect();
	let mut out = format!(
		"{} {}",
		nodes.len(),
		if nodes.len() == 1 {
			"resource"
		} else {
			"resources"
		}
	);
	for key in [
		"running",
		"building",
		"deploying",
		"failed",
		"stopped",
		"pending",
	] {
		let n = nodes
			.iter()
			.filter(|n| status_data(n.status) == key)
			.count();
		if n > 0 {
			let _ = write!(out, " · {n} {key}");
		}
	}
	out
}

/// Reading order: environment, then network band, then layer, then row.
fn reading_order<'a>(c: &Cx<'a>) -> Vec<&'a Node> {
	let band = |n: &Node| {
		n.frame_net().and_then(|net| {
			c.layout
				.nets
				.iter()
				.position(|f| f.env == n.environment && f.net.id == net.id)
		})
	};
	let env_pos = |n: &Node| {
		c.graph
			.environments
			.iter()
			.position(|e| e.id == n.environment)
	};
	let mut nodes: Vec<&Node> = c.graph.nodes.iter().collect();
	nodes.sort_by_key(|n| {
		let (x, y) = c.layout.pos.get(&n.key).copied().unwrap_or((0, 0));
		(env_pos(n), band(n), x, y, n.key)
	});
	nodes
}

/// What a link says: its label, or for a mount of a volume source's folder the source's
/// name. The label stays what names the link when it is unlinked.
fn shown_label<'a>(c: &Cx<'a>, e: &'a podkit_core::projects::graph::Edge) -> &'a str {
	c.graph
		.node(e.to)
		.filter(|_| e.kind == EdgeKind::Mount)
		.and_then(|n| n.volume.as_ref()?.source.as_deref())
		.unwrap_or(&e.label)
}

fn edge_label(c: &Cx<'_>, e: &podkit_core::projects::graph::Edge) -> String {
	let name = |k: NodeKey| c.graph.node(k).map_or("?", |n| n.name.as_str()).to_owned();
	match e.kind {
		EdgeKind::Variable => format!("{} variable: {} to {}", e.label, name(e.from), name(e.to)),
		EdgeKind::Gateway => format!("Model gateway link: {} to {}", name(e.from), name(e.to)),
		EdgeKind::Network => format!("Network {}: {} to {}", e.label, name(e.from), name(e.to)),
		EdgeKind::Mount => format!(
			"Mount {}{}{}: {} to {}",
			match shown_label(c, e) {
				source if source == e.label => String::new(),
				source => format!("{source} at "),
			},
			e.label,
			if e.read_only { " read only" } else { "" },
			name(e.from),
			name(e.to)
		),
		EdgeKind::Route => format!(
			"Route {}: {} to {}",
			if e.label.is_empty() {
				"of the whole host"
			} else {
				&e.label
			},
			name(e.from),
			name(e.to)
		),
	}
}

/// What a screen reader is told about a link a staged change touches.
const fn staged_words(mark: Mark) -> &'static str {
	match mark {
		Mark::Live => "",
		Mark::Added => ", staged",
		Mark::Removed => ", staged for removal",
	}
}

/// The world: frames, links, nodes and labels, in one element the viewport transforms.
/// `flip` lists the nodes whose status just changed.
pub fn world(c: &Cx<'_>, flip: &[NodeKey]) -> Markup {
	let (w, h) = (c.layout.width, c.layout.height);
	// Live and removed links have the layout's geometry, in its order; a staged one gets its
	// route between the places the nodes already have, so staging moves nothing.
	let drawn: Vec<_> = c
		.links()
		.into_iter()
		.enumerate()
		.filter_map(|(i, (e, mark))| {
			let geom = match c.layout.edges.get(i) {
				Some(g) => g.clone(),
				None => route(*c.layout.pos.get(&e.from)?, *c.layout.pos.get(&e.to)?),
			};
			(!geom.d.is_empty()).then_some((e, mark, geom.d, geom.mid))
		})
		.collect();
	html! {
		div class="ui-cv-world" id="cv-world" data-w=(w) data-h=(h)
			style={ "width:" (w) "px;height:" (h) "px;--cv-gap:" (COL_GAP) "px" } {
			@for frame in &c.layout.envs {
				@if let Some(env) = c.graph.environment(frame.env) {
					section class="ui-cv-env" data-env=(env.id) aria-label={ (env.name) " environment" }
						style={ "--x:" (frame.rect.x) "px;--y:" (frame.rect.y) "px;--w:" (frame.rect.w) "px;--h:" (frame.rect.h) "px" } {
						div class="ui-cv-env-h" {
							h3 class="ui-cv-env-t" { a href=(c.env_href(&env.slug)) { (env.name) } }
							span class="ui-cv-env-s" id={ "cv-es-" (env.id) } { (env_summary(c.graph, env.id)) }
						}
						(IconButton::new(Label(&format!("Zoom to {}", env.name)), ZOOM_FOCUS)
							.variant(Variant::Ghost)
							.size(Size::Small)
							.class("ui-cv-env-zoom"))
					}
				}
			}
			@for frame in &c.layout.nets {
				div class="ui-cv-net" data-net=(frame.net.label)
					style={ "--x:" (frame.rect.x) "px;--y:" (frame.rect.y) "px;--w:" (frame.rect.w) "px;--h:" (frame.rect.h) "px" } {
					span class="ui-cv-net-l" {
						(icon("network")) (frame.net.label)
						small { @if frame.net.auto { "auto" } @else { "user" } }
					}
				}
			}
			svg class="ui-cv-edges" id="cv-edges" width=(w) height=(h) aria-hidden="true" {
				defs {
					marker id="cv-arrowhead" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto" {
						path d="M1 1L9 5L1 9" fill="none" stroke="context-stroke" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" {}
					}
				}
				@for (e, mark, d, _) in &drawn {
					path class="ui-cv-edge" id={ (e.dom_id()) @if *mark == Mark::Added { "-staged" } } d=(d)
						data-from=(e.from) data-to=(e.to) data-kind=(e.kind.slug()) data-label=(e.label)
						data-staged=[mark.slug()] {}
				}
			}
			ul class="ui-cv-nodes" aria-label="Resources" {
				@for n in reading_order(c) { (node(c, n, flip.contains(&n.key))) }
			}
			div class="ui-cv-elabels" {
				// A route of the whole host has nothing to write.
				@for (e, mark, _, mid) in drawn.iter().filter(|(e, ..)| !e.label.is_empty()) {
					button type="button" class="ui-cv-elabel" data-from=(e.from) data-to=(e.to) data-kind=(e.kind.slug())
						data-label=(e.label) data-href=(c.edge_href(e)) data-staged=[mark.slug()] aria-haspopup="menu"
						aria-label={ (edge_label(c, e)) (staged_words(*mark)) }
						style={ "--x:" (mid.0) "px;--y:" (mid.1) "px" } {
						@if e.kind == EdgeKind::Gateway { (icon("brain")) }
						@if *mark == Mark::Added { "+ " }
						(shown_label(c, e))
						@if e.read_only { " ro" }
					}
				}
			}
			div class="ui-cv-tip" id="cv-tip" role="presentation" {}
		}
	}
}

// --- the inspector -----------------------------------------------------------------------

/// The node the panel opens on: one that is changing, else the first application, else the
/// first node in reading order.
pub fn default_selection(c: &Cx<'_>) -> Option<NodeKey> {
	let nodes = reading_order(c);
	nodes
		.iter()
		.find(|n| in_flight(n.status))
		.or_else(|| {
			nodes
				.iter()
				.find(|n| n.key.kind == ResourceKind::Application)
		})
		.or_else(|| nodes.first())
		.map(|n| n.key)
}

/// The status of a node as the inspector shows it, with the id the status poll patches.
pub fn inspector_status(n: &Node, flip: bool) -> Markup {
	html! { span class="ui-cv-is" id={ "cv-is-" (n.key) } { (status_badge(n.status, flip)) } }
}

/// What a link means, beside its other end: "variable · `DATABASE_URL`".
fn link_words(c: &Cx<'_>, e: &podkit_core::projects::graph::Edge) -> String {
	match e.kind {
		EdgeKind::Variable => format!("variable \u{b7} {}", e.label),
		EdgeKind::Gateway => "model gateway".to_owned(),
		EdgeKind::Network => format!("network \u{b7} {}", e.label),
		EdgeKind::Mount => format!(
			"mount \u{b7} {}{}",
			shown_label(c, e),
			if e.read_only { " ro" } else { "" }
		),
		EdgeKind::Route if e.label.is_empty() => "route".to_owned(),
		EdgeKind::Route => format!("route \u{b7} {}", e.label),
	}
}

fn connection(c: &Cx<'_>, e: &Edge, mark: Mark, outgoing: bool) -> Markup {
	let other = if outgoing { e.to } else { e.from };
	let name = c.graph.node(other).map_or("?", |n| n.name.as_str());
	let unlink = format!(
		"$cvFrom = {}; $cvTo = {}; $cvKind = {}; $cvLabel = {}; @get({})",
		js_string(&e.from.to_string()),
		js_string(&e.to.to_string()),
		js_string(e.kind.slug()),
		js_string(&e.label),
		js_string(&c.url("/unlink/preview"))
	);
	html! {
		li {
			div {
				span class={ "ui-cv-conn-n" @if mark == Mark::Removed { " ui-cv-gone" } } {
					span aria-hidden="true" { @if outgoing { "\u{2192} " } @else { "\u{2190} " } }
					span class="sr-only" { @if outgoing { "to " } @else { "from " } }
					(name)
				}
				span class="ui-cv-conn-k" { (link_words(c, e)) (staged_words(mark)) }
			}
			// A domain has to point somewhere: it is moved or deleted, never disconnected.
			@if c.can_wire && mark != Mark::Removed && e.kind != EdgeKind::Route {
				(Button::new("Disconnect")
					.size(Size::Small)
					.class("ui-cv-off")
					.attr("aria-haspopup", "dialog")
					.attr("aria-label", format_args!("Disconnect {name}"))
					.attr("data-on:click", &unlink))
			}
		}
	}
}

/// What one node is and what it is wired to, with the changes a person can make from here.
fn inspect(c: &Cx<'_>, n: &Node, hidden: bool) -> Markup {
	let id = n.key.to_string();
	let links = c.links();
	let out: Vec<_> = links.iter().filter(|(e, _)| e.from == n.key).collect();
	let inbound: Vec<_> = links.iter().filter(|(e, _)| e.to == n.key).collect();
	let free: Vec<NodeKey> = if c.can_wire {
		c.targets(n.key)
			.into_iter()
			.filter(|t| !c.next().edges.iter().any(|e| e.from == n.key && e.to == *t))
			.collect()
	} else {
		Vec::new()
	};
	let preview = c.url("/wire/preview");
	let pick = format!(
		"$cvFrom = {}; $cvTo = ''; $cvPick = true; @get({})",
		js_string(&id),
		js_string(&preview)
	);
	html! {
		section class="ui-cv-insp-s" data-inspect=(id) hidden[hidden] aria-label={ (n.name) " details" } {
			div class="ui-cv-insp-h" {
				span class="ui-cv-ic" { (node_logo(n)) }
				div {
					h2 { (n.name) }
					p { (n.detail) }
				}
			}
			(inspector_status(n, false))
			@let address = n.private_address();
			@if address.is_some() || !n.nets.is_empty() {
				dl class="ui-cv-insp-d" {
					@if let Some(address) = &address {
						dt { "Private address" }
						dd { (address) }
					}
					@if !n.nets.is_empty() {
						dt { "Networks" }
						dd {
							@for (i, net) in n.nets.iter().enumerate() {
								@if i > 0 { ", " }
								(net.label)
							}
						}
					}
				}
			}
			h3 { "Connections" }
			@if out.is_empty() && inbound.is_empty() {
				p class="ui-cv-none" { "Nothing is connected yet." }
			} @else {
				ul class="ui-cv-conns" {
					@for (e, mark) in &inbound { (connection(c, e, *mark, false)) }
					@for (e, mark) in &out { (connection(c, e, *mark, true)) }
				}
			}
			@if !free.is_empty() {
				h3 class="ui-cv-wide" { "Connect to" }
				div class="ui-cv-chips ui-cv-wide" {
					@for t in &free {
						@let name = c.graph.node(*t).map_or("?", |m| m.name.as_str());
						@let wire = format!(
							"$cvFrom = {}; $cvTo = {}; $cvPick = false; @get({})",
							js_string(&id), js_string(&t.to_string()), js_string(&preview)
						);
						button type="button" class="ui-cv-chip" aria-haspopup="dialog" aria-label={ "Connect to " (name) }
							"data-on:click"=(wire) { "+" (name) }
					}
				}
			}
			div class="ui-cv-insp-a" {
				@if !free.is_empty() {
					(Button::new("Connect\u{2026}")
						.icon(PLUG)
						.class("ui-cv-narrow")
						.attr("aria-haspopup", "dialog")
						.attr("data-on:click", &pick))
				}
				@if c.can_wire && n.key.kind == ResourceKind::Application {
					(Button::link("Add domain", &format!("{}/domains", c.node_href(n.key)))
						.icon(glyph("globe")))
				}
				(Button::link(&format!("Open {}", n.name), &c.node_href(n.key)))
			}
		}
	}
}

/// The panel beside the map: a section per node, of which `canvas.js` shows the selected one.
pub fn inspector(c: &Cx<'_>) -> Markup {
	let first = default_selection(c);
	html! {
		aside class="ui-cv-insp" id="cv-inspector" aria-label="Selected resource" {
			@for n in reading_order(c) { (inspect(c, n, Some(n.key) != first)) }
		}
	}
}

// --- the list view -----------------------------------------------------------------------

fn connected_to(c: &Cx<'_>, n: &Node) -> Markup {
	let name = |k: NodeKey| c.graph.node(k).map_or("?", |m| m.name.as_str());
	let links = c.links();
	let has = links.iter().any(|(e, _)| e.from == n.key || e.to == n.key);
	html! {
		@if has {
			ul class="ui-cv-links" {
				@for (e, mark) in links.iter().filter(|(e, _)| e.from == n.key) {
					li class=[(*mark == Mark::Removed).then_some("ui-cv-gone")] {
						"to " b { (name(e.to)) } " "
						code { @if e.kind == EdgeKind::Gateway { "model gateway" } @else { (shown_label(c, e)) @if e.read_only { " ro" } } }
						(staged_words(*mark))
					}
				}
				@for (e, mark) in links.iter().filter(|(e, _)| e.to == n.key) {
					li class=[(*mark == Mark::Removed).then_some("ui-cv-gone")] {
						"from " b { (name(e.from)) } (staged_words(*mark))
					}
				}
			}
		} @else {
			span class="ui-cv-none" { "No links" }
		}
	}
}

fn list_row(c: &Cx<'_>, n: &Node, flip: bool) -> Vec<Markup> {
	let id = n.key.to_string();
	let targets = if c.can_wire {
		c.targets(n.key)
	} else {
		Vec::new()
	};
	let pick = format!(
		"$cvFrom = {}; $cvTo = ''; $cvPick = true; @get({})",
		js_string(&id),
		js_string(&c.url("/wire/preview"))
	);
	vec![
		html! {
			span class="ui-cv-cell" data-row=(id) {
				span class="ui-cv-ic" { (node_logo(n)) }
				span {
					a href=(c.node_href(n.key)) class="hover:underline" { (n.name) }
					small { (n.key.kind.label()) " · " (n.detail) }
				}
			}
		},
		status_badge(n.status, flip),
		html! {
			@if n.nets.is_empty() { span class="ui-cv-none" { "none" } } @else {
				span class="ui-cv-nets" { @for net in &n.nets { code { (net.label) } } }
			}
		},
		connected_to(c, n),
		html! {
			@if n.scan.is_some() { (scan_badge(n)) }
			@else if matches!(n.key.kind, ResourceKind::Application | ResourceKind::Stack) { span class="ui-cv-none" { "Not scanned" } }
			@else { span class="ui-cv-none" { "n/a" } }
		},
		html! {
			@if c.can_wire && !targets.is_empty() {
				(Button::new("Connect…")
					.size(Size::Small)
					.icon(PLUG)
					.attr("aria-haspopup", "dialog")
					.attr("aria-label", format_args!("Connect {} to…", n.name))
					.attr("data-on:click", &pick))
			}
		},
	]
}

/// One table per environment with every fact the canvas has: the view for a screen reader,
/// for the keyboard and for a phone.
pub fn list(c: &Cx<'_>, flip: &[NodeKey]) -> Markup {
	html! {
		div class="ui-cv-list" id="cv-list-view" {
			@for env in &c.graph.environments {
				@let nodes: Vec<&Node> = c.graph.nodes.iter().filter(|n| n.environment == env.id).collect();
				@if !nodes.is_empty() {
					section aria-labelledby={ "l-" (env.id) } {
						h3 id={ "l-" (env.id) } { (env.name) " " small { (env_summary(c.graph, env.id)) } }
						(table(
							&format!("cv-table-{}", env.id),
							&format!("Resources in {} and how they are connected", env.name),
							&["Resource", "Status", "Network", "Connected to", "Scan", ""],
							&nodes.iter().map(|n| list_row(c, n, flip.contains(&n.key))).collect::<Vec<_>>(),
						))
					}
				}
			}
		}
	}
}

// --- the page ----------------------------------------------------------------------------

/// Above the map: the Map | Table switch, then what only the map has.
fn toolbar(c: &Cx<'_>) -> Markup {
	let toggle = |key: &str, label: &str, on: bool| {
		let word = if on { "on" } else { "off" };
		// The script rewrites the word alone; the button's gap stands for the space.
		Button::new(label)
			.trailing(html! { span data-cv-word { (word) } })
			.attr("aria-pressed", on)
			.attr("data-cv-toggle", key)
			.render()
	};
	html! {
		div class="ui-cv-bar" role="toolbar" aria-label="Canvas tools" {
			div class="cn-tabs" role="radiogroup" aria-label="View" {
				input type="radio" name="cvv" id="cv-v-canvas" value="canvas" checked;
				label for="cv-v-canvas" class="cn-tab" { "Map" }
				input type="radio" name="cvv" id="cv-v-list" value="list";
				label for="cv-v-list" class="cn-tab" { "List" }
			}
			@if c.can_move {
				(Button::new("Tidy").opens(TIDY_DIALOG))
			}
			span class="ui-cv-tools" {
				(toggle("labels", "Link labels:", false))
				(toggle("nets", "Networks:", true))
				@if c.can_wire {
					(Button::new("Connect")
						.icon(PLUG)
						.attr("aria-pressed", "false")
						.flag("data-cv-connect"))
				}
				span class="ui-cv-hint" id="cv-keys" {
					@if c.can_wire { "Drag from a handle to connect " }
					(kbd("Ctrl")) "+ scroll to zoom"
					@if c.can_move { " " (kbd("Alt")) "+ arrows to move" }
				}
			}
		}
	}
}

const TIDY_DIALOG: Id<'static> = Id::new("cv-tidy");

/// Tidy asks first: the places it forgets are the whole team's.
fn tidy_dialog(c: &Cx<'_>) -> Markup {
	let whose = match c.graph.environments.as_slice() {
		[one] => one.name.clone(),
		_ => "every environment".to_owned(),
	};
	let confirm = format!(
		"el.closest('dialog').close(); @delete({})",
		js_string(&c.url("/positions"))
	);
	Dialog::new(TIDY_DIALOG, "Tidy the canvas?")
		.description(&format!(
			"Forgets where nodes were placed in {whose} and goes back to the computed layout. It changes the map for the whole team."
		))
		.footer(html! {
			(Button::new("Cancel").closes(TIDY_DIALOG))
			(Button::new("Tidy")
				.variant(Variant::DangerSolid)
				.flag("data-cv-tidy")
				.attr("data-on:click", &confirm))
		})
		.render()
}

/// The zoom controls, floating over the map's lower left corner.
fn zoom() -> Markup {
	let button = |label: &str, icon, how: &str| {
		IconButton::new(Label(label), icon)
			.variant(Variant::Ghost)
			.size(Size::Small)
			.attr("data-cv-zoom", how)
			.render()
	};
	html! {
		div class="ui-cv-zoom" role="group" aria-label="Zoom" {
			(button("Zoom out", ZOOM_LESS, "out"))
			output id="cv-zoom-out" aria-label="Zoom level" { "100%" }
			(button("Zoom in", ZOOM_FOCUS, "in"))
			(button("Fit to screen", FIT, "fit"))
		}
	}
}

/// The status poll: present only while something is building or deploying.
pub fn poll(c: &Cx<'_>) -> Markup {
	let busy = c.graph.nodes.iter().any(|n| in_flight(n.status));
	html! {
		div id="cv-poll" { (crate::status::poll(&c.url("/status"), busy)) }
	}
}

/// What the page last showed of each node, as `a-1=running` pairs.
pub fn seen_of(graph: &Graph) -> String {
	graph
		.nodes
		.iter()
		.map(|n| format!("{}={}", n.key, status_data(n.status)))
		.collect::<Vec<_>>()
		.join(";")
}

/// The nodes whose status differs from what the page last showed.
pub fn changed(graph: &Graph, seen: &str) -> Vec<NodeKey> {
	graph
		.nodes
		.iter()
		.filter(|n| {
			let key = format!("{}=", n.key);
			seen.split(';')
				.find_map(|pair| pair.strip_prefix(&key))
				.is_some_and(|before| before != status_data(n.status))
		})
		.map(|n| n.key)
		.collect()
}

/// The environment summaries, to patch after a status change.
pub fn summaries(graph: &Graph) -> Vec<Markup> {
	graph
		.environments
		.iter()
		.map(
			|e| html! { span class="ui-cv-env-s" id={ "cv-es-" (e.id) } { (env_summary(graph, e.id)) } },
		)
		.collect()
}

/// The canvas panel: toolbar, map, table view, and the shells the server fills in.
pub fn panel(c: &Cx<'_>) -> Markup {
	let n = c.graph.nodes.len();
	let wire = format!(
		"$cvFrom = evt.detail.from; $cvTo = evt.detail.to; $cvPick = false; @get({})",
		js_string(&c.url("/wire/preview"))
	);
	let unlink = format!(
		"$cvFrom = evt.detail.from; $cvTo = evt.detail.to; $cvKind = evt.detail.kind; $cvLabel = evt.detail.label; @get({})",
		js_string(&c.url("/unlink/preview"))
	);
	// The staged list outlives a reload and a change of environment.
	let restore = c.can_wire.then(|| {
		format!(
			"(() => {{ const k = {k}; try {{ const v = sessionStorage.getItem(k); if (v) {{ JSON.parse(v); $cvStaged = v; @post({url}) }} }} catch {{ sessionStorage.removeItem(k) }} }})()",
			k = js_string(&batch::storage_key(c.project())),
			url = js_string(&c.url("/stage")),
		)
	});
	let place = format!(
		"$cvNode = evt.detail.node; $cvX = evt.detail.x; $cvY = evt.detail.y; @put({}, {{requestCancellation: 'disabled'}})",
		js_string(&c.url("/positions"))
	);
	html! {
		section class="ui-cv" id="cv" aria-labelledby="cv-h" data-labels="off" data-nets="on"
			data-wire[c.can_wire] data-move[c.can_move] "data-on:cv-move"=[c.can_move.then_some(place)] "data-on:cv-wire"=(wire) "data-on:cv-unlink"=(unlink) "data-init"=[restore] {
			h2 class="sr-only" id="cv-h" { "Project map" }
			p class="sr-only" id="cv-live" role="status" aria-live="polite" {}
			(toolbar(c))
			div class="ui-cv-main" {
			div class="ui-cv-stage" {
				@if c.can_wire {
					div class="ui-cv-linking" id="cv-linking" hidden {
						span {}
						(Button::new("Cancel").size(Size::Small).flag("data-cv-cancel"))
					}
				}
				(zoom())
				div class="ui-cv-view" id="cv-view" tabindex="0" role="group" data-lod="full" aria-describedby="cv-keys"
					aria-label={ "Project canvas, " (n) @if n == 1 { " resource" } @else { " resources" } ". Tab visits resources, arrow keys follow links, C connects, plus and minus zoom, F fits, Shift and arrows pan."
						@if c.can_move { " Alt and arrows move a resource, with Shift further." } } {
					(world(c, &[]))
				}
				ul class="ui-cv-legend" aria-label="Link types" {
					li { svg viewBox="0 0 28 8" aria-hidden="true" { path d="M0 4h28" {} } "Variable" }
					li { svg viewBox="0 0 28 8" aria-hidden="true" { path class="g" d="M0 4h28" {} } "Model gateway" }
					li { svg viewBox="0 0 28 8" aria-hidden="true" { path class="n" d="M0 4h28" {} } "Network" }
					@if c.graph.nodes.iter().any(|n| n.volume.is_some()) {
						li { svg viewBox="0 0 28 8" aria-hidden="true" { path class="m" d="M0 4h28" {} } "Mount" }
					}
					@if c.can_wire {
						li { svg viewBox="0 0 28 8" aria-hidden="true" { path class="staged" d="M0 4h28" {} } "+ Staged" }
						li { svg viewBox="0 0 28 8" aria-hidden="true" { path d="M0 4h28" {} } span class="ui-cv-gone" { "- Removing" } }
					}
					@if c.graph.nodes.iter().any(|n| n.domain.is_some()) {
						li { svg viewBox="0 0 28 8" aria-hidden="true" { path class="r" d="M0 4h28" {} } "Route" }
					}
				}
			}
			(inspector(c))
			}
			@if c.can_wire { (batch::bar(c, None, None)) }
			@if c.can_move { (tidy_dialog(c)) }
			(list(c, &[]))
		}
		div id="cv-pop" class="ui-cv-pop" popover aria-label="Connect resources" {}
		div id="cv-menu" class="cn-menu" popover {}
		(poll(c))
		(sprite())
	}
}

/// Whether the caller can place nodes. The service checks again on every move.
pub fn can_move(perms: &crate::extract::TeamCtx) -> bool {
	use podkit_core::auth::permission::Resource;
	perms.perms.can(Action::Update, Resource::Project)
}

/// Whether the caller can change what is wired. The services check again on every action.
pub fn can_wire(perms: &crate::extract::TeamCtx) -> bool {
	use podkit_core::auth::permission::Resource;
	perms.perms.can(Action::Update, Resource::Application)
		|| perms.perms.can(Action::Update, Resource::Stack)
}
