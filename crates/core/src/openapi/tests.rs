use std::collections::{BTreeMap, BTreeSet};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::routing::get;
use serde_json::{Value, json};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;

use super::client::typescript;
use super::spec::document;
use crate::tests::permission_table::{Payload, param};
use crate::tests::route_table::fill;
use crate::tests::{app, rich, state};

/// The router with a database that is never reached: asking a route for its description runs
/// no handler.
async fn router() -> Router {
	let db = PgPoolOptions::new()
		.acquire_timeout(std::time::Duration::from_secs(1))
		.connect_lazy("postgres://nobody@127.0.0.1:1/none")
		.expect("a database URL");
	app(db).await
}

async fn built() -> Value {
	match document(&router().await).await {
		Ok(spec) => spec,
		Err(wrong) => panic!("{} problems:\n\n{}", wrong.len(), wrong.join("\n")),
	}
}

/// Every `(method, path, operation)` of the document.
fn operations(spec: &Value) -> impl Iterator<Item = (String, &str, &Value)> {
	spec["paths"]
		.as_object()
		.expect("paths")
		.iter()
		.flat_map(|(path, methods)| {
			methods
				.as_object()
				.expect("methods")
				.iter()
				.map(move |(method, op)| (method.to_ascii_uppercase(), path.as_str(), op))
		})
}

/// The committed file, rewritten under `PODKIT_BLESS=1`, else compared.
fn committed(path: &str, now: &str) {
	let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(path);
	if std::env::var_os("PODKIT_BLESS").is_some() {
		std::fs::create_dir_all(path.parent().expect("a directory")).unwrap();
		std::fs::write(&path, now).unwrap();
		return;
	}
	assert!(
		std::fs::read_to_string(&path).is_ok_and(|was| was == now),
		"{} is not what the code says. Write it with:\n  \
		 PODKIT_BLESS=1 cargo test -p podkit-core --features openapi --lib openapi",
		path.display()
	);
}

#[tokio::test]
async fn the_committed_document_and_client_are_current() {
	let spec = built().await;
	committed(
		"openapi.json",
		&(serde_json::to_string_pretty(&spec).unwrap() + "\n"),
	);
	committed("../../sdk/ts/client.ts", &typescript(&spec));
}

#[tokio::test]
async fn a_route_without_a_description_is_named() {
	let router = router()
		.await
		.route("/api/v1/undescribed", get(|| async {}));
	let wrong = document(&router).await.unwrap_err();
	assert_eq!(
		wrong,
		[
			"GET /api/v1/undescribed is not described: wrap its handler in `api!(…)` where the \
		  route is registered (see crate::openapi)"
		]
	);
}

#[tokio::test]
async fn the_document_is_valid_openapi() {
	let meta: Value = serde_json::from_str(include_str!("oas-3.1.schema.json")).unwrap();
	let meta = jsonschema::draft202012::new(&meta).unwrap();
	let spec = built().await;
	let wrong: Vec<String> = meta
		.iter_errors(&spec)
		.map(|e| format!("{}: {e}", e.instance_path()))
		.collect();
	assert!(wrong.is_empty(), "{wrong:#?}");
	// The meta-schema leaves the schemas themselves to JSON Schema.
	for (name, schema) in spec["components"]["schemas"].as_object().unwrap() {
		jsonschema::meta::validate(schema).unwrap_or_else(|e| panic!("{name}: {e}"));
	}
}

fn keys<'a>(value: &'a Value, found: &mut BTreeSet<&'a str>) {
	match value {
		Value::Object(map) => {
			for (key, value) in map {
				found.insert(key);
				keys(value, found);
			}
		}
		Value::Array(items) => items.iter().for_each(|v| keys(v, found)),
		_ => {}
	}
}

