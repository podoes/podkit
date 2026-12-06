//! How an import's report looks: what was read, how much of it mapped, then what did not map,
//! grouped by how much it matters. The plan and the apply report under it are [`crate::pages::iac`]'s views.
//!
//! Everything in a note (a name, a message) came from another platform's API, so all of it goes
//! through maud's escaping. Nothing here is `PreEscaped`, and a secret is not in a report.

use maud::{Markup, html};

use crate::components::Tone;
use podkit_core::importers::{Counts, Level, Note, Parity, Report, Source};

pub const RESULT: &str = "import-result";

fn level_name(level: Level) -> &'static str {
	match level {
		Level::Skipped => "Left out",
		Level::Unmapped => "Not supported",
		Level::Check => "Check",
	}
}

fn level_help(level: Level) -> &'static str {
	match level {
		Level::Skipped => "These were not imported at all.",
		Level::Unmapped => "podkit has no field for these settings, so they were dropped.",
		Level::Check => "Imported, but look at these before the first deploy.",
	}
}

fn level_tone(level: Level) -> Tone {
	match level {
		Level::Skipped => Tone::Danger,
		Level::Unmapped => Tone::Warning,
		Level::Check => Tone::Progress,
	}
}

fn count(n: usize, one: &str, many: &str) -> String {
	format!("{n} {}", if n == 1 { one } else { many })
}

fn counts(c: &Counts) -> Markup {
	let parts = [
		(c.projects, "project", "projects"),
		(c.environments, "environment", "environments"),
		(c.apps, "application", "applications"),
		(c.databases, "database", "databases"),
		(c.stacks, "stack", "stacks"),
		(c.domains, "domain", "domains"),
		(c.volumes, "volume", "volumes"),
		(c.variables, "variable", "variables"),
	];
	html! {
		ul class="ui-import-counts" aria-label="Read from the source" {
			@for (n, one, many) in parts {
				@if n > 0 { li { (count(n, one, many)) } }
			}
		}
	}
}

/// Per kind of object: imported, left out, and settings without a field; the score above it.
fn parity(score: usize, rows: &[Parity]) -> Markup {
	html! {
		section class="ui-import-group" aria-label="Parity" {
			h3 class="ui-iac-sub" { "Parity " span class="ui-hint" { (score) "% imported" } }
			table class="ui-table" {
				caption class="ui-visually-hidden" { "What was imported, left out and not supported, by type" }
				thead {
					tr {
						th scope="col" { "Type" }
						th scope="col" { "Imported" }
						th scope="col" { "Left out" }
						th scope="col" { "Not supported" }
					}
				}
				tbody {
					@for p in rows {
						tr {
							th scope="row" { (p.kind.label()) }
							td data-label="Imported" { (p.mapped) }
							td data-label="Left out" { (p.skipped) }
							td data-label="Not supported" { (p.unsupported) }
						}
					}
				}
			}
		}
	}
}

fn group(level: Level, notes: &[&Note]) -> Markup {
	html! {
		section class="ui-import-group" aria-label=(level_name(level)) {
			h3 class="ui-iac-sub" {
				span class=(level_tone(level).badge_class()) { (level_name(level)) }
				" " span class="ui-hint" { (notes.len()) }
			}
			p class="ui-hint" { (level_help(level)) }
			ul class="ui-import-notes" {
				@for n in notes {
					li {
						@if !n.at.is_empty() { code class="font-mono text-xs" { (n.at) } " " }
						(n.message)
					}
				}
			}
		}
	}
}

/// What was read, and what did not map.
pub fn report(source: Source, r: &Report) -> Markup {
	let of = |level: Level| -> Vec<&Note> { r.notes.iter().filter(|n| n.level == level).collect() };
	html! {
		div class="ui-iac" {
			p class="ui-iac-sum" role="status" {
				span class=(Tone::Success.badge_class()) { "Read from " (source.label()) }
				span class="ui-hint" { "Nothing has been made yet." }
			}
			(counts(&r.counts))
			@let rows = r.parity();
			@if !rows.is_empty() { (parity(r.score_percent(), &rows)) }
			@for level in [Level::Skipped, Level::Unmapped, Level::Check] {
				@let notes = of(level);
				@if !notes.is_empty() { (group(level, &notes)) }
			}
		}
	}
}
