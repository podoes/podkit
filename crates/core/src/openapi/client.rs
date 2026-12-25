//! Writes `sdk/ts/client.ts` from the document: types for the schemas, one method per
//! operation, no dependency. Kept here rather than taken from npm, so that regenerating it
//! needs nothing but the toolchain that builds podkit and gives the same file offline.

use std::fmt::Write as _;

use serde_json::Value;

/// What every client has, whatever the API.
const RUNTIME: &str = include_str!("client_runtime.ts");

fn reference(schema: &Value) -> Option<&str> {
	schema["$ref"]
		.as_str()?
		.strip_prefix("#/components/schemas/")
}

/// The component's name as a TypeScript one, clear of the client's own.
fn type_name(name: &str) -> String {
	let mut out: String = name
		.chars()
		.filter(|c| c.is_ascii_alphanumeric() || *c == '_')
		.collect();
	// The runtime's `ApiError` is the thrown one; this is the body it carries.
	if out == "Error" {
		return "ErrorBody".to_owned();
	}
	if matches!(
		out.as_str(),
		"Request" | "Response" | "Record" | "Event" | "Int64" | "Podkit" | "ApiError"
	) {
		out.insert_str(0, "Api");
	}
	out
}

fn property(name: &str) -> String {
	let plain = name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
		&& !name.starts_with(|c: char| c.is_ascii_digit());
	if plain {
		name.to_owned()
	} else {
		Value::from(name).to_string()
	}
}

fn union(mut types: Vec<String>) -> String {
	let mut seen = std::collections::BTreeSet::new();
	types.retain(|t| seen.insert(t.clone()));
	if types.iter().any(|t| t == "unknown") {
		return "unknown".to_owned();
	}
	types.join(" | ")
}

fn object(schema: &Value) -> Option<String> {
	let properties = schema["properties"].as_object()?;
	let required = schema["required"].as_array();
	let mut out = "{ ".to_owned();
	for (name, field) in properties {
		let optional = required.is_none_or(|r| !r.iter().any(|n| n == name));
		let mark = if optional { "?" } else { "" };
		let _ = write!(out, "{}{mark}: {}; ", property(name), ts(field));
	}
	out.push('}');
	Some(out)
}

fn typed(schema: &Value, kind: &str) -> String {
	match kind {
		"string" => "string".to_owned(),
		"boolean" => "boolean".to_owned(),
		"null" => "null".to_owned(),
		"integer" if matches!(schema["format"].as_str(), Some("int64" | "uint64")) => {
			"Int64".to_owned()
		}
		"integer" | "number" => "number".to_owned(),
		"array" => match schema["prefixItems"].as_array() {
			Some(items) => format!("[{}]", items.iter().map(ts).collect::<Vec<_>>().join(", ")),
			None => format!("Array<{}>", ts(&schema["items"])),
		},
		_ => object(schema).unwrap_or_else(|| match &schema["additionalProperties"] {
			Value::Null | Value::Bool(true) => "Record<string, unknown>".to_owned(),
			Value::Bool(false) => "Record<string, never>".to_owned(),
			values => format!("Record<string, {}>", ts(values)),
		}),
	}
}

/// The TypeScript type of a JSON schema.
fn ts(schema: &Value) -> String {
	if let Some(name) = reference(schema) {
		return type_name(name);
	}
	if let Some(value) = schema.get("const") {
		return value.to_string();
	}
	if let Some(values) = schema["enum"].as_array() {
		return union(values.iter().map(Value::to_string).collect());
	}
	// What the schema says itself, then what every branch of `allOf` adds.
	let mut parts = Vec::new();
	match &schema["type"] {
		Value::String(kind) => parts.push(typed(schema, kind)),
		Value::Array(kinds) => parts.push(union(
			kinds
				.iter()
				.filter_map(Value::as_str)
				.map(|k| typed(schema, k))
				.collect(),
		)),
		_ => parts.extend(object(schema)),
	}
	for key in ["anyOf", "oneOf"] {
		if let Some(branches) = schema[key].as_array() {
			parts.push(union(branches.iter().map(ts).collect()));
		}
	}
	if let Some(all) = schema["allOf"].as_array() {
		parts.extend(all.iter().map(ts));
	}
	if parts.len() > 1 {
		return parts
			.iter()
			.map(|p| format!("({p})"))
			.collect::<Vec<_>>()
			.join(" & ");
	}
	parts.pop().unwrap_or_else(|| "unknown".to_owned())
}

fn camel(name: &str) -> String {
	let mut out = String::new();
	let mut upper = false;
	for c in name.chars() {
		if c.is_ascii_alphanumeric() {
			out.push(if upper { c.to_ascii_uppercase() } else { c });
			upper = false;
		} else {
			upper = !out.is_empty();
		}
	}
	out
}

fn doc(out: &mut String, indent: &str, text: &str) {
	let text = text.replace("*/", "* /");
	let _ = writeln!(out, "{indent}/**");
	for line in text.lines() {
		let _ = writeln!(out, "{indent} * {line}");
	}
	let _ = writeln!(out, "{indent} */");
}

