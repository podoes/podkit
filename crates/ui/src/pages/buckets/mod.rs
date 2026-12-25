//! Storage buckets hosted by podkit: the create form, a bucket's page with its variables, keys,
//! public access, objects and backup target, and the rows of the environment page. A key is in
//! a page only after **Reveal**.

use crate::pages::project_url;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Multipart, Path, Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use datastar::axum::ReadSignals;
use maud::{Markup, html};
use proto::bucket::MAX_OBJECT_BYTES;
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;

use super::in_env::InEnv;
use crate::components::{
	BannerKind, INPUT, LABEL, SELECT, Size, Variant, button_class, card, card_content,
	card_section, copy_field, icon, notice, progress, radio_card, radio_cards, table,
};
use crate::extract::TeamCtx;
use crate::layout::{app_page, form_error};
use crate::pages::apps::app_url;
use crate::pages::databases::resource_head;
use crate::pages::projects::cards::{relative_text, status_badge};
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::buckets::console::{self, Page};
use podkit_core::buckets::service::{self as buckets, Detail, Exposure, NewBucket, Power, Removal};
use podkit_core::buckets::{Bucket, BucketStatus, FIELDS, Public, is_secret};
use podkit_core::error::ServerError;
use podkit_core::ids::{
	ApplicationId, BucketId, ProjectId, ServerId, TeamId, VolumeId, VolumeSourceId,
};
use podkit_core::projects::overview::{ResourceKind, ResourceStatus};
use podkit_core::projects::{self, Project};
use podkit_core::servers::{self, Server, ServerStatus};
use podkit_core::state::AppState;
use podkit_core::volume_sources::Offer;
use podkit_core::volumes::VolumeKind;
use podkit_core::volumes::service as volumes;

#[cfg(test)]
mod tests;

pub fn router() -> Router<AppState> {
	const ONE: &str = "/teams/{team_id}/projects/{project_id}/buckets/{bucket_id}";
	let at = |rest: &str| format!("{ONE}{rest}");
	Router::new()
		.route(
			"/teams/{team_id}/projects/{project_id}/{env_slug}/buckets/new",
			get(new_page).post(create),
		)
		.route(ONE, get(page))
		.route(&at("/status"), get(status))
		.route(&at("/reveal"), post(reveal))
		.route(&at("/hide"), get(hide))
		.route(&at("/rotate"), post(rotate))
		.route(&at("/restart"), post(restart))
		.route(&at("/stop"), post(stop))
		.route(&at("/public"), post(expose))
		.route(&at("/backup-target"), post(backup_target))
		.route(&at("/delete"), post(remove))
		.route(&at("/objects"), get(objects))
		.route(&at("/objects/download"), get(download))
		.route(&at("/objects/delete"), post(delete_object))
		.route(
			&at("/objects/upload"),
			post(upload).layer(DefaultBodyLimit::max(MAX_OBJECT_BYTES + 64 * 1024)),
		)
}

type EnvPath = Path<(TeamId, ProjectId, String)>;
type OnePath = Path<(TeamId, ProjectId, BucketId)>;

pub(crate) fn url(team: TeamId, project: ProjectId, id: BucketId) -> String {
	format!("{}/buckets/{id}", project_url(team, project))
}

/// The environment's buckets as rows of its Data panel.
pub(crate) fn rows(team: TeamId, project: ProjectId, shown: &[&Bucket]) -> Markup {
	html! {
		@for b in shown {
			li class="ui-res ui-res-row" data-kind="bucket" data-resource=(b.id) {
				div class="ui-res-logo" { span class="ui-res-tile" aria-hidden="true" { (icon("archive")) } }
				div class="ui-res-main" {
					h3 class="ui-res-name" { a href=(url(team, project, b.id)) class="ui-res-link" { (b.name) } }
					span class="ui-res-kind" { span class="ui-visually-hidden" { "Storage bucket" } }
				}
				p class="ui-res-sub" { span { "Storage bucket \u{b7} " (b.space()) } }
				(status_badge(ResourceStatus::Bucket(b.status), false))
			}
		}
	}
}

