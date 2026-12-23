//! The review bar of staged changes: one line per change, what redeploys, and after an apply
//! what was done. The list itself lives in the page (`cvStaged`) and in `sessionStorage`.

use maud::{Markup, html};

use super::view::Cx;
use crate::components::{BUTTON, BUTTON_OUTLINE, Size, Variant, button_class};
use crate::sse::js_string;
use podkit_core::ids::ProjectId;
use podkit_core::projects::graph::rules::{self, Change, Intent, Plan, Step};
use podkit_core::projects::graph::{Graph, NodeKey};
use podkit_core::projects::overview::ResourceKind;

/// Where a project's staged list is kept in the browser.
pub fn storage_key(project: ProjectId) -> String {
	format!("podkit:canvas:{project}")
}

/// What an apply that stopped part of the way did.
pub struct Report {
	pub applied: Vec<String>,
	/// The change that failed, and why.
	pub failed: (String, String),
	pub not_run: Vec<String>,
}

pub fn count(n: usize) -> String {
	format!("{n} staged {}", if n == 1 { "change" } else { "changes" })
}

/// One change in words; without a plan (a change that cannot run) from its ends alone.
pub fn line(graph: &Graph, change: &Change, plan: Option<&Plan>) -> String {
	let name = |k: NodeKey| {
		graph
			.node(k)
			.map_or("a deleted resource", |n| n.name.as_str())
	};
	let (from, to, unwire) = match change {
		Change::Wire { from, to, .. } => (*from, *to, false),
		Change::Unwire { from, to, .. } => (*from, *to, true),
	};
	let Some(plan) = plan else {
		return if unwire {
			format!("Unlink {} from {}", name(from), name(to))
		} else {
			format!("Connect {} to {}", name(from), name(to))
		};
	};
	let (a, b) = plan.ends();
	let (a, b) = (name(a), name(b));
	let step = plan
		.steps
		.iter()
		.find(|s| !matches!(s, Step::Redeploy { .. }));
	let keys = || {
		plan.steps
			.iter()
			.filter_map(|s| match s {
				Step::SetVariable { key, .. } | Step::RemoveVariable { key, .. } => {
					Some(key.as_str())
				}
				_ => None,
			})
			.collect::<Vec<_>>()
			.join(", ")
	};
	match (step, &plan.intent) {
		(Some(Step::SetVariable { .. }), Intent::External { .. }) => {
			format!("Add {} to {a}", keys())
		}
		(Some(Step::RemoveVariable { .. }), Intent::External { .. }) => {
			format!("Unlink {a} from {b}, remove {}", keys())
		}
		(Some(Step::SetVariable { key, .. }), _) => format!("Add {key} to {a}"),
		(Some(Step::RemoveVariable { key, .. }), _) => {
			format!("Unlink {a} from {b}, remove {key}")
		}
		(Some(Step::AttachVolume { path, .. }), _) => format!("Mount {b} into {a} at {path}"),
		(Some(Step::DetachVolume { .. }), _) => format!("Unmount {b} from {a}"),
		(Some(Step::MoveDomain { path, .. }), _) => format!("Point {a}{path} at {b}"),
		(Some(Step::UnlinkModel { .. }), _) => format!("Unlink {a} from {b}"),
		(Some(Step::LeaveNetwork { network, .. }), _) => format!("Take {a} off {network}"),
		(_, Intent::Network { .. }) => format!("Put {a} and {b} on one network"),
		_ => format!("Link {a} to {b}"),
	}
}

/// The lines of the changes in the batch of `c`.
pub fn lines(c: &Cx<'_>) -> Vec<String> {
	c.batch.map_or_else(Vec::new, |b| {
		b.changes
			.iter()
			.enumerate()
			.map(|(i, change)| line(c.next(), change, b.items.get(i).map(|item| &item.plan)))
			.collect()
	})
}