/// No example means no secret in one; what podkit takes and never returns says so.
#[tokio::test]
async fn secrets_are_write_only_and_nothing_has_an_example() {
	let spec = built().await;
	let mut found = BTreeSet::new();
	keys(&spec, &mut found);
	assert!(!found.contains("example") && !found.contains("examples"));
	let schemas = &spec["components"]["schemas"];
	for (schema, field) in [
		("CreateApplicationRequest", "registry_password"),
		("CreateApplicationRequest", "git_token"),
		("UpdateApplicationRequest", "deploy_key"),
	] {
		assert_eq!(
			schemas[schema]["properties"][field]["writeOnly"], true,
			"{schema}.{field}"
		);
	}
}

/// Objects that list their properties take no other: an answer with a field the description
/// lacks is as wrong as one with a wrong type. Branches of a combination are left open, each
/// sees only its share.
fn close(schema: &mut Value) {
	match schema {
		Value::Object(map) => {
			let combined = ["allOf", "anyOf", "oneOf"]
				.iter()
				.any(|k| map.contains_key(*k));
			if map.contains_key("properties")
				&& !combined
				&& !map.contains_key("additionalProperties")
			{
				map.insert("additionalProperties".to_owned(), false.into());
			}
			for (key, value) in map {
				match key.as_str() {
					"allOf" => {}
					"oneOf" | "anyOf" => {
						if let Some(branches) = value.as_array_mut() {
							branches.iter_mut().for_each(close);
						}
					}
					_ => close(value),
				}
			}
		}
		Value::Array(items) => items.iter_mut().for_each(close),
		_ => {}
	}
}