/// Where the bucket's data goes: a new volume, or one that nothing mounts.
fn data_fields(offers: &[Offer], servers: &[Server], free: &[volumes::Summary]) -> Markup {
	html! {
		(radio_cards("Data lives on", &html! {
			(radio_card("data", "new", "A new volume", Some("Created with the bucket."), true, Some("bk_data")))
			(radio_card("data", "existing", "An existing volume", Some("One that nothing else mounts."), false, Some("bk_data")))
		}))
		div class="flex flex-col gap-4" data-show="$bk_data === 'new'" {
			label class=(LABEL) {
				"Volume source"
				select class=(SELECT) "data-bind"="bk_source" {
					button type="button" { selectedcontent {} }
					option value="" { "Podman volumes on the server" }
					@for o in offers {
						@if !o.read_only { option value=(o.id.to_string()) { (o.name) " on " (o.server) } }
					}
				}
				span class="cn-help" { "Optional. Sources an admin registered." }
			}
			label class=(LABEL) data-show="$bk_source === ''" {
				"Server"
				select class=(SELECT) "data-bind"="bk_server" {
					button type="button" { selectedcontent {} }
					@for server in servers { option value=(server.id.0.to_string()) { (server.name) } }
				}
			}
			label class=(LABEL) data-show="$bk_source !== ''" style="display: none" {
				"Folder in the source"
				input class={ (INPUT) " font-mono" } type="text" autocomplete="off" spellcheck="false" "data-bind"="bk_subpath";
			}
		}
		label class=(LABEL) data-show="$bk_data === 'existing'" style="display: none" {
			"Volume"
			select class=(SELECT) "data-bind"="bk_volume" {
				button type="button" { selectedcontent {} }
				option value="" { "Choose a volume" }
				@for v in free { option value=(v.volume.id.to_string()) { (v.volume.label) } }
			}
		}
	}
}

async fn new_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, slug)): EnvPath,
) -> Result<Markup, Response> {
	let allowed = (Action::Create, Resource::Bucket);
	let at = InEnv::load(&s, &ctx, project, &slug, allowed).await?;
	let fail = |e: ServerError| error::page(&ctx, &e);
	let (team, user) = (ctx.team.id, ctx.user.id);
	let servers: Vec<_> = servers::list_placeable(&s.db, team)
		.await
		.map_err(|e| fail(e.into()))?
		.into_iter()
		.filter(|x| x.status == ServerStatus::Active)
		.collect();
	let offers = podkit_core::volume_sources::offers(&s.db, team)
		.await
		.map_err(|e| fail(e.into()))?;
	let taken: Vec<VolumeId> =
		buckets::list_in_project(&s, user, team, at.project.id, Some(at.env.id))
			.await
			.map_err(fail)?
			.iter()
			.map(|b| b.volume_id)
			.collect();
	// Only who may read volumes is offered one.
	let free: Vec<_> = volumes::list_in_project(&s.db, user, team, at.project.id, Some(at.env.id))
		.await
		.unwrap_or_default()
		.into_iter()
		.filter(|v| {
			v.volume.kind == VolumeKind::Data
				&& v.mounted_by.is_empty()
				&& !taken.contains(&v.volume.id)
		})
		.collect();
	let base = at.url(team);
	let post = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{base}/buckets/new"))
	);
	let signals = json!({
		"_error": "", "bk_name": "", "bk_size": "10", "bk_unit": "GB", "bk_data": "new",
		"bk_server": servers.first().map(|x| x.id.0.to_string()).unwrap_or_default(),
		"bk_source": "", "bk_subpath": "", "bk_volume": "",
	});
	let body = html! {
		div class="ui-later-sheet" data-signals=(signals.to_string()) {
			(card(&html! {
				(card_section("New storage bucket", Some("S3-compatible storage in a container of its own, with its data on a volume."), None))
				(card_content(&html! {
					form class="flex flex-col gap-4" method="post" "data-on:submit"=(post) {
						label class=(LABEL) {
							"Name"
							input class=(INPUT) type="text" required minlength="3" maxlength="63" pattern="[a-z0-9][a-z0-9\\-]*[a-z0-9]" placeholder="media" autocomplete="off" spellcheck="false" autocapitalize="off" "data-bind"="bk_name";
							span class="cn-help" { "Lowercase letters, digits and hyphens. Also the bucket name applications see in " code { "S3_BUCKET" } "." }
						}
						fieldset class="ui-later-size" {
							legend { "Size limit" }
							input class=(INPUT) type="number" required min="1" aria-label="Size limit" "data-bind"="bk_size";
							select class=(SELECT) aria-label="Unit" "data-bind"="bk_unit" {
								button type="button" { selectedcontent {} }
								option value="MB" { "MB" }
								option value="GB" { "GB" }
								option value="TB" { "TB" }
							}
							span class="cn-help" { "The engine refuses uploads beyond it. It counts in full against the team's disk quota." }
						}
						(data_fields(&offers, &servers, &free))
						(notice(
							BannerKind::Info,
							&html! { "Private by default: reachable only on the network of " (at.env.name) ". Public access is turned on later, from the bucket's page." },
							None,
						))
						(form_error())
						div class="flex justify-end gap-2" {
							a class=(button_class(Variant::Outline, Size::Md)) href=(base) { "Cancel" }
							button type="submit" class=(button_class(Variant::Default, Size::Md))
								"data-indicator:_busy" "data-attr:disabled"="$_busy" { "Create bucket" }
						}
					}
				}))
			}))
		}
	};
	Ok(at.page(&ctx, "New storage bucket", "New bucket", &body))
}

