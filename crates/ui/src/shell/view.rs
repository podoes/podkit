//! What the sidebar's live parts are drawn for: the page, and the project "in hand". A page
//! load takes it from the request; the actions and the poll that re-render the parts are told
//! it in their address, so they draw the same thing.

use std::collections::{HashMap, HashSet};

use podkit_core::ids::{ApplicationId, DatabaseId, ModelId};
use podkit_core::projects::nav::{NavProject, NavResource};
use podkit_core::projects::overview::ResourceKind;
use podkit_core::sidebar::{self, Folder, ResourceRef};

use super::prefs;
use crate::extract::TeamCtx;
use crate::pages::{apps, databases, models, stacks};

pub struct View {
	/// The path of the page, to mark what is current.
	pub at: String,
	/// The project the page is in, else the one the person was last in, else the first.
	pub project: Option<i64>,
	/// The environment of that project whose resources are listed.
	pub environment: Option<i64>,
	/// Its name, when known.
	pub environment_name: Option<String>,
	/// Inside an application or the settings, where the team's places are not shown.
	pub place: bool,
}

/// The first environment of a project that holds anything: ids grow with time, and the
/// production environment is made first.
fn first_environment(project: &NavProject) -> Option<i64> {
	project.resources.iter().map(|r| r.environment.0).min()
}

impl View {
	pub fn of_page(ctx: &TeamCtx, place: bool) -> Self {
		let at = ctx.path.clone();
		if let Some(scope) = &ctx.scope {
			return Self {
				at,
				project: Some(scope.project.id.0),
				environment: Some(scope.environment.id.0),
				environment_name: Some(scope.environment.name.clone()),
				place,
			};
		}
		let remembered = prefs::last_project()
			.and_then(|(p, e)| Some((ctx.nav.iter().find(|n| n.id.0 == p)?, Some(e))));
		let (project, environment) = remembered
			.or_else(|| ctx.nav.first().map(|p| (p, None)))
			.map_or((None, None), |(p, e)| {
				(Some(p.id.0), e.or_else(|| first_environment(p)))
			});
		Self {
			at,
			project,
			environment,
			environment_name: None,
			place,
		}
	}

	/// The query string that tells a re-render what this view is.
	pub fn query(&self) -> String {
		let mut q = url::form_urlencoded::Serializer::new(String::new());
		q.append_pair("at", &self.at);
		if let Some(p) = self.project {
			q.append_pair("p", &p.to_string());
		}
		if let Some(e) = self.environment {
			q.append_pair("e", &e.to_string());
		}
		if let Some(name) = &self.environment_name {
			q.append_pair("en", name);
		}
		if self.place {
			q.append_pair("place", "1");
		}
		q.finish()
	}

	/// The project in hand, if the team's list has it (so a foreign id shows nothing).
	pub fn current_project<'a>(&self, ctx: &'a TeamCtx) -> Option<&'a NavProject> {
		ctx.nav.iter().find(|p| Some(p.id.0) == self.project)
	}
}

pub fn resource_url(ctx: &TeamCtx, project: &NavProject, resource: &NavResource) -> String {
	let (team, project, id) = (ctx.team.id, project.id, resource.id);
	match resource.kind {
		ResourceKind::Application => apps::app_url(team, project, ApplicationId(id)),
		ResourceKind::Database => databases::database_url(team, project, DatabaseId(id)),
		ResourceKind::Model => models::model_url(team, project, ModelId(id)),
		ResourceKind::Stack => stacks::stack_url(team, project, id),
		ResourceKind::Volume => format!("/teams/{team}/projects/{project}/volumes/{id}"),
		ResourceKind::External => format!("/teams/{team}/projects/{project}/external/{id}"),
		ResourceKind::Bucket => format!("/teams/{team}/projects/{project}/buckets/{id}"),
		// The sidebar lists no domains.
		ResourceKind::Domain => format!("/teams/{team}/projects/{project}"),
	}
}

pub fn reference(resource: &NavResource) -> ResourceRef {
	ResourceRef {
		kind: resource.kind,
		id: resource.id,
	}
}

/// The team's resources by id, each with its project: what stored preferences point into.
pub fn index(ctx: &TeamCtx) -> HashMap<ResourceRef, (&NavProject, &NavResource)> {
	ctx.nav
		.iter()
		.flat_map(|p| p.resources.iter().map(move |r| (reference(r), (p, r))))
		.collect()
}

