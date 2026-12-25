//! Writes the document: every path and method of the router, each asked what it takes and
//! answers ([`Probe`]), plus what is enforced outside the handlers (token scopes from the
//! token gate, team permissions as the permission walk saw them).

use std::collections::{BTreeMap, BTreeSet};

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request};
use serde_json::{Map, Value, json};
use tower::ServiceExt;

use super::describe::{Content, Described, Gens, Operation, Probe};
use crate::auth::tokens::{Grant, Scope, check};
use crate::ids::{ApiTokenId, TeamId, UserId};
use crate::tests::route_table::{fill, methods, paths};

/// `METHOD path resource:action…`, what `authorize` was asked for while the permission walk
/// called the route.
pub const PERMISSIONS: &str = include_str!("permissions.txt");

/// The billing provider's callback exists only in the `cloud` build.
const NOT_DESCRIBED: &str = "/webhooks/billing";

/// A route with what its handler said.
struct Route {
	method: String,
	path: String,
	handler: &'static str,
	op: Operation,
}

async fn ask(router: &Router, gens: &mut Gens) -> (Vec<Route>, Vec<String>) {
	let mut found = Vec::new();
	let mut wrong = Vec::new();
	for path in paths(router) {
		if path == NOT_DESCRIBED {
			continue;
		}
		let uri = fill(&path, |_| "1".to_owned());
		for method in methods(router, &uri).await {
			let request = Request::builder()
				.method(method.as_str())
				.uri(&uri)
				.extension(Probe)
				.body(Body::empty())
				.unwrap();
			let response = router.clone().oneshot(request).await.unwrap();
			let Some(described) = response.extensions().get::<Described>() else {
				wrong.push(format!(
					"{method} {path} is not described: wrap its handler in `api!(…)` where the route is \
					 registered (see crate::openapi)"
				));
				continue;
			};
			let mut op = Operation::default();
			for step in described.steps.iter() {
				step(&mut op, gens);
			}
			found.push(Route {
				method,
				path: path.clone(),
				handler: described.handler,
				op,
			});
		}
	}
	(found, wrong)
}

fn camel(words: impl Iterator<Item = impl AsRef<str>>) -> String {
	let mut out = String::new();
	for word in words {
		for part in word
			.as_ref()
			.split(|c: char| !c.is_ascii_alphanumeric())
			.filter(|p| !p.is_empty())
		{
			let mut chars = part.chars();
			match chars.next() {
				Some(first) if out.is_empty() => out.push(first.to_ascii_lowercase()),
				Some(first) => out.push(first.to_ascii_uppercase()),
				None => {}
			}
			out.extend(chars);
		}
	}
	out
}

/// The handler's module and name, without the words that say nothing.
fn words(handler: &str) -> impl Iterator<Item = &str> {
	handler
		.split("::")
		.skip(1)
		.filter(|s| !matches!(*s, "routes" | "api" | "hooks" | "host_routes"))
}

/// One name per route, from the handler. A handler mounted twice keeps the plain name under
/// `/api/v1` and, elsewhere, gains the path's own words.
fn operation_ids(routes: &[Route]) -> Vec<String> {
	let ids: Vec<String> = routes.iter().map(|r| camel(words(r.handler))).collect();
	let mut shared: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
	for (i, id) in ids.iter().enumerate() {
		shared.entry(id).or_default().push(i);
	}
	let mut unique = ids.clone();
	for at in shared.values().filter(|v| v.len() > 1) {
		let segments = |i: usize| {
			routes[i]
				.path
				.split('/')
				.filter(|s| !s.is_empty() && !s.starts_with('{'))
				.collect::<Vec<_>>()
		};
		let first = *at
			.iter()
			.min_by_key(|&&i| {
				(
					!routes[i].path.starts_with("/api/v1/"),
					routes[i].path.len(),
				)
			})
			.expect("two or more");
		let plain: BTreeSet<&str> = segments(first).into_iter().collect();
		for &i in at.iter().filter(|&&i| i != first) {
			let mut own: Vec<&str> = segments(i)
				.into_iter()
				.filter(|s| !plain.contains(s))
				.collect();
			if own.is_empty() {
				own = segments(i);
			}
			unique[i] = camel(std::iter::once(ids[i].as_str()).chain(["at"]).chain(own));
		}
	}
	unique
}

fn path_parameters(path: &str, types: &[Value]) -> Vec<Value> {
	let mut fields = Vec::new();
	let mut rest = path;
	while let Some((_, after)) = rest.split_once('{') {
		let (name, after) = after.split_once('}').expect("a closed path parameter");
		fields.push(name.trim_start_matches('*'));
		rest = after;
	}
	fields
		.iter()
		.enumerate()
		.map(|(i, name)| {
			// A handler that reads a struct names its fields; one that reads a tuple, the
			// parameters in order; one that reads neither leaves the name to say.
			let named = types
				.first()
				.and_then(|t| t.get("properties"))
				.and_then(|p| p.get(*name));
			let ordered = types.get(i).filter(|t| t.get("properties").is_none());
			let schema = named.or(ordered).cloned().unwrap_or_else(|| {
				if *name == "id" || name.ends_with("_id") {
					json!({ "type": "integer", "format": "int64" })
				} else {
					json!({ "type": "string" })
				}
			});
			json!({ "name": name, "in": "path", "required": true, "schema": schema })
		})
		.collect()
}