fn text(sent: &Value, key: &str) -> String {
	match &sent[key] {
		Value::String(s) => s.trim().to_owned(),
		// A number input's signal is a number once edited.
		Value::Number(n) => n.to_string(),
		_ => String::new(),
	}
}

fn limit_mb(sent: &Value) -> Result<i32, ServerError> {
	let per = match text(sent, "bk_unit").as_str() {
		"MB" => 1,
		"GB" => 1024,
		_ => 1024 * 1024,
	};
	text(sent, "bk_size")
		.parse::<i32>()
		.ok()
		.and_then(|n| n.checked_mul(per))
		.ok_or_else(|| {
			ServerError::Validation("Give a whole number for the size limit.".to_owned())
		})
}

async fn create(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, slug)): EnvPath,
	ReadSignals(sent): ReadSignals<Value>,
) -> Response {
	let allowed = (Action::Create, Resource::Bucket);
	let at = match InEnv::load(&s, &ctx, project, &slug, allowed).await {
		Ok(at) => at,
		Err(refused) => return refused,
	};
	let result = async {
		let existing = text(&sent, "bk_data") == "existing";
		let source = (!existing)
			.then(|| text(&sent, "bk_source").parse().ok().map(VolumeSourceId))
			.flatten();
		let volume = existing
			.then(|| {
				text(&sent, "bk_volume")
					.parse()
					.map(VolumeId)
					.map_err(|_| ServerError::Validation("Choose a volume.".to_owned()))
			})
			.transpose()?;
		let new = NewBucket {
			environment_id: Some(at.env.id),
			name: text(&sent, "bk_name"),
			size_limit_mb: limit_mb(&sent)?,
			server_id: (!existing && source.is_none())
				.then(|| text(&sent, "bk_server").parse().ok().map(ServerId))
				.flatten(),
			volume_id: volume,
			subpath: source.is_some().then(|| text(&sent, "bk_subpath")),
			source_id: source,
		};
		buckets::create(&s, ctx.user.id, ctx.team.id, project, new).await
	}
	.await;
	match result {
		Ok(made) => sse::toast("Storage bucket created")
			.and(sse::redirect(&url(ctx.team.id, project, made.id)))
			.into_response(),
		Err(e) => error::action(&e),
	}
}

async fn load(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	id: BucketId,
) -> Result<(Project, Detail), Response> {
	let fail = |e: ServerError| error::page(ctx, &e);
	let project = projects::service::find(&s.db, ctx.user.id, ctx.team.id, project)
		.await
		.map_err(fail)?;
	let found = buckets::get(s, ctx.user.id, ctx.team.id, project.id, id)
		.await
		.map_err(fail)?;
	Ok((project, found))
}

fn action_button(label: &str, icon_name: &str, post: &str, confirm: Option<&str>) -> Markup {
	let send = format!("@post({})", js_string(post));
	let click = match confirm {
		Some(ask) => format!("if (confirm({})) {send}", js_string(ask)),
		None => send,
	};
	html! {
		button type="button" class=(button_class(Variant::Outline, Size::Md)) "data-on:click"=(click) {
			(icon(icon_name)) (label)
		}
	}
}

/// The head, the status message and the space used: what moves while a job runs.
fn status_region(ctx: &TeamCtx, project: ProjectId, detail: &Detail) -> Markup {
	let bucket = &detail.bucket;
	let base = url(ctx.team.id, project, bucket.id);
	let in_flight = matches!(
		bucket.status,
		BucketStatus::Pending | BucketStatus::Deleting
	) || (bucket.former_domain.is_some() && bucket.status != BucketStatus::Failed);
	let actions = html! {
		@if ctx.perms.can(Action::Update, Resource::Bucket) && bucket.status != BucketStatus::Deleting {
			(action_button("Restart", "refresh-cw", &format!("{base}/restart"), None))
			@if bucket.status != BucketStatus::Stopped {
				(action_button("Stop", "square", &format!("{base}/stop"), Some("Stop the bucket? Applications cannot reach it until it is restarted.")))
			}
		}
		@if ctx.perms.can(Action::Create, Resource::Backup) && ctx.perms.can(Action::Update, Resource::Bucket) {
			a class=(button_class(Variant::Outline, Size::Md)) href="#bk-backup" { (icon("download")) "Use as backup target" }
		}
	};
	let limit = i64::from(bucket.size_limit_mb) * 1024 * 1024;
	let percent = bucket.used_bytes.map_or(0, |used| {
		u64::try_from(used.saturating_mul(100) / limit.max(1)).unwrap_or(0)
	});
	html! {
		div id="bk-status" class="flex flex-col gap-6" {
			(resource_head(
				&html! { span class="ui-res-tile" aria-hidden="true" { (icon("archive")) } },
				&html! { "Storage bucket" },
				&bucket.name,
				&status_badge(ResourceStatus::Bucket(bucket.status), false),
				&html! {
					span {
						@if let Some(former) = &bucket.former_domain { "Still public at " (former) ": the change is not applied yet" }
						@else if bucket.public == Public::Off { "Private, environment network only" }
						@else { "Public at " (bucket.domain.as_deref().unwrap_or_default()) }
					}
					span {
						"data on volume "
						a class="ui-link" href={ (project_url(ctx.team.id, project)) "/volumes/" (bucket.volume_id) } { (detail.volume) }
					}
					span { "Garage on " (detail.server) }
				},
				None,
				&actions,
			))
			@if let Some(message) = &bucket.status_message {
				(notice(BannerKind::Error, &html! { (message) }, None))
			}
			@if !detail.needs_redeploy.is_empty() {
				(notice(BannerKind::Warning, &html! { "Redeploy " (detail.needs_redeploy.join(", ")) ": the running deployment does not have the current values." }, None))
			}
			(card(&html! {
				(card_section("Space", Some("The limit is enforced by the engine and counts in full against the team's disk quota."), None))
				(card_content(&html! {
					@if bucket.used_bytes.is_some() {
						(progress("Space used", percent, &format!("{} used", bucket.space())))
					} @else {
						p class="cn-help" { "Limit " (bucket.space()) ". The use shows once the bucket has been asked." }
					}
				}))
			}))
			(crate::status::poll(&format!("{base}/status"), in_flight))
		}
	}
}