/// Where each resource that shares its name with another one is, in the words that tell them
/// apart: the project, the environment, or both. One whose name is its own is not in it.
pub fn whereabouts(projects: &[NavProject]) -> HashMap<ResourceRef, String> {
	let mut named: HashMap<String, Vec<(&NavProject, &NavResource)>> = HashMap::new();
	for project in projects {
		for resource in &project.resources {
			let same = named.entry(resource.name.to_lowercase()).or_default();
			same.push((project, resource));
		}
	}
	let mut found = HashMap::new();
	for same in named.values().filter(|same| same.len() > 1) {
		for (project, resource) in same {
			let elsewhere = same.iter().any(|(p, _)| p.id != project.id);
			let beside = same
				.iter()
				.any(|(p, r)| p.id == project.id && r.environment != resource.environment);
			let place = match (elsewhere, beside) {
				(true, true) => format!("{}, {}", project.name, resource.environment_name),
				(false, true) => resource.environment_name.clone(),
				_ => project.name.clone(),
			};
			found.insert(reference(resource), place);
		}
	}
	found
}

/// The folders of `project`: as stored once the person arranged it, else the defaults.
pub fn folders(ctx: &TeamCtx, project: &NavProject) -> Vec<Folder> {
	if ctx.side.arranged.contains(&project.id) {
		ctx.side
			.folders
			.iter()
			.filter(|f| f.project == project.id)
			.cloned()
			.collect()
	} else {
		let all: Vec<ResourceRef> = project.resources.iter().map(reference).collect();
		sidebar::default_folders(project.id, &all)
	}
}

/// The letters on each resource's tile: two for a name of two words or a model, `Pg` for
/// Postgres, else the first letter, and two where an earlier resource of the project took it.
pub fn tile_letters(project: &NavProject) -> HashMap<ResourceRef, String> {
	let mut taken = HashSet::new();
	project
		.resources
		.iter()
		.map(|r| {
			let mut words = r
				.name
				.split(|c: char| !c.is_alphanumeric())
				.filter(|w| !w.is_empty());
			let first = words.next().unwrap_or("?");
			let second = words.next();
			let title = |s: &str| {
				let mut c = s.chars();
				c.next().map_or_else(String::new, |f| {
					f.to_uppercase()
						.chain(c.take(1).flat_map(char::to_lowercase))
						.collect()
				})
			};
			let one: String = title(first).chars().take(1).collect();
			let letters = if r.engine.as_deref() == Some("postgres") {
				"Pg".to_owned()
			} else if let Some(second) = second {
				one + &second.chars().take(1).collect::<String>().to_lowercase()
			} else if r.kind == ResourceKind::Model || taken.contains(&one) {
				title(first)
			} else {
				one
			};
			taken.insert(letters.clone());
			(reference(r), letters)
		})
		.collect()
}

#[cfg(test)]
mod tests {
	use podkit_core::ids::{EnvironmentId, ProjectId};
	use podkit_core::projects::nav::NavState;

	use super::*;

	#[test]
	fn only_a_shared_name_says_where_it_is() {
		let app = |id, environment, name: &str| NavResource {
			kind: ResourceKind::Application,
			id,
			environment: EnvironmentId(environment),
			environment_name: format!("env{environment}"),
			name: name.to_owned(),
			engine: None,
			state: NavState::Quiet,
		};
		let project = |id, resources| NavProject {
			id: ProjectId(id),
			name: format!("p{id}"),
			resources,
		};
		let found = whereabouts(&[
			project(
				1,
				vec![app(1, 1, "api"), app(2, 2, "api"), app(3, 1, "web")],
			),
			project(
				2,
				vec![app(4, 3, "API"), app(5, 3, "docs"), app(6, 4, "docs")],
			),
		]);
		let of = |id| {
			let kind = ResourceKind::Application;
			found.get(&ResourceRef { kind, id }).map(String::as_str)
		};
		assert_eq!(of(1), Some("p1, env1"));
		assert_eq!(of(2), Some("p1, env2"));
		assert_eq!(of(3), None);
		assert_eq!(of(4), Some("p2"));
		assert_eq!(of(5), Some("env3"));
	}

	#[test]
	fn tiles_tell_the_resources_of_a_project_apart() {
		let resource = |id, kind, name: &str, engine: Option<&str>| NavResource {
			kind,
			id,
			environment: EnvironmentId(1),
			environment_name: "production".to_owned(),
			name: name.to_owned(),
			engine: engine.map(str::to_owned),
			state: NavState::Quiet,
		};
		let project = NavProject {
			id: ProjectId(1),
			name: "p".to_owned(),
			resources: vec![
				resource(1, ResourceKind::Application, "web", None),
				resource(2, ResourceKind::Application, "worker", None),
				resource(3, ResourceKind::Application, "home-assistant", None),
				resource(4, ResourceKind::Database, "store", Some("postgres")),
				resource(5, ResourceKind::Model, "ollama", None),
			],
		};
		let letters = tile_letters(&project);
		let of = |id, kind| letters[&ResourceRef { kind, id }].clone();
		assert_eq!(of(1, ResourceKind::Application), "W");
		assert_eq!(of(2, ResourceKind::Application), "Wo");
		assert_eq!(of(3, ResourceKind::Application), "Ha");
		assert_eq!(of(4, ResourceKind::Database), "Pg");
		assert_eq!(of(5, ResourceKind::Model), "Ol");
	}
}