/// The token scopes that may make this request, any one of them; none when only a signed-in
/// person may.
fn token_scopes(method: &str, path: &str) -> Vec<&'static str> {
	let method = Method::from_bytes(method.as_bytes()).expect("a method");
	let path = fill(path.trim_start_matches("/api/v1"), |_| "1".to_owned());
	let may = |scope: Scope| {
		let grant = Grant {
			token: ApiTokenId(1),
			team: TeamId(1),
			user: UserId(1),
			scopes: vec![scope],
			projects: Vec::new(),
			ceiling: None,
		};
		check(&grant, &method, &path).is_ok()
	};
	let mut scopes: Vec<&str> = Scope::ALL
		.into_iter()
		.filter(|s| !matches!(s, Scope::Root | Scope::ReadSensitive) && may(*s))
		.map(Scope::as_str)
		.collect();
	if scopes.is_empty() && may(Scope::Root) {
		scopes.push(Scope::Root.as_str());
	}
	scopes
}

fn permissions() -> BTreeMap<(&'static str, &'static str), Vec<&'static str>> {
	PERMISSIONS
		.lines()
		.filter(|l| !l.is_empty() && !l.starts_with('#'))
		.map(|line| {
			let mut words = line.split_whitespace();
			let method = words.next().expect("a method");
			let path = words.next().expect("a path");
			((method, path), words.collect())
		})
		.collect()
}

fn content(c: &Content) -> Value {
	json!({ c.media: { "schema": c.schema } })
}

/// Rewrites every `$ref` to a component named in `renamed`.
fn repoint(value: &mut Value, renamed: &BTreeMap<String, String>) {
	match value {
		Value::Object(map) => {
			if let Some(Value::String(target)) = map.get_mut("$ref")
				&& let Some(name) = target.strip_prefix("#/components/schemas/")
				&& let Some(new) = renamed.get(name)
			{
				*target = format!("#/components/schemas/{new}");
			}
			map.values_mut().for_each(|v| repoint(v, renamed));
		}
		Value::Array(items) => items.iter_mut().for_each(|v| repoint(v, renamed)),
		_ => {}
	}
}

/// Request fields that carry a secret: podkit takes them and never gives them back.
fn is_secret(name: &str) -> bool {
	let holds = [
		"password",
		"passphrase",
		"secret",
		"token",
		"private_key",
		"deploy_key",
		"access_key",
		"recovery_code",
	]
	.iter()
	.any(|w| name.contains(w));
	name == "env"
		|| (holds
			&& !name.ends_with("_id")
			&& !name.ends_with("_provider")
			&& !name.starts_with("generate_"))
}

fn mark_write_only(value: &mut Value) {
	match value {
		Value::Object(map) => {
			if let Some(Value::Object(properties)) = map.get_mut("properties") {
				for (name, schema) in properties {
					if is_secret(name)
						&& let Value::Object(schema) = schema
					{
						schema.insert("writeOnly".to_owned(), json!(true));
					}
				}
			}
			map.values_mut().for_each(mark_write_only);
		}
		Value::Array(items) => items.iter_mut().for_each(mark_write_only),
		_ => {}
	}
}

/// Keys in order, whatever features `serde_json` was built with.
fn sorted(value: Value) -> Value {
	match value {
		Value::Object(map) => {
			let mut ordered: BTreeMap<String, Value> =
				map.into_iter().map(|(k, v)| (k, sorted(v))).collect();
			// A flattened type names its required fields once per branch.
			if let Some(Value::Array(required)) = ordered.get_mut("required") {
				let mut seen = BTreeSet::new();
				required.retain(|r| r.as_str().is_none_or(|r| seen.insert(r.to_owned())));
			}
			Value::Object(ordered.into_iter().collect())
		}
		Value::Array(items) => Value::Array(items.into_iter().map(sorted).collect()),
		other => other,
	}
}

/// What every refused request answers. The extractors' own refusals are plain text.
fn error_response() -> Value {
	json!({
		"description": "Refused or failed; the status says which.",
		"content": {
			"application/json": { "schema": { "$ref": "#/components/schemas/Error" } },
			"text/plain": { "schema": { "type": "string" } },
		},
	})
}

fn error_schema() -> Value {
	json!({
		"type": "object",
		"properties": {
			"error": { "type": "string", "description": "A sentence for a person." },
			"issues": { "description": "With 422: what in the request is not supported." },
		},
		"required": ["error"],
	})
}

