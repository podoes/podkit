//! `/api/v1/templates` and the deploy route.

use std::collections::BTreeMap;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use super::expr;
use super::registry::{Loaded, search};
use super::service::{self, DeployInput, Deployed};
use super::{Template, Variable};
use crate::auth::AuthUser;
use crate::error::{AppResult, ServerError};
use crate::ids::{EnvironmentId, ModelId, ProjectId, RegistryId, ServerId, TeamId};
use crate::openapi::api;
use crate::state::AppState;

/// The gallery: `GET /`, `GET /{id}`.
pub fn router() -> Router<AppState> {
	Router::new()
		.route("/", get(api!(list)))
		.route("/refresh", post(api!(refresh)))
		.route("/{template_id}", get(api!(detail)))
}

/// `POST /refresh`: fetch the catalog again. The catalog is the whole instance's, so only
/// its administrator may.
async fn refresh(
	State(s): State<AppState>,
	user: AuthUser,
) -> AppResult<Json<super::catalog::Refreshed>> {
	if !crate::quotas::service::is_instance_admin(&s.db, user.id).await? {
		return Err(ServerError::Forbidden);
	}
	Ok(Json(super::catalog::refresh(&s).await?))
}

/// `POST /{id}/deploy`, nested under a project.
pub fn deploy_router() -> Router<AppState> {
	Router::new()
		.route("/{template_id}/deploy", post(api!(deploy => .status(202))))
		.route("/import", post(api!(import => .status(202))))
		.route("/import/preview", post(api!(import_preview)))
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "TemplatesSummary"))]
struct Summary {
	id: String,
	name: String,
	description: String,
	category: String,
	tags: Vec<String>,
	version: String,
	logo_url: String,
	website: Option<String>,
	/// `application` or `stack`.
	kind: &'static str,
	services: usize,
	ram_mb: Option<u32>,
	gateway: bool,
	/// `ok`, `broken` or `unmaintained`, with the catalog's reason for the last two.
	status: super::Status,
	status_note: Option<String>,
	maintainers: Vec<String>,
}

fn kind(l: &Loaded) -> &'static str {
	if l.plain_app { "application" } else { "stack" }
}