async fn status(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, id)): OnePath,
) -> Response {
	match buckets::get(&s, ctx.user.id, ctx.team.id, project, id).await {
		Ok(detail) => sse::patch(&status_region(&ctx, project, &detail)).into_response(),
		// A deleted bucket: its page has nothing left to show.
		Err(ServerError::NotFound) => {
			sse::redirect(&project_url(ctx.team.id, project)).into_response()
		}
		Err(e) => error::action(&e),
	}
}

/// `#bk-vars`: the variables, with the keys only when `revealed` holds them.
fn variables_table(
	ctx: &TeamCtx,
	base: &str,
	bucket: &Bucket,
	revealed: Option<&[(&str, String)]>,
) -> Markup {
	let can = ctx.perms.can(Action::Update, Resource::Bucket);
	let shown = |field: &str| -> Option<String> {
		if let Some(all) = revealed {
			return all
				.iter()
				.find(|(f, _)| *f == field)
				.map(|(_, v)| v.clone());
		}
		match field {
			"S3_ENDPOINT" => Some(bucket.endpoint()),
			"S3_BUCKET" => Some(bucket.name.clone()),
			"S3_REGION" => Some(podkit_core::buckets::REGION.to_owned()),
			"S3_FORCE_PATH_STYLE" => Some("true".to_owned()),
			_ => None,
		}
	};
	html! {
		div id="bk-vars" class="flex flex-col gap-3" {
			@for field in FIELDS {
				@if let Some(value) = shown(field) {
					(copy_field(&format!("bk-{field}"), field, &value))
				} @else {
					div class="cn-field" {
						span class=(LABEL) { (field) }
						span class="ui-mono" { "••••••••••••••••" span class="ui-visually-hidden" { " hidden" } }
					}
				}
			}
			p class="cn-help" {
				"Applications of the environment read these with " code { "${{bucket." (bucket.name) ".<NAME>}}" }
				", over a Variable link on the canvas. " (FIELDS.iter().filter(|f| is_secret(f)).count()) " of them are secret."
			}
			@if can {
				div {
					@if revealed.is_some() {
						button type="button" class=(button_class(Variant::Outline, Size::Md)) "data-on:click"=(format!("@get({})", js_string(&format!("{base}/hide")))) { (icon("eye-off")) "Hide keys" }
					} @else {
						button type="button" class=(button_class(Variant::Outline, Size::Md)) "data-on:click"=(format!("@post({})", js_string(&format!("{base}/reveal")))) { (icon("eye")) "Reveal keys" }
					}
				}
			}
		}
	}
}

async fn reveal(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, id)): OnePath,
) -> Response {
	let (user, team) = (ctx.user.id, ctx.team.id);
	let result = async {
		let values = buckets::reveal(&s, user, team, project, id).await?;
		let detail = buckets::get(&s, user, team, project, id).await?;
		Ok::<_, ServerError>(variables_table(
			&ctx,
			&url(team, project, id),
			&detail.bucket,
			Some(&values),
		))
	}
	.await;
	match result {
		// A response that holds a key may not be stored.
		Ok(shown) => ([(header::CACHE_CONTROL, "no-store")], sse::patch(&shown)).into_response(),
		Err(e) => error::action(&e),
	}
}

async fn hide(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, id)): OnePath,
) -> Response {
	match buckets::get(&s, ctx.user.id, ctx.team.id, project, id).await {
		Ok(detail) => sse::patch(&variables_table(
			&ctx,
			&url(ctx.team.id, project, id),
			&detail.bucket,
			None,
		))
		.into_response(),
		Err(e) => error::action(&e),
	}
}