fn problems(spec: &Value, schema: &Value, instance: &Value) -> Vec<String> {
	// A schema may be `true`: it takes the components only as part of an object.
	let root = json!({ "allOf": [schema], "components": spec["components"] });
	jsonschema::draft202012::new(&root)
		.unwrap()
		.iter_errors(instance)
		.map(|e| format!("{}: {e}", e.instance_path()))
		.collect()
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn every_get_answers_as_described(db: PgPool) {
	let state = state(db);
	let app = app_of(&state).await;
	let people = rich::seed(&app, &state).await;
	let mut spec = built().await;
	close(&mut spec["components"]);

	let (mut described, mut empty, mut refused) = (0, Vec::new(), Vec::new());
	let mut wrong = Vec::new();
	for (method, route, op) in operations(&spec) {
		let success = &op["responses"]["200"]["content"]["application/json"]["schema"];
		if method != "GET" || success.is_null() || !route.starts_with("/api/") {
			continue;
		}
		let path = fill(route, |name| param(route, name));
		let mut payload = Payload::of(&method, route);
		let (status, body) = loop {
			let request = Request::builder()
				.uri(payload.uri(&path))
				.header(header::AUTHORIZATION, format!("Bearer {}", people.owner))
				.body(Body::empty())
				.unwrap();
			let response = app.clone().oneshot(request).await.unwrap();
			let status = response.status();
			let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
				.await
				.unwrap();
			let text = String::from_utf8_lossy(&bytes).into_owned();
			if status != StatusCode::BAD_REQUEST || !payload.amend(&text) {
				break (status, serde_json::from_str::<Value>(&text).ok());
			}
		};
		if status == StatusCode::OK {
			let mut success = success.clone();
			close(&mut success);
			let body = body.unwrap_or(Value::Null);
			if body.as_array().is_some_and(Vec::is_empty) {
				empty.push(route);
			}
			described += 1;
			for problem in problems(&spec, &success, &body) {
				wrong.push(format!("{route} {problem}"));
			}
		} else {
			refused.push(format!("{status} {route}"));
			// A refusal that is JSON has the error's shape.
			if let Some(body) = body {
				let error = json!({ "$ref": "#/components/schemas/Error" });
				for problem in problems(&spec, &error, &body) {
					wrong.push(format!("{route} {status} {problem}"));
				}
			}
		}
	}
	println!(
		"{described} GETs answered 200 and were checked, {} of them with an empty list:\n  {}\n\
		 {} did not answer 200:\n  {}",
		empty.len(),
		empty.join("\n  "),
		refused.len(),
		refused.join("\n  ")
	);
	assert!(wrong.is_empty(), "{}:\n{}", wrong.len(), wrong.join("\n"));
	assert!(described > 130, "only {described} answers checked");
}

async fn app_of(state: &crate::state::AppState) -> Router {
	crate::routes::routes(state.clone()).await.unwrap()
}

#[tokio::test]
async fn the_document_is_served_compressed_with_an_etag() {
	let app = router().await;
	let ask = |headers: &[(header::HeaderName, &str)]| {
		let mut request = Request::builder().uri("/api/v1/openapi.json");
		for (name, value) in headers {
			request = request.header(name, *value);
		}
		let request = request.body(Body::empty()).unwrap();
		let app = app.clone();
		async move {
			let response = app.oneshot(request).await.unwrap();
			let status = response.status();
			let headers = response.headers().clone();
			let body = axum::body::to_bytes(response.into_body(), usize::MAX)
				.await
				.unwrap();
			(status, headers, body)
		}
	};

	let (status, headers, plain) = ask(&[]).await;
	assert_eq!(status, StatusCode::OK);
	assert!(headers.get(header::CONTENT_ENCODING).is_none());
	let served: Value = serde_json::from_slice(&plain).unwrap();
	assert_eq!(served, built().await);
	let etag = headers[header::ETAG].to_str().unwrap().to_owned();

	let (_, headers, gzipped) = ask(&[(header::ACCEPT_ENCODING, "br, gzip")]).await;
	assert_eq!(headers[header::CONTENT_ENCODING], "gzip");
	assert_eq!(headers[header::VARY], "accept-encoding");
	let mut unpacked = Vec::new();
	std::io::Read::read_to_end(
		&mut flate2::read::GzDecoder::new(&gzipped[..]),
		&mut unpacked,
	)
	.unwrap();
	assert_eq!(unpacked, plain);
	println!("{} bytes embedded, {} unpacked", gzipped.len(), plain.len());

	let (_, headers, _) = ask(&[(header::ACCEPT_ENCODING, "gzip;q=0")]).await;
	assert!(headers.get(header::CONTENT_ENCODING).is_none());

	let (status, _, body) = ask(&[(header::IF_NONE_MATCH, &etag)]).await;
	assert_eq!((status, body.len()), (StatusCode::NOT_MODIFIED, 0));
}

/// The generated client against a test instance: it lists applications and queues a deploy.
#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn the_typescript_client_lists_and_deploys(db: PgPool) {
	let node = std::process::Command::new("node").arg("--version").output();
	if node.is_err() {
		// CI installs node; a laptop without it has nothing to run the client with.
		assert!(
			std::env::var_os("CI").is_none(),
			"no node to run sdk/ts/smoke.ts"
		);
		eprintln!("skipping: no node");
		return;
	}
	let state = state(db);
	let app = app_of(&state).await;
	let people = rich::seed(&app, &state).await;
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = format!("http://{}", listener.local_addr().unwrap());
	let service = app.into_make_service_with_connect_info::<std::net::SocketAddr>();
	let server = tokio::spawn(async move { axum::serve(listener, service).await });
	let run = tokio::process::Command::new("node")
		.arg(concat!(
			env!("CARGO_MANIFEST_DIR"),
			"/../../sdk/ts/smoke.ts"
		))
		.env("PODKIT_URL", url)
		.env("PODKIT_TOKEN", people.owner)
		.kill_on_drop(true)
		.output();
	let run = tokio::time::timeout(std::time::Duration::from_secs(60), run)
		.await
		.expect("smoke.ts did not finish")
		.unwrap();
	server.abort();
	assert!(
		run.status.success(),
		"{}{}",
		String::from_utf8_lossy(&run.stdout),
		String::from_utf8_lossy(&run.stderr)
	);
}

