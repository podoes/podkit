//! The confirm popover of a wire (and of unlinking one): what exactly will change, in the order
//! it will run. The server builds it from the same [`Plan`] that applying runs, so what it
//! promises is what happens. A secret's value is never here, only that one is written.

use chadcn::{Attributes, Label};
use chadcn_components::button::{Button, Variant};
use chadcn_components::choice::Checkbox;
use chadcn_components::field::{Input, SelectField};
use maud::{Markup, Render, html};
use serde_json::{Map, Value, json};

use super::view::{Cx, cv_icon};
use crate::layout::form_error;
use crate::sse::js_string;
use podkit_core::projects::graph::EdgeKind;
use podkit_core::projects::graph::rules::{Change, ExternalInput, Intent, Plan, Step, VarPick};
use podkit_core::projects::graph::{Graph, NodeKey};
use podkit_core::projects::overview::{ResourceKind, ResourceStatus};
use podkit_core::volumes::VolumeKind;

/// What the popover is about.
pub enum Mode {
	Wire,
	Unlink,
}

fn name(graph: &Graph, key: NodeKey) -> &str {
	graph.node(key).map_or("this resource", |n| n.name.as_str())
}

fn redeploys(plan: &Plan) -> Vec<NodeKey> {
	plan.steps
		.iter()
		.filter_map(|s| match s {
			Step::Redeploy { node } => Some(*node),
			_ => None,
		})
		.collect()
}

/// The fields of a mount, as the popover shows them.
pub struct MountForm {
	pub path: String,
	pub read_only: bool,
	/// The volume holds data on a server: mounting recreates, and writers share it.
	pub data: bool,
	/// Why this path cannot be mounted.
	pub error: Option<String>,
}

/// The variables of an external resource, as the popover offers them.
pub struct ExternalForm {
	pub prefix: String,
	pub rows: Vec<ExternalRow>,
	/// Why these names cannot be taken.
	pub error: Option<String>,
}

pub struct ExternalRow {
	/// The resource's variable.
	pub key: String,
	/// What the application is to call it.
	pub name: String,
	pub picked: bool,
}

impl ExternalForm {
	pub fn input(&self) -> ExternalInput {
		ExternalInput {
			prefix: self.prefix.clone(),
			vars: self
				.rows
				.iter()
				.filter(|r| r.picked)
				.map(|r| VarPick {
					key: r.key.clone(),
					name: r.name.clone(),
				})
				.collect(),
		}
	}
}

/// What a person fills in before a wire can be made.
pub enum Fields {
	Mount(MountForm),
	External(ExternalForm),
	/// Which URL of a pooled database: `true` is the pooled one.
	Pooled(bool),
}

impl Fields {
	/// The signals that hold the fields, for a page that has not typed in them yet.
	pub fn signals(&self) -> Value {
		match self {
			Self::Mount(f) => json!({ "cvPath": f.path, "cvRo": f.read_only }),
			Self::Pooled(pooled) => json!({ "cvPooled": pooled }),
			Self::External(f) => {
				let mut out = Map::new();
				out.insert("cvPrefix".to_owned(), f.prefix.clone().into());
				out.insert("cvVars".to_owned(), f.rows.len().into());
				for (i, row) in f.rows.iter().enumerate() {
					out.insert(format!("cvKey{i}"), row.key.clone().into());
					out.insert(format!("cvUse{i}"), row.picked.into());
					out.insert(format!("cvAs{i}"), row.name.clone().into());
				}
				Value::Object(out)
			}
		}
	}

	pub fn refuse(&mut self, why: String) {
		match self {
			Self::Mount(f) => f.error = Some(why),
			Self::External(f) => f.error = Some(why),
			Self::Pooled(_) => {}
		}
	}
}

/// The JavaScript of the change a form stages, from the fields as they are now.
fn change_of(form: &Fields, from: NodeKey, to: NodeKey) -> String {
	let (from, to) = (js_string(&from.to_string()), js_string(&to.to_string()));
	match form {
		Fields::Pooled(_) => {
			format!("JSON.stringify({{op: 'wire', from: {from}, to: {to}, pooled: $cvPooled}})")
		}
		Fields::Mount(_) => format!(
			"JSON.stringify({{op: 'wire', from: {from}, to: {to}, mount: {{path: $cvPath, read_only: $cvRo}}}})"
		),
		Fields::External(f) => {
			let rows: Vec<String> = f
				.rows
				.iter()
				.enumerate()
				.map(|(i, r)| {
					format!(
						"{{key: {}, name: $cvAs{i}, use: $cvUse{i}}}",
						js_string(&r.key)
					)
				})
				.collect();
			format!(
				"JSON.stringify({{op: 'wire', from: {from}, to: {to}, vars: {{prefix: $cvPrefix, vars: [{}].filter(v => v.use).map(v => ({{key: v.key, name: v.name}}))}}}})",
				rows.join(", ")
			)
		}
	}
}