fn summary(l: &Loaded) -> Summary {
	let t = &l.template;
	Summary {
		id: t.id.clone(),
		name: t.name.clone(),
		description: t.description.clone(),
		category: t.category.clone(),
		tags: t.tags.clone(),
		version: t.version.clone(),
		logo_url: crate::logos::template_url(l),
		website: t.website.clone(),
		kind: kind(l),
		services: l.services.len(),
		ram_mb: t.requires.ram_mb,
		gateway: t.gateway,
		status: t.status,
		status_note: t.status_note.clone(),
		maintainers: t.maintainers.clone(),
	}
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct ListQuery {
	q: Option<String>,
	category: Option<String>,
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "TemplatesListResponse"))]
struct ListResponse {
	templates: Vec<Summary>,
	categories: Vec<CategoryCount>,
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct CategoryCount {
	category: &'static str,
	count: usize,
}

/// Lists templates; `?q=` matches name, id, description and tags,
/// `?category=` narrows to one category. `categories` counts the matches of
/// `q` alone, so a gallery can show every category with its size.
async fn list(_user: AuthUser, Query(query): Query<ListQuery>) -> AppResult<Json<ListResponse>> {
	let q = query.q.as_deref().map(str::trim).filter(|q| !q.is_empty());
	let category = query.category.as_deref().filter(|c| !c.is_empty());
	if let Some(c) = category
		&& !super::CATEGORIES.contains(&c)
	{
		return Err(ServerError::Validation(format!("unknown category {c:?}")));
	}
	let categories = super::CATEGORIES
		.iter()
		.map(|c| CategoryCount {
			category: c,
			count: search(q, Some(c)).len(),
		})
		.filter(|c| c.count > 0)
		.collect();
	Ok(Json(ListResponse {
		templates: search(q, category).iter().map(|l| summary(l)).collect(),
		categories,
	}))
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct VariableInfo {
	pub name: String,
	/// `input` the user may answer, `domain` a hostname the user may replace,
	/// `generated` made at deploy time and never shown.
	pub kind: &'static str,
	pub label: Option<String>,
	pub description: Option<String>,
	/// Shown for inputs that are not secret.
	pub default: Option<String>,
	pub required: bool,
	pub secret: bool,
	/// Generated, and its value is shown once in the deploy response.
	pub revealed: bool,
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct ServiceInfo {
	name: String,
	image: String,
	domain_port: Option<u16>,
	volumes: bool,
	depends_on: Vec<String>,
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "TemplatesDetail"))]
struct Detail {
	#[serde(flatten)]
	summary: Summary,
	docs: Option<String>,
	source: Option<String>,
	upstream: Option<String>,
	variables: Vec<VariableInfo>,
	services: Vec<ServiceInfo>,
	/// What the translation ignores or approximates.
	warnings: Vec<String>,
}

/// The generated variables whose value is a secret: made by a secret helper, or from a
/// variable that is. Worked out once for the template, each variable scanned once: asking
/// per variable walked a chain of n variables n times over.
fn secret_variables(template: &Template) -> std::collections::HashSet<&str> {
	let mut secret = std::collections::HashSet::new();
	let mut used_by: std::collections::HashMap<&str, Vec<&str>> = std::collections::HashMap::new();
	let mut found = Vec::new();
	for (name, v) in &template.variables {
		let Variable::Expr(text) = v else { continue };
		for e in expr::scan(text).unwrap_or_default() {
			match e {
				expr::Expr::Helper(h) if h.is_secret() => found.push(name.as_str()),
				expr::Expr::Helper(_) => {}
				expr::Expr::Name(n) => {
					if let Some((of, Variable::Expr(_))) = template.variables.get_key_value(&n) {
						used_by.entry(of.as_str()).or_default().push(name);
					}
				}
			}
		}
	}
	while let Some(name) = found.pop() {
		if secret.insert(name) {
			found.extend(used_by.get(name).into_iter().flatten());
		}
	}
	secret
}

pub fn variables(t: &Template) -> Vec<VariableInfo> {
	let secret = secret_variables(t);
	t.variables
		.iter()
		.map(|(name, v)| match v {
			Variable::Input(input) => VariableInfo {
				name: name.clone(),
				kind: "input",
				label: input.label.clone(),
				description: input.description.clone(),
				default: input.default.clone().filter(|_| !input.secret),
				required: input.default.is_none(),
				secret: input.secret,
				revealed: false,
			},
			Variable::Expr(text) if text.trim() == "${domain}" => VariableInfo {
				name: name.clone(),
				kind: "domain",
				label: None,
				description: Some("Hostname; a free one is made when left empty".to_string()),
				default: None,
				required: false,
				secret: false,
				revealed: false,
			},
			Variable::Expr(_) => VariableInfo {
				name: name.clone(),
				kind: "generated",
				label: None,
				description: None,
				default: None,
				required: false,
				secret: secret.contains(name.as_str()),
				revealed: t.reveal.contains(name),
			},
		})
		.collect()
}

/// One template with the variables it takes and the services it runs. Never
/// a generated value: those only exist once a deploy makes them.
async fn detail(_user: AuthUser, Path(id): Path<String>) -> AppResult<Json<Detail>> {
	let l = super::find(&id).ok_or(ServerError::NotFound)?;
	Ok(Json(detail_of(&l)))
}

fn detail_of(l: &Loaded) -> Detail {
	let t = &l.template;
	Detail {
		summary: summary(l),
		docs: t.docs.clone(),
		source: t.source.clone(),
		upstream: t.upstream.clone(),
		variables: variables(t),
		services: l
			.services
			.iter()
			.map(|s| ServiceInfo {
				name: s.name.clone(),
				image: s.image.clone(),
				domain_port: s.domain_port,
				volumes: s.volumes,
				depends_on: s.depends_on.clone(),
			})
			.collect(),
		warnings: l.warnings.clone(),
	}
}

/// The two files of a template somebody hands in.
#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct ImportFiles {
	/// `template.toml`.
	template: String,
	/// `docker-compose.yml`.
	compose: String,
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct ImportPreview {
	/// Always `false`: an imported template is not the catalog's.
	official: bool,
	/// What the result will carry in place of `template:<id>@<version>`. Not `source`:
	/// that is the template's repository.
	origin: String,
	#[serde(flatten)]
	detail: Detail,
	/// The compose file as it will be run, to be read before it is.
	compose: String,
}

/// What an imported template is and would run, deploying nothing. For the page or the
/// command that shows it to the person before they confirm.
async fn import_preview(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project)): Path<(TeamId, ProjectId)>,
	Json(files): Json<ImportFiles>,
) -> AppResult<Json<ImportPreview>> {
	crate::scope::project(&s.db, team, project).await?;
	// Reading somebody's files is work done for them: only for who may deploy the result.
	crate::auth::permission::authorize(
		&s.db,
		user.id,
		team,
		crate::auth::permission::Action::Create,
		crate::auth::permission::Resource::Stack,
	)
	.await?;
	let loaded = service::imported(&files.template, &files.compose)?;
	Ok(Json(ImportPreview {
		official: false,
		origin: service::import_source(&loaded, &files.template),
		detail: detail_of(&loaded),
		compose: files.compose,
	}))
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "TemplatesImportRequest"))]
struct ImportRequest {
	#[serde(flatten)]
	files: ImportFiles,
	#[serde(flatten)]
	deploy: DeployRequest,
}