/// The commands of the `sh` blocks of `docs/api.md`, each with the answer its comment shows.
fn examples(doc: &str) -> Vec<(Vec<String>, Option<String>)> {
	// What the prose defines; a block's own assignments override.
	let mut variables: BTreeMap<String, String> =
		[("PODKIT", ""), ("P", "/api/v1/teams/1/projects/1")]
			.map(|(k, v)| (k.to_owned(), v.to_owned()))
			.into();
	let mut found: Vec<(Vec<String>, Option<String>)> = Vec::new();
	let (mut inside, mut command, mut answering) = (false, String::new(), false);
	for line in doc.lines() {
		if line.starts_with("```") {
			inside = !inside && line == "```sh";
			answering = false;
			continue;
		}
		if !inside {
			continue;
		}
		if command.is_empty() && line.starts_with('#') {
			let text = line.trim_start_matches('#').trim_start();
			if let Some((_, last)) = found.last_mut() {
				if let Some(answer) = text.strip_prefix('→') {
					*last = Some(answer.trim().to_owned());
					answering = true;
				} else if answering {
					let answer = last.as_mut().expect("an answer that goes on");
					answer.push_str(text);
				}
			}
			continue;
		}
		answering = false;
		command.push_str(line.strip_suffix('\\').unwrap_or(line));
		// A quoted body may run over lines, with or without a backslash.
		let Some(words) = shlex::split(&command).filter(|_| !line.ends_with('\\')) else {
			command.push('\n');
			continue;
		};
		let answer = line.split_once("# →").map(|(_, a)| a.trim().to_owned());
		command.clear();
		let expand = |word: &str| {
			let mut out = String::new();
			let mut rest = word;
			while let Some((before, after)) = rest.split_once('$') {
				out.push_str(before);
				let end = after
					.find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
					.unwrap_or(after.len());
				if end == 0 {
					out.push('$');
				} else {
					out.push_str(variables.get(&after[..end]).map_or("1", String::as_str));
				}
				rest = &after[end..];
			}
			out + rest
		};
		match words.first().map(String::as_str) {
			Some("curl") => found.push((words.iter().map(|w| expand(w)).collect(), answer)),
			Some(word) => {
				if let Some((name, value)) = word.split_once('=') {
					let value = expand(value);
					variables.insert(name.to_owned(), value);
				}
			}
			None => {}
		}
	}
	found
}

/// The path of the document that `path` is one of: the one with the most words of its own.
fn template<'a>(spec: &'a Value, path: &str) -> Option<&'a str> {
	spec["paths"]
		.as_object()
		.expect("paths")
		.keys()
		.filter_map(|template| {
			let (ours, theirs): (Vec<&str>, Vec<&str>) =
				(path.split('/').collect(), template.split('/').collect());
			(ours.len() == theirs.len()
				&& ours
					.iter()
					.zip(&theirs)
					.all(|(o, t)| o == t || t.starts_with('{')))
			.then(|| {
				(
					theirs.iter().filter(|t| !t.starts_with('{')).count(),
					template,
				)
			})
		})
		.max_by_key(|(literal, _)| *literal)
		.map(|(_, template)| template.as_str())
}

/// Every property name a value of `schema` can hold.
fn property_names(
	spec: &Value,
	schema: &Value,
	seen: &mut BTreeSet<String>,
	out: &mut BTreeSet<String>,
) {
	match schema {
		Value::Object(map) => {
			if let Some(name) = map.get("$ref").and_then(Value::as_str)
				&& seen.insert(name.to_owned())
			{
				let name = name.rsplit('/').next().expect("a name");
				property_names(spec, &spec["components"]["schemas"][name], seen, out);
			}
			if let Some(properties) = map.get("properties").and_then(Value::as_object) {
				out.extend(properties.keys().cloned());
			}
			for value in map.values() {
				property_names(spec, value, seen, out);
			}
		}
		Value::Array(items) => items
			.iter()
			.for_each(|v| property_names(spec, v, seen, out)),
		_ => {}
	}
}

