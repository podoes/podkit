//! The part of the sidebar that is about resources: the favourites grid, the project in hand
//! with its folders, and what was opened lately. Every resource has one menu (the dots, a
//! right click or the menu key), which is also how the keyboard does what dragging does:
//! `side.js` turns a drop into a click on the item that names the target.

use crate::pages::project_url;
use std::collections::{HashMap, HashSet};

use maud::{Markup, html};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::projects::nav::{NavProject, NavResource, NavState};
use podkit_core::projects::overview::ResourceKind;
use podkit_core::sidebar::{Folder, ResourceRef};

use super::sidebar::{state_mark, state_word};
use super::view::{self, View};
use crate::components::{
	MENU_ITEM, MENU_ITEM_DANGER, dropdown_menu, icon, menu_link, menu_separator,
};
use crate::extract::TeamCtx;
use crate::sse::js_string;

/// The menu button of a row and of a folder.
const MORE: &str = "ui-side-more";
/// Recent resources listed, at most.
const RECENTS: usize = 5;

/// The `@post` of a sidebar action, which answers with the parts re-rendered.
fn post(ctx: &TeamCtx, view: &View, action: &str) -> String {
	let sep = if action.contains('?') { '&' } else { '?' };
	let url = format!("/teams/{}/side/{action}{sep}{}", ctx.team.id, view.query());
	format!("@post({})", js_string(&url))
}

fn reference_value(r: ResourceRef) -> String {
	format!("{}:{}", r.kind.slug(), r.id)
}

fn tile(resource: &NavResource, letters: &str) -> Markup {
	let kind = resource.engine.as_deref().unwrap_or(resource.kind.slug());
	html! { span class="ui-tile" data-k=(kind) aria-hidden="true" { (letters) } }
}

/// Everything a row's menu and markup need, read once.
struct Rows<'a> {
	ctx: &'a TeamCtx,
	view: &'a View,
	favourites: HashSet<ResourceRef>,
	/// The folders of the project in hand, which is where a resource of it can be moved.
	folders: Vec<Folder>,
	letters: HashMap<ResourceRef, String>,
	/// Where a resource is, for those that share a name with another.
	places: HashMap<ResourceRef, String>,
}

impl<'a> Rows<'a> {
	fn new(ctx: &'a TeamCtx, view: &'a View) -> Self {
		let folders = view
			.current_project(ctx)
			.map(|p| view::folders(ctx, p))
			.unwrap_or_default();
		Self {
			ctx,
			view,
			favourites: ctx.side.favourites.iter().copied().collect(),
			folders,
			letters: ctx.nav.iter().flat_map(view::tile_letters).collect(),
			places: view::whereabouts(&ctx.nav),
		}
	}

	fn letters(&self, r: &NavResource) -> &str {
		self.letters
			.get(&view::reference(r))
			.map_or("?", String::as_str)
	}