fn external_fields(c: &Cx<'_>, form: &ExternalForm) -> Markup {
	let check = format!("@get({})", js_string(&c.url("/wire/preview?edited=true")));
	let row = |i: usize, row: &ExternalRow| {
		let (use_id, as_id) = (format!("cv-use-{i}"), format!("cv-as-{i}"));
		let (use_signal, as_signal) = (format!("cvUse{i}"), format!("cvAs{i}"));
		let named = format!("Name of {} in the application", row.key);
		html! {
			div class="ui-cv-var" {
				(Checkbox::new(Label(&row.key), &use_id)
					.checked(row.picked)
					.attr("aria-label", format_args!("Hand over {}", row.key))
					.attr("data-bind", &use_signal)
					.attr("data-on:change", &check))
				(Input::new(Label(&named), &as_id)
					.value(&row.name)
					.autocomplete("off")
					.class("font-mono")
					.attr("spellcheck", "false")
					.attr("autocapitalize", "off")
					.attr("data-bind", &as_signal)
					.attr("data-on:input__debounce.250ms", &check))
			}
		}
	};
	html! {
		(Input::new(Label("Prefix"), "cv-ext-prefix")
			.value(&form.prefix)
			.placeholder("BILLING_")
			.autocomplete("off")
			.help("Added to every name below.")
			.class("font-mono")
			.attr("spellcheck", "false")
			.attr("autocapitalize", "off")
			.attr("maxlength", 64)
			.attr("data-bind", "cvPrefix")
			.attr("data-on:input__debounce.250ms", &check))
		fieldset class="flex flex-col gap-2" {
			legend class="text-sm font-medium" { "Variables" }
			@for (i, r) in form.rows.iter().enumerate() { (row(i, r)) }
		}
		@if let Some(error) = &form.error {
			p class="ui-cv-batch-err" role="alert" { (error) }
		}
	}
}