fn keys_card(ctx: &TeamCtx, base: &str, project: ProjectId, detail: &Detail) -> Markup {
	let users = html! {
		@if detail.used_by.is_empty() { "Nothing yet" }
		@for (i, c) in detail.used_by.iter().enumerate() {
			@if i > 0 { ", " }
			@if c.kind == ResourceKind::Stack {
				a class="ui-link" href={ (project_url(ctx.team.id, project)) "/stacks/" (c.id) "/env" } { (c.name) }
			} @else {
				a class="ui-link" href={ (app_url(ctx.team.id, project, ApplicationId(c.id))) "/env" } { (c.name) }
			}
		}
	};
	let rows = vec![vec![
		html! { "current" },
		html! { (relative_text(detail.bucket.keys_at, OffsetDateTime::now_utc())) },
		users,
	]];
	card(&html! {
		(card_section("Keys", Some("One pair per bucket, generated by podkit."), None))
		(card_content(&html! {
			div class="flex flex-col gap-4" {
				(table("bucket-keys", "Keys of this bucket", &["Key pair", "Created", "Used by"], &rows))
				p class="cn-help" { "Rotating makes a new pair. The old pair stops working at once; applications that refer to the keys get the new ones when you redeploy them." }
				@if ctx.perms.can(Action::Update, Resource::Bucket) {
					div { (action_button("Rotate keys", "refresh-cw", &format!("{base}/rotate"), Some("Rotate the keys? The old pair stops working at once, and applications fail until they are redeployed."))) }
				}
			}
		}))
	})
}

fn public_card(ctx: &TeamCtx, base: &str, bucket: &Bucket) -> Markup {
	let can = ctx.perms.can(Action::Update, Resource::Bucket)
		&& ctx.perms.can(Action::Create, Resource::Domain);
	let save = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{base}/public"))
	);
	card(&html! {
		(card_section("Public access", None, None))
		(card_content(&html! {
			div class="flex flex-col gap-4" {
				(notice(
					BannerKind::Warning,
					&html! { b class="ui-banner-title" { "Before you turn this on" } "Public access puts the bucket on the internet through a domain. With the whole API, anyone with the keys can write from anywhere. With anonymous read, anyone can download everything under the prefix without keys." },
					None,
				))
				@if can {
					form class="flex flex-col gap-4" method="post" "data-on:submit"=(save) {
						(radio_cards("What is public", &html! {
							(radio_card("public", "off", "Nothing", Some("Only the environment's applications reach it."), bucket.public == Public::Off, Some("bk_public")))
							(radio_card("public", "read", "Anonymous read on a prefix", Some("Everything else stays private."), bucket.public == Public::Read, Some("bk_public")))
							(radio_card("public", "api", "The whole S3 API", Some("Clients outside podkit use the keys."), bucket.public == Public::Api, Some("bk_public")))
						}))
						div class="ui-later-row" data-show="$bk_public !== 'off'" {
							label class=(LABEL) data-show="$bk_public === 'read'" {
								"Prefix"
								input class={ (INPUT) " font-mono" } type="text" maxlength="128" placeholder="public/" autocomplete="off" spellcheck="false" "data-bind"="bk_prefix";
							}
							label class=(LABEL) {
								"Domain"
								input class=(INPUT) type="text" maxlength="253" placeholder="files.example.com" autocomplete="off" spellcheck="false" "data-bind"="bk_domain";
							}
						}
						div class="flex justify-end" { button type="submit" class=(button_class(Variant::Outline, Size::Md)) { "Save" } }
					}
				} @else {
					p class="cn-help" {
						@match bucket.public {
							Public::Off => "Off.",
							Public::Api => "The whole S3 API is public.",
							Public::Read => "Anonymous read on a prefix.",
						}
					}
				}
			}
		}))
	})
}

fn objects_card(ctx: &TeamCtx, base: &str, bucket: &Bucket) -> Markup {
	let running = bucket.status == BucketStatus::Running;
	let list = format!(
		"evt.preventDefault(); @get({})",
		js_string(&format!("{base}/objects"))
	);
	card(&html! {
		(card_section("Objects", Some("Small files only, up to 25 MB. Large transfers need an S3 client."), None))
		(card_content(&html! {
			@if running {
				div class="flex flex-col gap-4" {
					@if ctx.perms.can(Action::Update, Resource::Bucket) {
						form class="ui-later-inline ui-later-inline-wrap" method="post" action={ (base) "/objects/upload" } enctype="multipart/form-data" {
							label class=(LABEL) {
								"Into folder"
								input class={ (INPUT) " font-mono" } type="text" name="folder" placeholder="public" autocomplete="off" spellcheck="false";
							}
							label class=(LABEL) { "File" input class=(INPUT) type="file" name="file" required; }
							button type="submit" class=(button_class(Variant::Outline, Size::Md)) { (icon("upload")) "Upload" }
						}
					}
					form class="ui-later-inline" method="post" "data-on:submit"=(list) {
						input class={ (INPUT) " font-mono" } type="text" aria-label="Keys that start with" placeholder="Keys that start with" autocomplete="off" spellcheck="false" "data-bind"="bk_list";
						button type="submit" class=(button_class(Variant::Outline, Size::Md)) { "List" }
					}
					(form_error())
					div id="bk-objects" "data-init"=(format!("@get({})", js_string(&format!("{base}/objects")))) {
						p class="cn-help" { "Asking the bucket…" }
					}
				}
			} @else {
				p class="ui-lede" { "Objects are listed while the bucket runs." }
			}
		}))
	})
}