/// `worker redeploys once`, or `2 applications redeploy once`.
fn redeploy_words(c: &Cx<'_>, keys: &[NodeKey]) -> String {
	match keys {
		[] => "Nothing redeploys".to_owned(),
		[one] => format!(
			"{} redeploys once, at the end",
			c.next()
				.node(*one)
				.map_or("A resource", |n| n.name.as_str())
		),
		many => format!(
			"{} {} redeploy once, at the end",
			many.len(),
			if many.iter().all(|k| k.kind == ResourceKind::Application) {
				"applications"
			} else {
				"resources"
			}
		),
	}
}

/// The bar under the map, empty when there is nothing to say. `refused` is the change that
/// cannot run and why.
pub fn bar(c: &Cx<'_>, refused: Option<(usize, &str)>, report: Option<&Report>) -> Markup {
	let lines = lines(c);
	let redeploys = c.batch.map_or_else(Vec::new, rules::Batch::redeploys);
	let stage = js_string(&c.url("/stage"));
	let n = lines.len();
	let discard = format!(
		"$cvStaged = ''; $cvAdd = ''; $cvFocus = 0; sessionStorage.removeItem({}); @post({stage})",
		js_string(&storage_key(c.graph.project.id))
	);
	let apply = format!("$cvAdd = ''; @post({})", js_string(&c.url("/apply")));
	let drop = |i: usize| {
		format!(
			"$cvStaged = JSON.stringify(JSON.parse($cvStaged).toSpliced({i}, 1)); $cvAdd = ''; $cvFocus = {i}; @post({stage})"
		)
	};
	html! {
		div id="cv-batch" {
			@if n > 0 || report.is_some() {
				section class="ui-cv-batch" aria-labelledby="cv-batch-h" {
					div class="ui-cv-batch-head" {
						div {
							h3 id="cv-batch-h" tabindex="-1" { (count(n)) }
							@if n > 0 { p { (redeploy_words(c, &redeploys)) } }
						}
						@if n > 0 {
							div class="ui-cv-batch-a" {
								button type="button" class=(BUTTON_OUTLINE) "data-on:click"=(discard) "data-attr:disabled"="$_busy" { "Discard" }
								button type="button" class=(BUTTON) disabled[refused.is_some()]
									data-busy-label="Applying\u{2026}" "data-on:click"=(apply) "data-indicator:_busy"
									"data-attr:disabled"=[refused.is_none().then_some("$_busy")] {
									"Apply " (n) @if n == 1 { " change" } @else { " changes" }
								}
							}
						}
					}
					@if let Some(report) = report {
						dl class="ui-cv-batch-report" {
							@for done in &report.applied { dt { "Applied" } dd { (done) } }
							dt { "Failed" } dd { (report.failed.0) ": " (report.failed.1) }
							@for left in &report.not_run { dt { "Not run" } dd { (left) } }
						}
					}
					@if let Some((at, why)) = refused {
						p class="ui-cv-batch-err" role="alert" {
							"Change " (at + 1) " can't be applied: " (why) ". Remove it to apply the rest."
						}
					}
					@if n > 0 {
						ol class="ui-cv-batch-list" aria-label="Review steps" {
							@for (i, line) in lines.iter().enumerate() {
								li data-i=(i) "data-on:keydown"={ "(evt.key === 'Delete' || evt.key === 'Backspace') && (evt.preventDefault(), " (drop(i).replace("; ", ", ")) ")" } {
									span { (line) }
									button type="button" class=(button_class(Variant::Ghost, Size::Sm))
										aria-label={ "Remove: " (line) } "data-on:click"=(drop(i)) { "Remove" }
								}
							}
						}
						@if !redeploys.is_empty() {
							p class="ui-cv-batch-end" {
								"At the end: "
								@for (i, key) in redeploys.iter().enumerate() {
									@if i > 0 { ", " }
									"redeploy " (c.next().node(*key).map_or("a resource", |r| r.name.as_str()))
								}
								"."
							}
						}
					}
				}
			}
		}
	}
}