/// What one step does, as the popover lists it.
fn rows_of(graph: &Graph, plan: &Plan, step: &Step) -> Vec<(&'static str, Markup)> {
	let mut rows: Vec<(&'static str, Markup)> = Vec::new();
	match step {
		Step::JoinNetwork { node, network } => rows.push((
			"Network",
			html! { "Add " code { (name(graph, *node)) } " to " code { (network) } },
		)),
		Step::LeaveNetwork { node, network } => rows.push((
			"Network",
			html! { "Take " code { (name(graph, *node)) } " off " code { (network) } },
		)),
		Step::SetVariable { node, key, from } => rows.push((
			"Env var",
			html! {
				"Inject " code { (key) } " into " code { (name(graph, *node)) }
				@if matches!(plan.intent, Intent::Variable { pooled: true, .. }) {
					small { "The pooled URL, through the connection pooler. Secret, write-only." }
				} @else if let Some(var) = from {
					small { "A reference to " (name(graph, plan.ends().1)) "'s " (var) ". The value is never shown." }
				} @else {
					small { "Secret, write-only. The value is never shown." }
				}
			},
		)),
		Step::RemoveVariable { node, key } => rows.push((
			"Env var",
			html! { "Remove " code { (key) } " from " code { (name(graph, *node)) } },
		)),
		Step::LinkModel { app, model } => {
			rows.push((
					"Gateway",
					html! { code { (name(graph, *app)) } " calls " code { (name(graph, *model)) } " through the podkit gateway" },
				));
			rows.push((
					"Env vars",
					html! {
						"At its next deploy " code { (name(graph, *app)) } " gets the gateway variables, such as " code { "OPENAI_BASE_URL" }
						small { "A new key scoped to " (name(graph, *model)) ". Write-only." }
					},
				));
		}
		Step::UnlinkModel { app, model } => rows.push((
			"Gateway",
			html! { "Stop routing " code { (name(graph, *app)) } " to " code { (name(graph, *model)) } },
		)),
		Step::AttachVolume {
			app,
			volume,
			path,
			read_only,
		} => rows.push((
			"Mount",
			html! {
				code { (name(graph, *volume)) } " at " code { (path) } " in " code { (name(graph, *app)) }
				@if *read_only { ", read only" }
			},
		)),
		Step::DetachVolume { app, volume } => rows.push((
			"Mount",
			html! {
				"Take " code { (name(graph, *volume)) } " out of " code { (name(graph, *app)) }
				small { "The volume and its data stay. Nothing is deleted." }
			},
		)),
		Step::MoveDomain { path, from, to, .. } => {
			let (old, new) = (name(graph, *from), name(graph, *to));
			rows.push((
				"Route",
				html! {
					code { (name(graph, plan.ends().0)) (path) } " goes to " code { (new) }
					small { "Same hostname, same certificate." }
				},
			));
			rows.push((
				"Then",
				html! {
					code { (old) } " keeps answering until "
					@if graph.node(*to).is_some_and(|n| n.status == ResourceStatus::NotDeployed) {
						"the first deployment of " code { (new) } " runs"
					} @else {
						"the new deployment of " code { (new) } " runs"
					}
					", then it is redeployed without the domain."
					small { "If the deployment fails, the domain stays where it is served now." }
				},
			));
		}
		Step::Redeploy { node } => rows.push((
			"Redeploy",
			if recreates(graph, *node, plan) {
				html! {
					"Recreate " code { (name(graph, *node)) }
					small { "It has a data volume, so it stops before the new one starts: brief downtime." }
				}
			} else {
				html! { "Rolling redeploy of " code { (name(graph, *node)) } }
			},
		)),
	}
	rows
}

/// The title, the one-line lead and the exact list of changes.
fn text(graph: &Graph, plan: &Plan, mode: &Mode) -> (String, Markup, Vec<(&'static str, Markup)>) {
	let (from, to) = plan.ends();
	let (a, b) = (name(graph, from), name(graph, to));
	let redeploy = redeploys(plan);
	let mut rows = Vec::new();
	let unlink = matches!(mode, Mode::Unlink);
	let title = match (&plan.intent, unlink) {
		(Intent::Network { .. }, false) => format!("Put {a} and {b} on one network"),
		(Intent::Gateway { .. }, false) => format!("Link {a} to {b}"),
		(Intent::Mount { .. }, false) => format!("Mount {b} into {a}"),
		(Intent::Route { .. }, false) => format!("Point {a} at {b}"),
		(_, false) => format!("Connect {a} to {b}"),
		(_, true) => format!("Unlink {a} from {b}"),
	};
	rows.extend(
		plan.steps
			.iter()
			.flat_map(|step| rows_of(graph, plan, step)),
	);
	if redeploy.is_empty()
		&& !unlink
		&& !matches!(plan.intent, Intent::Network { .. } | Intent::Route { .. })
	{
		rows.push((
			"Redeploy",
			html! { code { (a) } " has not been deployed yet. The change applies on its first deploy." },
		));
	}
	let lead = match (&plan.intent, unlink) {
		(Intent::Variable { .. }, false) => html! {
			"Inject the connection variable into " code { (a) }
			@if redeploy.is_empty() { "?" } @else { " and redeploy it?" }
		},
		(Intent::External { .. }, false) => html! {
			"Give " code { (a) } " the variables of " code { (b) }
			@if redeploy.is_empty() { "?" } @else { " and redeploy it?" }
		},
		(Intent::Gateway { .. }, false) => html! {
			"Route " code { (a) } " through the model gateway to " code { (b) }
			@if redeploy.is_empty() { "?" } @else { " and redeploy it?" }
		},
		(Intent::Network { .. }, false) => html! { "Put both on one network?" },
		(Intent::Mount { .. }, false) => html! {
			"Mount " code { (b) } " into " code { (a) }
			@if redeploy.is_empty() { "?" } @else { " and redeploy it?" }
		},
		(Intent::Route { .. }, false) => html! {
			"Send the requests for " code { (a) } " to " code { (b) }
			@if redeploy.is_empty() { "?" } @else { " and redeploy it?" }
		},
		(_, true) => html! {
			"Remove the link between " code { (a) } " and " code { (b) } "."
			@if !redeploy.is_empty() { " The running container keeps its variables until it is redeployed." }
		},
	};
	(title, lead, rows)
}

/// Whether the redeploy of `app` stops the old container first: it has a data volume, or
/// `plan` gives it one.
fn recreates(graph: &Graph, app: NodeKey, plan: &Plan) -> bool {
	let data = |k: NodeKey| {
		graph
			.node(k)
			.and_then(|n| n.volume.as_ref())
			.is_some_and(|v| v.kind == VolumeKind::Data)
	};
	plan.steps
		.iter()
		.any(|s| matches!(s, Step::AttachVolume { volume, .. } if data(*volume)))
		|| graph
			.edges_of(app)
			.any(|e| e.kind == EdgeKind::Mount && data(e.to))
}

/// The staged change the popover offers, and whether applying it alone, now, does exactly
/// what the popover lists (it does not when it leans on a staged change).
pub struct Offer {
	pub change: Change,
	pub plan: Plan,
	pub now: bool,
}

/// The path and the read-only box. Every change asks the server again, which keeps the
/// person's words and the focus.
fn mount_fields(c: &Cx<'_>, form: &MountForm) -> Markup {
	let check = format!("@get({})", js_string(&c.url("/wire/preview?edited=true")));
	html! {
		(Input::new(Label("Mount path"), "cv-mount-path")
			.required()
			.autocomplete("off")
			.error(form.error.as_deref())
			.class("font-mono")
			.attr("spellcheck", "false")
			.attr("autocapitalize", "off")
			.attr("data-bind", "cvPath")
			.attr("data-on:input__debounce.250ms", &check))
		(Checkbox::new(Label("Read only"), "cv-mount-ro")
			.attr("data-bind", "cvRo")
			.attr("data-on:change", &check))
		@if form.data {
			p class="ui-cv-note" { "Applications that write one data volume can corrupt it. Mount it read only where an app only reads. podkit does not lock." }
		}
	}
}

/// The head of a popover with nothing to confirm yet: a mount whose path is to be put right
/// or a connection whose names are (`filling` is its other end), or a source that still needs a
/// target.
fn unplanned(
	graph: &Graph,
	from: NodeKey,
	filling: Option<NodeKey>,
) -> (String, Markup, Vec<(&'static str, Markup)>) {
	let Some(to) = filling else {
		return (
			format!("Connect {}", name(graph, from)),
			html! { "Pick what to connect it to." },
			Vec::new(),
		);
	};
	if to.kind.provides_variables() || from.kind.provides_variables() {
		let (app, external) = if from.kind.provides_variables() {
			(to, from)
		} else {
			(from, to)
		};
		return (
			format!("Connect {} to {}", name(graph, app), name(graph, external)),
			html! { "Pick what it gets." },
			Vec::new(),
		);
	}
	let (app, volume) = if from.kind == ResourceKind::Volume {
		(to, from)
	} else {
		(from, to)
	};
	(
		format!("Mount {} into {}", name(graph, volume), name(graph, app)),
		html! { "Change the path to mount it." },
		Vec::new(),
	)
}

/// Direct or pooled, for a database with connection pooling on. Each change asks the server
/// again, so the list says what will be injected.
fn pooled_fields(c: &Cx<'_>, pooled: bool) -> Markup {
	let check = format!("@get({})", js_string(&c.url("/wire/preview?edited=true")));
	html! {
		(Checkbox::new(Label("Use the pooled URL"), "cv-pooled")
			.checked(pooled)
			.attr("data-bind", "cvPooled")
			.attr("data-on:change", &check))
		p class="ui-cv-note" { "Leave it off for migrations and anything that needs session features." }
	}
}

/// The select of everything `from` may be wired to.
fn pick_field(c: &Cx<'_>, from: NodeKey, to: Option<NodeKey>) -> Markup {
	let change = format!(
		"$cvTo = el.value; @get({})",
		js_string(&c.url("/wire/preview"))
	);
	let next = c.next();
	let targets: Vec<(String, &str)> = podkit_core::projects::graph::rules::targets(
		next,
		next.node(from).expect("the source is in the graph"),
	)
	.into_iter()
	.map(|key| (key.to_string(), name(c.graph, key)))
	.collect();
	let selected = to.map(|to| to.to_string());
	let mut select = targets.iter().fold(
		SelectField::new(Label("Connect to"), "cv-pick"),
		|select, (value, text)| select.option(value, text),
	);
	if let Some(selected) = &selected {
		select = select.selected(selected);
	}
	select.attr("data-on:change", change).render()
}

/// A button that also puts the popover away.
fn hides_popover(label: &str) -> Button<'_> {
	Button::new(label)
		.attr("popovertarget", "cv-pop")
		.attr("popovertargetaction", "hide")
}

/// Cancel, focused when what is asked takes something away.
fn cancel(focused: bool) -> Markup {
	let button = hides_popover("Cancel");
	if focused {
		button.flag("autofocus").render()
	} else {
		button.render()
	}
}

/// The submit of the popover: it stages the change.
fn add_button(unlink: bool) -> Markup {
	let button = Button::new("Add to batch")
		.submit()
		.attr("data-attr:disabled", "$_busy");
	if unlink {
		button.variant(Variant::Danger).render()
	} else {
		button.variant(Variant::Primary).flag("autofocus").render()
	}
}

/// The popover element, ready to patch into `#cv-pop`.
///
/// With `pick`, it also carries a select of everything `from` may be wired to (the list
/// view's way in, for a screen reader, a phone or anyone who cannot drag).
pub fn popover(
	c: &Cx<'_>,
	mode: &Mode,
	from: NodeKey,
	to: Option<NodeKey>,
	offer: Option<&Offer>,
	form: Option<&Fields>,
	pick: bool,
) -> Markup {
	let plan = offer.map(|o| &o.plan);
	let staged = c.batch.map_or(0, |b| b.changes.len());
	let unlink = matches!(mode, Mode::Unlink);
	let (title, lead, rows) = plan.map_or_else(
		|| unplanned(c.graph, from, to.filter(|_| form.is_some())),
		|p| text(c.next(), p, mode),
	);
	// The submit stages; "Apply now" is the one-step flow.
	// A mount takes the fields as they are now: the server checks them again.
	let add = offer.map(|o| {
		let change = match (&o.change, form) {
			(Change::Wire { from, to, .. }, Some(form)) => change_of(form, *from, *to),
			(change, _) => js_string(&serde_json::to_string(change).unwrap_or_default()),
		};
		format!(
			"evt.preventDefault(); $cvAdd = {change}; @post({})",
			js_string(&c.url("/stage"))
		)
	});
	let now = format!(
		"@post({})",
		js_string(&c.url(if unlink { "/unlink" } else { "/wire" }))
	);
	html! {
		div id="cv-pop" class="ui-cv-pop" popover role="dialog" aria-labelledby="cv-pop-t" aria-describedby="cv-pop-d" {
			form method="post" "data-on:submit"=(add.as_deref().unwrap_or("evt.preventDefault()")) {
				div class="cn-dialog-head" {
					span class={ "ui-dialog-ic" @if unlink { " ui-dialog-ic-err" } } { (if unlink { cv_icon("unlink") } else { cv_icon("plug") }) }
					div {
						h2 class="cn-dialog-title" id="cv-pop-t" { (title) }
						p class="cn-dialog-text" id="cv-pop-d" { (lead) }
					}
				}
				div class="cn-dialog-body" {
					@if pick { (pick_field(c, from, to)) }
					@match form {
						Some(Fields::Mount(form)) => (mount_fields(c, form)),
						Some(Fields::External(form)) => (external_fields(c, form)),
						Some(Fields::Pooled(pooled)) => (pooled_fields(c, *pooled)),
						None => {}
					}
					@if !rows.is_empty() {
						ul class="ui-cv-change" {
							@for (label, body) in &rows { li { b { (label) } span { (body) } } }
						}
						p class="ui-cv-note" { "Nothing changes until you confirm. Secret values stay write-only." }
					}
					(form_error())
				}
				div class="cn-dialog-foot" {
					@if staged > 0 {
						(hides_popover(&format!("Review {staged} staged"))
							.attr("data-on:click", "setTimeout(() => document.getElementById('cv-batch-h')?.focus(), 0)"))
					}
					(cancel(unlink))
					@if offer.is_none() && form.is_some() {
						(Button::new("Add to batch").variant(Variant::Primary).submit().disabled(true))
					}
					@if let Some(offer) = offer {
						@if offer.now {
							(Button::new("Apply now")
								.attr("data-busy-label", "Applying\u{2026}")
								.attr("data-on:click", &now)
								.flag("data-indicator:_busy")
								.attr("data-attr:disabled", "$_busy"))
						}
						(add_button(unlink))
					}
				}
			}
		}
	}
}