/// What one example of the docs has wrong.
fn check_example(spec: &Value, words: &[String], answer: Option<&str>) -> Vec<String> {
	let after = |flag: &str| {
		let at = words.iter().position(|w| w == flag)?;
		words.get(at + 1).map(String::as_str)
	};
	let Some(url) = words.iter().find(|w| w.starts_with("/api/v1")) else {
		return vec!["no API path".to_owned()];
	};
	let path = url.split('?').next().expect("a path");
	let data = after("-d");
	let method = after("-X").unwrap_or(if data.is_some() { "post" } else { "get" });
	let Some(template) = template(spec, path) else {
		return vec![format!("no route {path}")];
	};
	let op = &spec["paths"][template][method.to_ascii_lowercase()];
	if op.is_null() {
		return vec![format!("no {method} {template}")];
	}
	let mut wrong = Vec::new();
	if let Some(data) = data {
		let schema = &op["requestBody"]["content"]["application/json"]["schema"];
		match serde_json::from_str::<Value>(data) {
			_ if schema.is_null() => wrong.push("it takes no JSON body".to_owned()),
			Ok(body) => wrong.extend(problems(spec, schema, &body)),
			Err(e) => wrong.push(format!("the body is not JSON: {e}")),
		}
	}
	let Some(answer) = answer else {
		return wrong;
	};
	let status = answer.get(..3).filter(|s| s.parse::<u16>().is_ok());
	let responses = op["responses"].as_object().expect("responses");
	let response = match status {
		Some(status) => responses.get(status),
		None => responses
			.iter()
			.find(|(s, _)| s.starts_with('2'))
			.map(|(_, r)| r),
	};
	let Some(response) = response else {
		wrong.push(format!("it does not answer {status:?}"));
		return wrong;
	};
	let shown = answer[status.map_or(0, str::len)..].trim_start();
	if !shown.starts_with(['{', '[']) {
		return wrong;
	}
	let schema = &response["content"]["application/json"]["schema"];
	// `…` stands for what is left out: then only the names shown are checked.
	match serde_json::Deserializer::from_str(shown)
		.into_iter::<Value>()
		.next()
	{
		Some(Ok(body)) if !shown.contains('…') => wrong.extend(problems(spec, schema, &body)),
		_ => {
			let mut names = BTreeSet::new();
			property_names(spec, schema, &mut BTreeSet::new(), &mut names);
			let parts: Vec<&str> = shown.split('"').collect();
			for pair in parts.windows(2).skip(1).step_by(2) {
				if pair[1].trim_start().starts_with(':') && !names.contains(pair[0]) {
					wrong.push(format!("the answer has no `{}`", pair[0]));
				}
			}
		}
	}
	wrong
}

#[tokio::test]
async fn the_examples_of_the_api_docs_match_the_document() {
	let mut spec = built().await;
	close(&mut spec["components"]);
	let examples = examples(include_str!("../../../../docs/api.md"));
	let wrong: Vec<String> = examples
		.iter()
		.flat_map(|(words, answer)| {
			check_example(&spec, words, answer.as_deref())
				.into_iter()
				.map(move |problem| format!("{}: {problem}", words.join(" ")))
		})
		.collect();
	println!("{} examples checked", examples.len());
	// The check sees a field that is not there, in a body and in an elided answer.
	let words = |text: &str| shlex::split(text).unwrap();
	let body = words("curl /api/v1/teams/1/registries -d '{\"nam\":\"x\"}'");
	assert!(!check_example(&spec, &body, None).is_empty());
	let elided = words("curl /api/v1/teams/1/registries");
	assert_eq!(
		check_example(&spec, &elided, Some("[{\"nam\": …}]")),
		["the answer has no `nam`"]
	);
	assert!(wrong.is_empty(), "{}:\n{}", wrong.len(), wrong.join("\n"));
	assert!(
		examples.len() > 70,
		"only {} examples found",
		examples.len()
	);
}