/// Why a type has to be renamed, for every two that share a name: schemars tells them apart
/// with a number, which would move when a type is added.
fn clashes(schemas: &Map<String, Value>) -> impl Iterator<Item = String> {
	schemas.keys().filter_map(|name| {
		let name = name.trim_end_matches("Input");
		let base = name.trim_end_matches(char::is_numeric);
		(base.len() < name.len() && schemas.contains_key(base)).then(|| {
			format!(
				"two types are both called `{base}`: give one `#[cfg_attr(feature = \"openapi\", \
				 schemars(rename = \"…\"))]`"
			)
		})
	})
}

/// The operation object of one route, answering `status` on success.
fn operation(
	route: Route,
	id: &str,
	status: u16,
	permission: Option<Vec<&str>>,
	renamed: &BTreeMap<String, String>,
) -> Value {
	let Route {
		method,
		path,
		handler,
		mut op,
	} = route;
	if let Some(body) = &mut op.body {
		repoint(&mut body.schema, renamed);
		mark_write_only(&mut body.schema);
	}
	let mut parameters = path_parameters(&path, &op.path_types);
	parameters.extend(op.params);
	for parameter in &mut parameters {
		repoint(parameter, renamed);
	}

	let mut success = json!({ "description": "Success." });
	if let Some(response) = &op.response {
		success["content"] = content(response);
	}
	let mut operation = json!({
		"operationId": id,
		"tags": [words(handler).next().unwrap_or("podkit")],
		"responses": { status.to_string(): success, "default": error_response() },
		"security": if op.authenticated { json!([{ "bearer": [] }]) } else { json!([]) },
	});
	for (other, schema) in op.others {
		operation["responses"][other.to_string()] = json!({
			"description": "Success.",
			"content": { "application/json": { "schema": schema } },
		});
	}
	if !parameters.is_empty() {
		operation["parameters"] = parameters.into();
	}
	if let Some(body) = &op.body {
		operation["requestBody"] = json!({ "required": body.required, "content": content(body) });
	}
	for (name, value) in op.extensions {
		operation[name] = value;
	}
	if op.authenticated && path.starts_with("/api/v1/") {
		let scopes = token_scopes(&method, &path);
		if scopes.is_empty() {
			operation["x-podkit-session-only"] = true.into();
		} else {
			operation["x-podkit-token-scopes"] = scopes.into();
		}
	}
	if path.starts_with("/api/v1/instance/") {
		operation["x-podkit-instance-admin"] = true.into();
	}
	if let Some(needed) = permission {
		operation["x-podkit-permission"] = needed.into();
	}
	operation
}

/// The document of `router`, or what is missing from it.
pub async fn document(router: &Router) -> Result<Value, Vec<String>> {
	let mut gens = Gens::new();
	let (mut found, mut wrong) = ask(router, &mut gens).await;
	found.sort_by(|a, b| (&a.path, &a.method).cmp(&(&b.path, &b.method)));
	let ids = operation_ids(&found);
	let permissions = permissions();

	let mut in_request = gens.request.take_definitions(true);
	let mut schemas = gens.response.take_definitions(true);
	// A type read and written differently is two schemas.
	let renamed: BTreeMap<String, String> = in_request
		.iter()
		.filter(|(name, schema)| schemas.get(*name).is_some_and(|other| other != *schema))
		.map(|(name, _)| (name.clone(), format!("{name}Input")))
		.collect();

	let mut document_paths: Map<String, Value> = Map::new();
	for (route, id) in found.into_iter().zip(ids) {
		let Some(status) = route.op.status else {
			wrong.push(format!(
				"{} {}: its return type does not say the status, add `.status(…)` in its `api!`",
				route.method, route.path
			));
			continue;
		};
		let (path, method) = (route.path.clone(), route.method.to_ascii_lowercase());
		let permission = permissions
			.get(&(route.method.as_str(), path.as_str()))
			.cloned();
		let operation = operation(route, &id, status, permission, &renamed);
		document_paths.entry(path).or_insert_with(|| json!({}))[method] = operation;
	}

	for (name, mut schema) in std::mem::take(&mut in_request) {
		repoint(&mut schema, &renamed);
		mark_write_only(&mut schema);
		let name = renamed.get(&name).cloned().unwrap_or(name);
		schemas.insert(name, schema);
	}
	schemas.insert("Error".to_owned(), error_schema());
	wrong.extend(clashes(&schemas));

	if !wrong.is_empty() {
		return Err(wrong);
	}
	Ok(sorted(json!({
		"openapi": "3.1.0",
		"info": {
			"title": "podkit",
			"version": env!("CARGO_PKG_VERSION"),
			"description": "The JSON API of podkit. 64-bit ids are larger than a double holds exactly.",
			"license": { "name": "AGPL-3.0-or-later", "identifier": "AGPL-3.0-or-later" },
		},
		"paths": document_paths,
		"components": {
			"securitySchemes": {
				"bearer": {
					"type": "http",
					"scheme": "bearer",
					"description": "A session token from `POST /api/v1/auth/login`, or an API token (`pk_…`).",
				},
			},
			"schemas": schemas,
		},
	})))
}