/// The method's parameters, the URL they fill and the request's options.
fn arguments(path: &str, op: &Value) -> (String, String, String) {
	let parameters = op["parameters"].as_array().map_or(&[][..], Vec::as_slice);
	let of = |place: &str| {
		parameters
			.iter()
			.filter(|p| p["in"] == place)
			.collect::<Vec<_>>()
	};
	let mut args = Vec::new();
	let mut url = path.to_owned();
	for p in of("path") {
		let name = p["name"].as_str().expect("a name");
		let mut arg = camel(name);
		// `/servers/{team_id}/grants/{team_id}` names two teams.
		if args
			.iter()
			.any(|a: &String| a.starts_with(&format!("{arg}:")))
		{
			arg.push('2');
		}
		args.push(format!("{arg}: {}", ts(&p["schema"])));
		url = url.replacen(
			&format!("{{{name}}}"),
			&format!("${{encodeURIComponent(String({arg}))}}"),
			1,
		);
	}
	let mut options = Vec::new();
	if let Some(content) = op["requestBody"]["content"].as_object() {
		let (media, body) = content.iter().next().expect("one body");
		let optional = op["requestBody"]["required"] != true;
		let ty = if media == "application/json" {
			ts(&body["schema"])
		} else {
			"BodyInit".to_owned()
		};
		let mark = if optional { "?" } else { "" };
		args.push(format!("body{mark}: {ty}"));
		options.push("body".to_owned());
		// A form names its own boundary.
		if media != "multipart/form-data" {
			options.push(format!("contentType: \"{media}\""));
		}
	}
	for (place, arg, key) in [
		("query", "query", "query"),
		("header", "headers", "headers"),
	] {
		let found = of(place);
		if found.is_empty() {
			continue;
		}
		let fields: Vec<String> = found
			.iter()
			.map(|p| {
				let mark = if p["required"] == true { "" } else { "?" };
				let name = property(p["name"].as_str().expect("a name"));
				format!("{name}{mark}: {}", ts(&p["schema"]))
			})
			.collect();
		let needed = found.iter().any(|p| p["required"] == true);
		let fields = fields.join("; ");
		args.push(if needed {
			format!("{arg}: {{ {fields} }}")
		} else {
			format!("{arg}: {{ {fields} }} = {{}}")
		});
		options.push(if key == arg {
			arg.to_owned()
		} else {
			format!("{key}: {arg}")
		});
	}
	// A required argument may not follow an optional one.
	if let Some(at) = args.iter().position(|a| a.starts_with("body?:"))
		&& args[at + 1..].iter().any(|a| !a.contains(" = {}"))
	{
		args[at] = args[at].replacen("body?: ", "body: ", 1) + " | undefined";
	}
	let options = if options.is_empty() {
		String::new()
	} else {
		format!(", {{ {} }}", options.join(", "))
	};
	(args.join(", "), url, options)
}

/// One method of the client.
fn method(out: &mut String, verb: &str, path: &str, op: &Value) {
	let (args, url, options) = arguments(path, op);
	let request = format!("\"{}\", `{url}`{options}", verb.to_ascii_uppercase());
	let name = op["operationId"].as_str().expect("an operationId");

	let successes: Vec<&Value> = op["responses"]
		.as_object()
		.expect("responses")
		.iter()
		.filter(|(status, _)| status.starts_with('2'))
		.map(|(_, response)| response)
		.collect();
	let media = successes
		.iter()
		.filter_map(|r| r["content"].as_object())
		.find_map(|c| c.keys().next());
	let stream = &op["x-podkit-stream"];

	doc(
		out,
		"\t",
		&format!("`{} {path}`", verb.to_ascii_uppercase()),
	);
	let line = if op["x-podkit-websocket"] == true {
		let query = if options.contains("query") {
			", query"
		} else {
			""
		};
		format!("{name}({args}): string {{\n\t\treturn this.socket(`{url}`{query});")
	} else if stream.is_object() {
		let item = ts(&stream["item"]);
		let (generator, ty) = if stream["kind"] == "sse" {
			("events", format!("ServerEvent<{item}>"))
		} else {
			("lines", item.clone())
		};
		format!(
			"{name}({args}): AsyncGenerator<{ty}> {{\n\t\treturn this.{generator}<{item}>({request});"
		)
	} else {
		match media.map(String::as_str) {
			Some("application/json") => {
				let types = successes
					.iter()
					.map(|r| {
						r["content"]["application/json"]
							.get("schema")
							.map_or_else(|| "undefined".to_owned(), ts)
					})
					.collect();
				let ty = union(types);
				format!("{name}({args}): Promise<{ty}> {{\n\t\treturn this.json<{ty}>({request});")
			}
			Some("text/plain") => {
				format!("{name}({args}): Promise<string> {{\n\t\treturn this.text({request});")
			}
			Some(_) => {
				format!("{name}({args}): Promise<Response> {{\n\t\treturn this.send({request});")
			}
			None => format!("{name}({args}): Promise<void> {{\n\t\treturn this.empty({request});"),
		}
	};
	let _ = writeln!(out, "\t{line}\n\t}}\n");
}

/// The client of `spec`.
pub fn typescript(spec: &Value) -> String {
	let mut out = String::from(
		"// Generated from crates/core/openapi.json. Do not edit: see src/openapi/mod.rs.\n\n",
	);
	out.push_str(RUNTIME);
	for (name, schema) in spec["components"]["schemas"].as_object().expect("schemas") {
		out.push('\n');
		if let Some(text) = schema["description"].as_str() {
			doc(&mut out, "", text);
		}
		let _ = writeln!(out, "export type {} = {};", type_name(name), ts(schema));
	}
	out.push_str(
		"\n/** One method per operation of the API. */\nexport class Podkit extends Client {\n",
	);
	for (path, operations) in spec["paths"].as_object().expect("paths") {
		for (verb, op) in operations.as_object().expect("operations") {
			method(&mut out, verb, path, op);
		}
	}
	out.truncate(out.trim_end().len());
	out.push_str("\n}\n");
	out
}