	fn menu(&self, section: &str, project: &NavProject, resource: &NavResource) -> Markup {
		let r = view::reference(resource);
		let url = view::resource_url(self.ctx, project, resource);
		let id = format!("side-menu-{section}-{}-{}", r.kind.slug(), r.id);
		let value = reference_value(r);
		let fav = self.favourites.contains(&r);
		let can_deploy = resource.kind == ResourceKind::Application
			&& self.ctx.perms.can(Action::Create, Resource::Deployment);
		let here = Some(project.id.0) == self.view.project;
		let inside = here
			.then(|| self.folders.iter().find(|f| f.members.contains(&r)))
			.flatten();
		let command = |action: &str, drop: &str, icon_name: &str, label: &str| {
			html! {
				button type="button" class=(MENU_ITEM) data-side-drop=[(!drop.is_empty()).then_some(drop)]
					"data-on:click"=(post(self.ctx, self.view, action)) {
					(icon(icon_name)) (label)
				}
			}
		};
		let items = html! {
			@if can_deploy {
				button type="button" class=(MENU_ITEM) "data-on:click"={ "@post(" (js_string(&format!("{url}/deploy"))) ")" } {
					(icon("rocket")) "Deploy"
				}
			}
			@if !matches!(
				resource.kind,
				ResourceKind::Model | ResourceKind::Volume | ResourceKind::External | ResourceKind::Bucket
			) {
				(menu_link(&format!("{url}/logs"), &html! { (icon("scroll-text")) "Logs" }))
			}
			@if fav {
				(command(&format!("favourite?ref={value}&on=false"), "", "star", "Remove from favourites"))
			} @else {
				(command(&format!("favourite?ref={value}&on=true"), "favourite", "star", "Add to favourites"))
			}
			@if here && !self.folders.is_empty() {
				(menu_separator())
				@for folder in &self.folders {
					@if inside.map(|f| f.id) != Some(folder.id) {
						(command(&format!("move?ref={value}&folder={}", folder.id), &format!("f{}", folder.id), "folder", &format!("Move to {}", folder.name)))
					}
				}
				@if let Some(folder) = inside {
					(command(&format!("move?ref={value}&folder=none"), "loose", "undo-2", &format!("Take out of {}", folder.name)))
				}
			}
		};
		dropdown_menu(
			&id,
			MORE,
			&format!("Actions for {}", resource.name),
			&icon("ellipsis"),
			&items,
		)
	}

	/// One resource as a line: its tile, name, state and menu.
	fn row(&self, section: &str, project: &NavProject, resource: &NavResource) -> Markup {
		let r = view::reference(resource);
		let url = view::resource_url(self.ctx, project, resource);
		let current = crate::shell::nav::is_on(&self.view.at, &url);
		let id = format!("side-row-{section}-{}-{}", r.kind.slug(), r.id);
		// Under its project's name a row needs no more than its own.
		let place = self.places.get(&r).filter(|_| section != "p");
		html! {
			li id=(id) class="ui-side-item" data-side-item {
				a href=(url) class="ui-nav-link ui-side-res" draggable="true" aria-current=[current.then_some("page")] {
					(tile(resource, self.letters(resource)))
					span class="ui-nav-label" {
						(resource.name)
						@if let Some(place) = place { small class="ui-side-where" { (place) } }
					}
					(state_mark(resource.kind, resource.state))
				}
				(self.menu(section, project, resource))
			}
		}
	}

	fn favourite(&self, project: &NavProject, resource: &NavResource) -> Markup {
		let r = view::reference(resource);
		let url = view::resource_url(self.ctx, project, resource);
		let current = crate::shell::nav::is_on(&self.view.at, &url);
		let id = format!("side-fav-{}-{}", r.kind.slug(), r.id);
		let tip = format!("{id}-tip");
		let word = state_word(resource.kind, resource.state);
		let mut name = resource.name.clone();
		if let Some(place) = self.places.get(&r) {
			name = format!("{name} in {place}");
		}
		if let Some(word) = word {
			name = format!("{name}, {}", word.to_lowercase());
		}
		let tone = match resource.state {
			NavState::Quiet => "ui-fav",
			NavState::Busy => "ui-fav ui-fav-busy",
			NavState::Failed => "ui-fav ui-fav-failed",
		};
		html! {
			li id=(id) class="ui-side-item ui-fav-item" data-side-item {
				a href=(url) class=(tone) draggable="true" aria-label=(name) aria-current=[current.then_some("page")] interestfor=(tip) {
					(tile(resource, self.letters(resource)))
					span class="ui-fav-name" { (resource.name) }
					@if resource.state == NavState::Failed {
						span class="ui-fav-mark ui-dot ui-dot-danger" aria-hidden="true" {}
					}
					@if resource.state == NavState::Busy {
						span class="ui-fav-mark ui-dot ui-dot-progress" aria-hidden="true" {}
					}
				}
				div id=(tip) popover="hint" class="ui-tip ui-tip-side" { (name) }
				(self.menu("fav", project, resource))
			}
		}
	}
}

