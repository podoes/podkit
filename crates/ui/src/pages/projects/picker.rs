//! The create-resource picker: a page of cards, one per thing an environment can hold, each a
//! link to the page that creates it. The create flows themselves belong to the application,
//! database, model and template pages; this only routes to them.
//!
//! Every link carries `?environment=<id>` so the flow's header shows the right environment.
//! The flows must read it to create the resource there.
//!
//! What can be created is the [`KINDS`] table: a new kind of resource is one more row, and
//! the page never grows. A kind that is designed but not built yet is tagged "Soon": its card
//! links to the page that describes it, when there is one, and is plain text otherwise.

use maud::{Markup, html};

use crate::components::{LogoSize, Size, Variant, button_class, icon, logo, soon_tag};
use crate::extract::TeamCtx;
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::environments::Environment;
use podkit_core::ids::{ProjectId, TeamId};
use podkit_core::projects::Project;

/// How a choice draws its mark.
#[derive(Clone, Copy)]
enum Mark {
	Logo(&'static str),
	Icon(&'static str),
}

// --- the table ---------------------------------------------------------------------------

/// Where the caller is: what a link is built from.
struct Place {
	team: TeamId,
	project: ProjectId,
	/// `environment=<id>`, carried by every link.
	query: String,
	/// The environment's slug, for the pages that name it in their path.
	env: String,
}

/// Where a choice leads.
#[derive(Clone, Copy)]
enum Link {
	/// A page under the project; `extra` is more query, with its own `&`.
	Project {
		path: &'static str,
		extra: &'static str,
	},
	/// A team-level page that is told the project.
	TeamPage { path: &'static str },
	/// A page under the environment.
	InEnv { path: &'static str },
	/// A later feature's page, under the environment.
	SoonInEnv { path: &'static str },
	/// A later feature's page, under the team.
	SoonInTeam { path: &'static str },
	/// A later feature with no page yet.
	Soon,
}

impl Link {
	const fn soon(self) -> bool {
		matches!(
			self,
			Self::SoonInEnv { .. } | Self::SoonInTeam { .. } | Self::Soon
		)
	}

	fn href(self, at: &Place) -> Option<String> {
		Some(match self {
			Self::Project { path, extra } => format!(
				"/teams/{}/projects/{}{path}?{}{extra}",
				at.team, at.project, at.query
			),
			Self::TeamPage { path } => format!(
				"/teams/{}{path}?project={}&{}",
				at.team, at.project, at.query
			),
			Self::InEnv { path } => format!(
				"/teams/{}/projects/{}/{}{path}?{}",
				at.team, at.project, at.env, at.query
			),
			Self::SoonInEnv { path } => format!(
				"/teams/{}/projects/{}/{}{path}",
				at.team, at.project, at.env
			),
			Self::SoonInTeam { path } => format!("/teams/{}{path}", at.team),
			Self::Soon => return None,
		})
	}
}

/// One row of the table. It is offered to a caller who may `create` any of `needs`.
struct Kind {
	key: &'static str,
	group: &'static str,
	title: &'static str,
	summary: &'static str,
	mark: Mark,
	needs: &'static [Resource],
	link: Link,
}

impl Kind {
	fn allowed(&self, ctx: &TeamCtx) -> bool {
		self.needs.iter().any(|r| ctx.perms.can(Action::Create, *r))
	}
}

/// The headings of the page, in order.
const GROUPS: [&str; 4] = ["Application", "Database", "Storage", "More"];

/// A database engine's row: all of them lead to the database form with the engine picked.
const fn engine(
	key: &'static str,
	title: &'static str,
	summary: &'static str,
	extra: &'static str,
) -> Kind {
	Kind {
		key,
		group: "Database",
		title,
		summary,
		mark: Mark::Logo(key),
		needs: &[Resource::Database],
		link: Link::Project {
			path: "/databases/new",
			extra,
		},
	}
}

/// A row for a feature that is designed and not built.
const fn later(
	key: &'static str,
	group: &'static str,
	title: &'static str,
	summary: &'static str,
	icon: &'static str,
	needs: &'static [Resource],
	link: Link,
) -> Kind {
	Kind {
		key,
		group,
		title,
		summary,
		mark: Mark::Icon(icon),
		needs,
		link,
	}
}

/// Everything an environment can hold, in the order of the page.
const KINDS: &[Kind] = &[
	Kind {
		key: "git",
		group: "Application",
		title: "Git repository",
		summary: "Build from GitHub, GitLab, Forgejo or any Git URL, and deploy on every push.",
		mark: Mark::Icon("git-branch"),
		needs: &[Resource::Application],
		link: Link::Project {
			path: "/apps/new",
			extra: "",
		},
	},
	Kind {
		key: "image",
		group: "Application",
		title: "Container image",
		summary: "Run an image from any OCI registry, private ones included.",
		mark: Mark::Icon("box"),
		needs: &[Resource::Application],
		link: Link::Project {
			path: "/apps/new",
			extra: "&source=image",
		},
	},
	later(
		"upload",
		"Application",
		"Upload with podkit up",
		"Push a local folder from your terminal, with no Git repository.",
		"upload",
		&[Resource::Application],
		Link::Soon,
	),
	engine(
		"postgres",
		"PostgreSQL",
		"Relational, the usual default.",
		"&engine=postgres",
	),
	engine(
		"mysql",
		"MySQL",
		"Relational, widely hosted.",
		"&engine=mysql",
	),
	engine("mongodb", "MongoDB", "Document store.", "&engine=mongodb"),
	engine(
		"redis",
		"Redis",
		"In-memory cache and queue.",
		"&engine=redis",
	),
	later(
		"volume",
		"Storage",
		"Volume",
		"Data kept across deploys, a folder of a volume source, or memory. Add one with New volume on the environment page.",
		"hard-drive",
		&[Resource::Volume],
		Link::Soon,
	),
	later(
		"bucket",
		"Storage",
		"Storage bucket",
		"S3-compatible storage hosted by podkit, private by default.",
		"archive",
		&[Resource::Volume],
		Link::SoonInEnv {
			path: "/buckets/new",
		},
	),
	Kind {
		key: "stack",
		group: "More",
		title: "Compose stack",
		summary: "Paste a compose file and run its services as one unit.",
		mark: Mark::Icon("layers"),
		needs: &[Resource::Stack],
		link: Link::Project {
			path: "/stacks/new",
			extra: "",
		},
	},
	Kind {
		key: "template",
		group: "More",
		title: "Template",
		summary: "A curated app from the catalog, with generated secrets and a domain.",
		mark: Mark::Icon("package"),
		needs: &[Resource::Stack, Resource::Application],
		link: Link::Project {
			path: "/templates",
			extra: "",
		},
	},
	Kind {
		key: "model",
		group: "More",
		title: "Model",
		summary: "llama.cpp, Ollama or vLLM behind an OpenAI-compatible endpoint.",
		mark: Mark::Icon("brain"),
		needs: &[Resource::Model],
		link: Link::TeamPage {
			path: "/models/catalog",
		},
	},
	Kind {
		key: "external",
		group: "More",
		title: "External resource",
		summary: "A database or service outside podkit that your applications use.",
		mark: Mark::Icon("link"),
		needs: &[Resource::ExternalResource],
		link: Link::InEnv {
			path: "/external/new",
		},
	},
	later(
		"domain",
		"More",
		"Domain",
		"Route a hostname to an application. Today, add one from an application.",
		"globe",
		&[Resource::Domain],
		Link::Soon,
	),
	later(
		"sandbox",
		"More",
		"Sandbox",
		"A short-lived container for untrusted code.",
		"terminal",
		&[Resource::Application],
		Link::SoonInTeam { path: "/sandboxes" },
	),
	Kind {
		key: "cron",
		group: "More",
		title: "Scheduled task",
		summary: "A one-shot container that runs a command on a cron schedule.",
		mark: Mark::Icon("clock"),
		needs: &[Resource::Cron],
		link: Link::Project {
			path: "/cron/new",
			extra: "&kind=container",
		},
	},
];

// --- the page ----------------------------------------------------------------------------

fn mark_of(mark: Mark) -> Markup {
	match mark {
		Mark::Logo(name) => logo(name, LogoSize::Md),
		Mark::Icon(name) => icon(name),
	}
}

fn card(kind: &Kind, at: &Place) -> Markup {
	let body = html! {
		span class="ui-pk-ic" aria-hidden="true" { (mark_of(kind.mark)) }
		span class="ui-pk-t" {
			b { (kind.title) @if kind.link.soon() { " " (soon_tag()) } }
			small { (kind.summary) }
		}
	};
	html! {
		li {
			@if let Some(href) = kind.link.href(at) {
				a href=(href) class="ui-pk-card" data-kind=(kind.key) { (body) }
			} @else {
				div class="ui-pk-card ui-pk-off" data-kind=(kind.key) { (body) }
			}
		}
	}
}

/// Whether the caller may create anything here at all; the button is hidden otherwise.
pub fn can_create_any(ctx: &TeamCtx) -> bool {
	KINDS.iter().any(|k| !k.link.soon() && k.allowed(ctx))
}

/// The button that opens the picker.
pub fn open_button(href: &str) -> Markup {
	html! {
		a href=(href) class=(button_class(Variant::Default, Size::Md)) {
			(icon("plus")) "Create"
		}
	}
}

/// The body of the picker page: what the caller may create here, by group.
pub fn page(ctx: &TeamCtx, project: &Project, env: &Environment) -> Markup {
	let at = Place {
		team: ctx.team.id,
		project: project.id,
		query: format!("environment={}", env.id),
		env: env.slug.clone(),
	};
	let allowed: Vec<&Kind> = KINDS.iter().filter(|k| k.allowed(ctx)).collect();
	let cancel = format!(
		"/teams/{}/projects/{}/{}",
		ctx.team.id, project.id, env.slug
	);
	html! {
		div class="ui-wide ui-pk-page" {
			header class="ui-page-head" {
				div class="ui-page-title" {
					h1 { "Create in " (env.name) }
					p class="ui-lede" {
						"Pick what to add. Everything lands in " (project.name) " · " (env.name) "."
					}
				}
				div class="ui-page-actions" {
					a href=(cancel) class=(button_class(Variant::Outline, Size::Md)) { "Cancel" }
				}
			}
			@for group in GROUPS {
				@if allowed.iter().any(|k| k.group == group) {
					section class="ui-pk-section" aria-label=(group) {
						h2 class="ui-pk-group" { (group) }
						ul class="ui-pk-grid" {
							@for kind in allowed.iter().filter(|k| k.group == group) {
								(card(kind, &at))
							}
						}
					}
				}
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_mark_that_is_an_icon_and_one_that_is_a_logo_both_render() {
		let html = mark_of(Mark::Icon("package")).into_string();
		assert!(html.contains("data-icon=\"package\""), "{html}");
		let html = mark_of(Mark::Logo("redis")).into_string();
		assert!(html.contains("data-logo="), "{html}");
	}

	fn at() -> Place {
		Place {
			team: TeamId(1),
			project: ProjectId(2),
			query: "environment=3".to_owned(),
			env: "production".to_owned(),
		}
	}

	#[test]
	fn followups_picker_table_keys_are_unique_and_every_link_carries_the_environment() {
		let mut keys: Vec<&str> = KINDS.iter().map(|k| k.key).collect();
		keys.sort_unstable();
		keys.dedup();
		assert_eq!(keys.len(), KINDS.len(), "a key is used twice");
		for kind in KINDS {
			assert!(!kind.needs.is_empty(), "{} is offered to nobody", kind.key);
			assert!(GROUPS.contains(&kind.group), "{} is never drawn", kind.key);
			if !kind.link.soon() {
				let href = kind.link.href(&at()).unwrap();
				assert!(href.contains("environment=3"), "{} -> {href}", kind.key);
			}
		}
	}

	#[test]
	fn followups_picker_table_builds_the_links_the_flows_read() {
		let at = at();
		let by = |key: &str| {
			let kind = KINDS.iter().find(|k| k.key == key).unwrap();
			kind.link.href(&at).unwrap()
		};
		assert_eq!(by("git"), "/teams/1/projects/2/apps/new?environment=3");
		assert_eq!(
			by("image"),
			"/teams/1/projects/2/apps/new?environment=3&source=image"
		);
		assert_eq!(
			by("postgres"),
			"/teams/1/projects/2/databases/new?environment=3&engine=postgres"
		);
		assert_eq!(
			by("cron"),
			"/teams/1/projects/2/cron/new?environment=3&kind=container"
		);
		assert_eq!(
			by("model"),
			"/teams/1/models/catalog?project=2&environment=3"
		);
		assert_eq!(
			by("template"),
			"/teams/1/projects/2/templates?environment=3"
		);
		assert_eq!(by("bucket"), "/teams/1/projects/2/production/buckets/new");
		assert_eq!(
			by("external"),
			"/teams/1/projects/2/production/external/new?environment=3"
		);
		assert_eq!(by("sandbox"), "/teams/1/sandboxes");
	}
}