fn size_text(bytes: u64) -> String {
	#[allow(clippy::cast_precision_loss, reason = "shown with one decimal")]
	let b = bytes as f64;
	if bytes < 1024 {
		format!("{bytes} B")
	} else if bytes < 1 << 20 {
		format!("{:.0} KB", b / 1024.0)
	} else if bytes < 1 << 30 {
		format!("{:.1} MB", b / 1_048_576.0)
	} else {
		format!("{:.1} GB", b / 1_073_741_824.0)
	}
}

fn with_key(path: &str, key: &str) -> String {
	let query: String = url::form_urlencoded::byte_serialize(key.as_bytes()).collect();
	format!("{path}?key={query}")
}

fn objects_list(ctx: &TeamCtx, base: &str, page: &Page) -> Markup {
	let can = ctx.perms.can(Action::Update, Resource::Bucket);
	let now = OffsetDateTime::now_utc();
	let rows: Vec<Vec<Markup>> = page
		.objects
		.iter()
		.map(|o| {
			let modified = OffsetDateTime::parse(&o.modified, &time::format_description::well_known::Rfc3339)
				.map_or_else(|_| o.modified.clone(), |at| relative_text(at, now));
			let delete = format!(
				"if (confirm({})) @post({})",
				js_string(&format!("Delete {}?", o.key)),
				js_string(&with_key(&format!("{base}/objects/delete"), &o.key))
			);
			vec![
				html! { span class="ui-mono break-all" { (o.key) } },
				html! { (size_text(o.size)) },
				html! { (modified) },
				html! {
					div class="flex gap-1 justify-end" {
						@if usize::try_from(o.size).is_ok_and(|n| n <= MAX_OBJECT_BYTES) {
							a class=(button_class(Variant::Ghost, Size::Sm)) href=(with_key(&format!("{base}/objects/download"), &o.key)) download {
								"Download" span class="sr-only" { " " (o.key) }
							}
						} @else {
							span class="cn-help" { "Too large here, use an S3 client" }
						}
						@if can {
							button type="button" class=(button_class(Variant::Ghost, Size::Sm)) "data-on:click"=(delete) {
								"Delete" span class="sr-only" { " " (o.key) }
							}
						}
					}
				},
			]
		})
		.collect();
	html! {
		div id="bk-objects" class="flex flex-col gap-2" {
			@if rows.is_empty() {
				p class="ui-lede" { "No objects." }
			} @else {
				(table("bucket-objects", "Objects of this bucket", &["Key", "Size", "Modified", ""], &rows))
			}
			@if let Some(next) = &page.next {
				@let query: String = url::form_urlencoded::byte_serialize(next.as_bytes()).collect();
				div { button type="button" class=(button_class(Variant::Outline, Size::Sm)) "data-on:click"=(format!("@get({})", js_string(&format!("{base}/objects?after={query}")))) { "Next page" } }
			}
		}
	}
}

#[derive(Deserialize)]
struct After {
	after: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ListSignals {
	bk_list: String,
}

async fn objects(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, id)): OnePath,
	Query(at): Query<After>,
	ReadSignals(sent): ReadSignals<Option<ListSignals>>,
) -> Response {
	let prefix = sent.unwrap_or_default().bk_list;
	match console::list(
		&s,
		ctx.user.id,
		ctx.team.id,
		project,
		id,
		&prefix,
		at.after.as_deref(),
	)
	.await
	{
		Ok(page) => sse::patch(&objects_list(&ctx, &url(ctx.team.id, project, id), &page))
			.and(sse::signals(&json!({ "_error": "" })))
			.into_response(),
		Err(e) => sse::patch(&html! {
			div id="bk-objects" { p class="cn-error" role="alert" { (error::message(&e)) } }
		})
		.into_response(),
	}
}

#[derive(Deserialize)]
struct Key {
	key: String,
}

async fn download(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, id)): OnePath,
	Query(at): Query<Key>,
) -> Result<Response, Response> {
	let content: Bytes = console::download(&s, ctx.user.id, ctx.team.id, project, id, &at.key)
		.await
		.map_err(|e| error::page(&ctx, &e))?;
	Ok(podkit_core::sandboxes::routes::download(&at.key, content))
}