/// The favourites grid. With none it is only a place to drop one, shown while dragging.
pub fn favourites(ctx: &TeamCtx, view: &View) -> Markup {
	let rows = Rows::new(ctx, view);
	let index = view::index(ctx);
	let found: Vec<_> = ctx
		.side
		.favourites
		.iter()
		.filter_map(|r| index.get(r))
		.collect();
	html! {
		section id="side-favs" class="ui-favs" aria-label="Favourites" data-side-target="favourite"
			data-empty[found.is_empty()] {
			@if found.is_empty() {
				p class="ui-favs-drop" aria-hidden="true" { "Drop here to favourite" }
			} @else {
				ul class="ui-favs-grid" {
					@for (project, resource) in found {
						(rows.favourite(project, resource))
					}
				}
			}
		}
	}
}

/// A dialog-like popover with one name field, for a new folder and for renaming one.
fn name_form(
	ctx: &TeamCtx,
	view: &View,
	id: &str,
	title: &str,
	value: &str,
	action: &str,
) -> Markup {
	let sep = if action.contains('?') { '&' } else { '?' };
	let url = format!("/teams/{}/side/{action}{sep}{}", ctx.team.id, view.query());
	let submit = format!(
		"evt.preventDefault(); @post({}, {{contentType: 'form'}}); el.closest('[popover]').hidePopover()",
		js_string(&url)
	);
	let input = format!("{id}-name");
	html! {
		div id=(id) popover class="ui-side-form" {
			form "data-on:submit"=(submit) {
				label for=(input) { (title) }
				input id=(input) name="name" type="text" value=(value) required maxlength="40" autocomplete="off" autofocus;
				button type="submit" class="cn-button cn-button-secondary cn-button-sm" { "Save" }
			}
		}
	}
}

fn folder(rows: &Rows<'_>, project: &NavProject, f: &Folder, resources: &[&NavResource]) -> Markup {
	let ctx = rows.ctx;
	let view = rows.view;
	let members: Vec<&&NavResource> = resources
		.iter()
		.filter(|r| f.members.contains(&view::reference(r)))
		.collect();
	// A closed folder still shows what is current, busy or broken.
	let speaks = |r: &NavResource| {
		r.state != NavState::Quiet
			|| crate::shell::nav::is_on(&view.at, &view::resource_url(ctx, project, r))
	};
	let shown: Vec<&&&NavResource> = members.iter().filter(|r| f.open || speaks(r)).collect();
	let hidden = members.len() - shown.len();
	let count = match (hidden, shown.len()) {
		(0, _) => String::new(),
		(n, 0) => n.to_string(),
		(n, _) => format!("{n} more"),
	};
	let op = format!("folder/{}?project={}", f.id, project.id.0);
	let toggle = post(
		ctx,
		view,
		&format!("{op}&op={}", if f.open { "close" } else { "open" }),
	);
	let rename = format!("side-rename-{}", f.id.unsigned_abs());
	let rename = if f.id < 0 {
		format!("{rename}-default")
	} else {
		rename
	};
	let noun = if f.name == "Data" { "data" } else { "apps" };
	html! {
		li class="ui-side-folder" data-side-target={ "f" (f.id) } {
			div class="ui-side-item" data-side-item {
				button type="button" class="ui-nav-link ui-side-folder-name" aria-expanded=(f.open.to_string()) "data-on:click"=(toggle) {
					(icon(if f.open { "folder-open" } else { "folder" }))
					span class="ui-nav-label" { (f.name) }
					@if !count.is_empty() { span class="ui-side-count" { (count) } }
				}
				(dropdown_menu(
					&format!("side-folder-menu-{rename}"),
					MORE,
					&format!("Actions for folder {}", f.name),
					&icon("ellipsis"),
					&html! {
						button type="button" class=(MENU_ITEM) command="toggle-popover" commandfor=(rename) {
							(icon("pencil")) "Rename"
						}
						button type="button" class=(MENU_ITEM_DANGER) "data-on:click"=(post(ctx, view, &format!("{op}&op=delete"))) {
							(icon("x")) "Remove folder, keep " (noun)
						}
					},
				))
			}
			(name_form(ctx, view, &rename, "Folder name", &f.name, &format!("{op}&op=rename")))
			@if !shown.is_empty() {
				ul class="ui-side-folder-list" aria-label=(f.name) {
					@for r in shown { (rows.row("p", project, r)) }
				}
			}
		}
	}
}