/// Deploys a template handed in as files; 202 with what was created. The result is marked
/// `import:` and never taken for a catalog template.
async fn import(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project)): Path<(TeamId, ProjectId)>,
	Json(body): Json<ImportRequest>,
) -> AppResult<(StatusCode, Json<Deployed>)> {
	if body.deploy.model_id.is_some() {
		return Err(ServerError::Validation(
			"an imported template cannot be linked to a model".to_string(),
		));
	}
	// It starts containers, as `…/{id}/deploy` does: a token needs the same scope.
	if let Some(grant) = &user.grant
		&& !grant.allows(crate::auth::tokens::Scope::Deploy)
	{
		return Err(ServerError::MissingScope("deploy"));
	}
	let deployed = service::deploy_import(
		&s,
		user.id,
		team,
		project,
		body.deploy.environment_id,
		body.deploy.server_id,
		&body.files.template,
		&body.files.compose,
		DeployInput {
			name: body.deploy.name,
			inputs: body.deploy.inputs,
			model: None,
			registry: body.deploy.registry_id,
		},
	)
	.await?;
	Ok((StatusCode::ACCEPTED, Json(deployed)))
}

#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
struct DeployRequest {
	server_id: ServerId,
	#[serde(default)]
	environment_id: Option<EnvironmentId>,
	#[serde(default)]
	name: Option<String>,
	/// Answers to `input` variables and replacement hostnames for `domain`
	/// variables.
	#[serde(default)]
	inputs: BTreeMap<String, String>,
	/// A model to link, for templates with `gateway`.
	#[serde(default)]
	model_id: Option<ModelId>,
	/// A saved registry to pull the images with.
	#[serde(default)]
	registry_id: Option<RegistryId>,
}

/// Deploys a template into the project; 202 with what was created. Caller
/// must hold `create` on the application or stack it becomes.
async fn deploy(
	State(s): State<AppState>,
	user: AuthUser,
	Path((team, project, id)): Path<(TeamId, ProjectId, String)>,
	Json(body): Json<DeployRequest>,
) -> AppResult<(StatusCode, Json<Deployed>)> {
	let deployed = service::deploy(
		&s,
		user.id,
		team,
		project,
		body.environment_id,
		body.server_id,
		&id,
		DeployInput {
			name: body.name,
			inputs: body.inputs,
			model: body.model_id,
			registry: body.registry_id,
		},
	)
	.await?;
	Ok((StatusCode::ACCEPTED, Json(deployed)))
}