async fn delete_object(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, id)): OnePath,
	Query(at): Query<Key>,
) -> Response {
	match console::delete(&s, ctx.user.id, ctx.team.id, project, id, &at.key).await {
		Ok(()) => sse::toast("Object deleted")
			.and(sse::redirect(&url(ctx.team.id, project, id)))
			.into_response(),
		Err(e) => error::action(&e),
	}
}

async fn upload(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, id)): OnePath,
	mut form: Multipart,
) -> Result<Redirect, Response> {
	let fail = |e: ServerError| error::page(&ctx, &e);
	let bad =
		|| ServerError::Validation("The upload could not be read, or is over 25 MB.".to_owned());
	let mut folder = String::new();
	let mut sent: Option<(String, Bytes)> = None;
	while let Some(part) = form.next_field().await.map_err(|_| fail(bad()))? {
		match part.name() {
			Some("folder") => folder = part.text().await.map_err(|_| fail(bad()))?,
			Some("file") => {
				let name = part
					.file_name()
					.and_then(|n| n.rsplit(['/', '\\']).next())
					.filter(|n| !n.is_empty())
					.ok_or_else(|| fail(bad()))?
					.to_owned();
				sent = Some((name, part.bytes().await.map_err(|_| fail(bad()))?));
			}
			_ => {}
		}
	}
	let (name, content) = sent.ok_or_else(|| fail(bad()))?;
	let folder = folder.trim().trim_matches('/');
	let key = if folder.is_empty() {
		name
	} else {
		format!("{folder}/{name}")
	};
	console::upload(&s, ctx.user.id, ctx.team.id, project, id, &key, &content)
		.await
		.map_err(fail)?;
	Ok(Redirect::to(&url(ctx.team.id, project, id)))
}

fn backup_card(ctx: &TeamCtx, base: &str, detail: &Detail) -> Markup {
	let bucket = &detail.bucket;
	let can = ctx.perms.can(Action::Create, Resource::Backup)
		&& ctx.perms.can(Action::Update, Resource::Bucket);
	let create = format!(
		"evt.preventDefault(); @post({})",
		js_string(&format!("{base}/backup-target"))
	);
	card(&html! {
		(card_section("Use as backup target", Some("An S3 destination pointing at the bucket, with a key of its own, ready for backup schedules."), None))
		(card_content(&html! {
			div class="flex flex-col gap-4" id="bk-backup" {
				@for target in &detail.backup_targets {
					p {
						a class="ui-link" href={ "/teams/" (ctx.team.id) "/backup-targets" } { (target.name) }
						" writes here."
					}
					@if !target.on_same_server.is_empty() {
						(notice(BannerKind::Error, &html! { b class="ui-banner-title" { "Same server" } (target.on_same_server.join(", ")) " back up to this bucket from " (detail.server) ", the machine it is on. If that disk dies you lose both. This is not a backup." }, None))
					}
				}
				(notice(
					BannerKind::Warning,
					&html! { "This bucket is on " b { (detail.server) } ". A copy of anything on " (detail.server) " kept here is lost with its disk: it is not a backup." },
					None,
				))
				@if can && bucket.public == Public::Api {
					form class="ui-later-inline ui-later-inline-wrap" method="post" "data-on:submit"=(create) {
						label class=(LABEL) {
							"Target name"
							input class=(INPUT) type="text" required maxlength="60" autocomplete="off" "data-bind"="bk_target";
						}
						button type="submit" class=(button_class(Variant::Outline, Size::Md))
							"data-indicator:_busy" "data-attr:disabled"="$_busy" { "Create target" }
					}
				} @else if can {
					p class="cn-help" { "podkit reaches storage at an address outside this machine. Turn on public access to the whole S3 API first." }
				}
			}
		}))
	})
}

fn danger_card(base: &str, detail: &Detail) -> Markup {
	let name = &detail.bucket.name;
	let kept = !detail.used_by.is_empty() || !detail.backup_targets.is_empty();
	let delete = format!(
		"evt.preventDefault(); if (confirm($bk_confirm === '' ? {} : {})) @post({})",
		js_string(&format!(
			"Delete the bucket {name}? Its data stays on the volume {}.",
			detail.volume
		)),
		js_string(&format!("Delete the bucket {name} AND all its data?")),
		js_string(&format!("{base}/delete"))
	);
	html! {
		div class="ui-danger-zone" {
			(card(&html! {
				(card_section("Danger zone", None, None))
				(card_content(&html! {
					form class="flex flex-col gap-4" method="post" "data-on:submit"=(delete) {
						p class="max-w-prose text-sm text-muted-foreground" {
							"Deleting removes the bucket, its container and its keys. The data volume "
							b { (detail.volume) } " is kept as a standalone volume."
							@if kept { " It cannot be deleted while something refers to it." }
						}
						label class=(LABEL) {
							"Also delete the data: type " (name)
							input class=(INPUT) type="text" autocomplete="off" spellcheck="false" "data-bind"="bk_confirm";
						}
						div {
							button type="submit" class=(button_class(Variant::Destructive, Size::Md)) disabled[kept] {
								(icon("trash-2")) "Delete bucket"
							}
						}
					}
				}))
			}))
		}
	}
}