fn project_part(rows: &Rows<'_>, project: &NavProject) -> Markup {
	let ctx = rows.ctx;
	let view = rows.view;
	let url = project_url(ctx.team.id, project.id);
	let resources: Vec<&NavResource> = project
		.resources
		.iter()
		.filter(|r| Some(r.environment.0) == view.environment)
		.collect();
	let foldered: HashSet<ResourceRef> = rows
		.folders
		.iter()
		.flat_map(|f| f.members.iter().copied())
		.collect();
	// On the project's own pages (not on one of its resources) the name is what is current.
	let on_resource = resources
		.iter()
		.any(|r| crate::shell::nav::is_on(&view.at, &view::resource_url(ctx, project, r)));
	let on_project = !on_resource && crate::shell::nav::is_on(&view.at, &url);
	let cookie = view.environment.map(|e| {
		format!(
			"document.cookie = 'side_project={}:{e}; path=/; max-age=31536000; samesite=lax'",
			project.id.0
		)
	});
	let list = view
		.environment_name
		.as_ref()
		.map_or_else(|| project.name.clone(), Clone::clone);
	html! {
		nav class="ui-side-project" aria-label={ "Project " (project.name) } data-init=[cookie] {
			div class="ui-side-project-row" data-side-target="loose" {
				a href=(url) class="ui-nav-link ui-side-project-name" aria-current=[on_project.then_some("page")] {
					span class="ui-nav-label" { (project.name) }
				}
				button type="button" class="ui-side-more" aria-label="New folder" title="New folder"
					command="toggle-popover" commandfor="side-folder-new" { (icon("folder-plus")) }
			}
			(name_form(ctx, view, "side-folder-new", "New folder", "New folder", &format!("folder?project={}", project.id.0)))
			ul class="ui-nav-list" aria-label={ "Resources in " (list) } {
				@for f in &rows.folders {
					(folder(rows, project, f, &resources))
				}
				@for r in resources.iter().filter(|r| !foldered.contains(&view::reference(r))) {
					(rows.row("p", project, r))
				}
			}
		}
	}
}

/// What was opened lately in other projects, with a way to forget it.
fn recents(rows: &Rows<'_>) -> Markup {
	let ctx = rows.ctx;
	let view = rows.view;
	let index = view::index(ctx);
	let found: Vec<_> = ctx
		.side
		.recents
		.iter()
		.filter_map(|r| index.get(r))
		.filter(|(p, _)| Some(p.id.0) != view.project)
		.take(RECENTS)
		.collect();
	html! {
		@if !found.is_empty() {
			section aria-label="Recent" {
				div class="ui-recent-head" {
					h2 { "Recent" }
					button type="button" "data-on:click"=(post(ctx, view, "recents/clear")) aria-label="Clear recent" { "Clear" }
				}
				ul class="ui-nav-list" {
					@for (project, resource) in found {
						(rows.row("recent", project, resource))
					}
				}
			}
		}
	}
}

/// The project in hand and the recent resources.
pub fn project_section(ctx: &TeamCtx, view: &View) -> Markup {
	let rows = Rows::new(ctx, view);
	html! {
		div id="side-project" class="ui-side-projectbox" {
			@if let Some(project) = view.current_project(ctx) {
				(project_part(&rows, project))
			}
			(recents(&rows))
		}
	}
}