async fn page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, id)): OnePath,
) -> Result<Markup, Response> {
	let (project, detail) = load(&s, &ctx, project, id).await?;
	let bucket = &detail.bucket;
	let base = url(ctx.team.id, project.id, bucket.id);
	let public = match bucket.public {
		Public::Off => "off",
		Public::Api => "api",
		Public::Read => "read",
	};
	let signals = json!({
		"_error": "", "bk_public": public, "bk_domain": bucket.domain.clone().unwrap_or_default(),
		"bk_prefix": bucket.public_prefix, "bk_target": "", "bk_confirm": "", "bk_list": "",
	});
	let body = html! {
		div class="ui-wide flex flex-col gap-6" data-signals=(signals.to_string()) {
			(status_region(&ctx, project.id, &detail))
			(card(&html! {
				(card_section("Connection variables", Some("Keys are shown only after Reveal."), None))
				(card_content(&variables_table(&ctx, &base, bucket, None)))
			}))
			div class="ui-grid-2" {
				(keys_card(&ctx, &base, project.id, &detail))
				(public_card(&ctx, &base, bucket))
			}
			(objects_card(&ctx, &base, bucket))
			(backup_card(&ctx, &base, &detail))
			@if ctx.perms.can(Action::Delete, Resource::Bucket) && bucket.status != BucketStatus::Deleting {
				(danger_card(&base, &detail))
			}
		}
	};
	Ok(app_page(
		&ctx,
		&bucket.name,
		&[
			("Projects", Some(format!("/teams/{}/projects", ctx.team.id))),
			(
				project.name.as_str(),
				Some(project_url(ctx.team.id, project.id)),
			),
			(bucket.name.as_str(), None),
		],
		&body,
	))
}

fn done(
	ctx: &TeamCtx,
	project: ProjectId,
	id: BucketId,
	said: &str,
	result: Result<(), ServerError>,
) -> Response {
	match result {
		Ok(()) => sse::toast(said)
			.and(sse::redirect(&url(ctx.team.id, project, id)))
			.into_response(),
		Err(e) => error::action(&e),
	}
}

async fn rotate(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, id)): OnePath,
) -> Response {
	let result = buckets::rotate(&s, ctx.user.id, ctx.team.id, project, id).await;
	done(
		&ctx,
		project,
		id,
		"New keys made, telling the bucket",
		result,
	)
}

async fn restart(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, id)): OnePath,
) -> Response {
	let result = buckets::power(&s, ctx.user.id, ctx.team.id, project, id, Power::Restart).await;
	done(&ctx, project, id, "Restarting", result)
}

async fn stop(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, id)): OnePath,
) -> Response {
	let result = buckets::power(&s, ctx.user.id, ctx.team.id, project, id, Power::Stop).await;
	done(&ctx, project, id, "Stopping", result)
}

async fn expose(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, id)): OnePath,
	ReadSignals(sent): ReadSignals<Value>,
) -> Response {
	let exposure = Exposure {
		public: match text(&sent, "bk_public").as_str() {
			"api" => Public::Api,
			"read" => Public::Read,
			_ => Public::Off,
		},
		domain: text(&sent, "bk_domain"),
		prefix: text(&sent, "bk_prefix"),
	};
	let result = buckets::expose(&s, ctx.user.id, ctx.team.id, project, id, exposure).await;
	done(&ctx, project, id, "Public access saved", result)
}

async fn backup_target(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, id)): OnePath,
	ReadSignals(sent): ReadSignals<Value>,
) -> Response {
	let result = buckets::backup_target(
		&s,
		ctx.user.id,
		ctx.team.id,
		project,
		id,
		&text(&sent, "bk_target"),
	)
	.await
	.map(|_| ());
	done(&ctx, project, id, "Backup target created", result)
}

async fn remove(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, id)): OnePath,
	ReadSignals(sent): ReadSignals<Value>,
) -> Response {
	let typed = text(&sent, "bk_confirm");
	let removal = Removal {
		delete_data: (!typed.is_empty()).then_some(typed),
	};
	let said = if removal.delete_data.is_some() {
		"Deleting the bucket and its data"
	} else {
		"Deleting the bucket. Its data volume is kept"
	};
	match buckets::remove(&s, ctx.user.id, ctx.team.id, project, id, removal).await {
		Ok(()) => sse::toast(said)
			.and(sse::redirect(&project_url(ctx.team.id, project)))
			.into_response(),
		Err(e) => error::action(&e),
	}
}
