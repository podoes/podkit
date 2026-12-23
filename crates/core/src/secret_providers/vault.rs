//! Vault and `OpenBao`, KV version 2.

use reqwest::Method;
use serde_json::{Value, json};

use super::{Client, Failure, Secret, optional_segments, segments, send};

/// `path:field` or `path:field@version`.
pub(super) fn parse(reference: &str) -> Result<(Vec<&str>, &str, Option<u64>), Failure> {
	let (path, field) = reference.rsplit_once(':').ok_or(Failure::Reference)?;
	let (field, version) = match field.rsplit_once('@') {
		Some((field, v)) => (field, Some(v.parse().map_err(|_| Failure::Reference)?)),
		None => (field, None),
	};
	if field.is_empty() {
		return Err(Failure::Reference);
	}
	Ok((segments(path)?, field, version))
}

async fn token(client: &mut Client) -> Result<String, Failure> {
	if let Some(token) = &client.token {
		return Ok(token.clone());
	}
	let credential = client.credential()?.to_owned();
	let token = if client.config.role_id.is_empty() {
		credential
	} else {
		let login = client
			.request(Method::POST, ["v1", "auth", "approle", "login"], &[])
			.await?
			.json(&json!({ "role_id": client.config.role_id, "secret_id": credential }));
		// A wrong AppRole is answered with 400.
		let answer = send(namespaced(client, login)).await.map_err(|e| match e {
			Failure::Status(400) => Failure::Denied,
			e => e,
		})?;
		answer["auth"]["client_token"]
			.as_str()
			.ok_or(Failure::Answer)?
			.to_owned()
	};
	client.token = Some(token.clone());
	Ok(token)
}

fn namespaced(client: &Client, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
	if client.config.namespace.is_empty() {
		request
	} else {
		request.header("X-Vault-Namespace", &client.config.namespace)
	}
}

/// A `GET` of `v1/<mount>/<kind>/<prefix>/<path>`.
async fn kv(
	client: &mut Client,
	kind: &str,
	path: &[&str],
	query: &[(&str, String)],
) -> Result<Value, Failure> {
	let token = token(client).await?;
	let config = &client.config;
	let mut url = vec!["v1"];
	url.extend(segments(&config.mount)?);
	url.push(kind);
	url.extend(optional_segments(&config.prefix)?);
	url.extend(path);
	let request = client
		.request(Method::GET, url, query)
		.await?
		.header("X-Vault-Token", token);
	send(namespaced(client, request)).await
}

pub(super) async fn get(client: &mut Client, reference: &str) -> Result<Secret, Failure> {
	let (path, field, version) = parse(reference)?;
	let query: Vec<(&str, String)> = version
		.map(|v| ("version", v.to_string()))
		.into_iter()
		.collect();
	let answer = kv(client, "data", &path, &query).await?;
	let data = &answer["data"];
	let value = match data["data"].get(field) {
		None | Some(Value::Null) => return Err(Failure::NotFound),
		Some(Value::String(text)) => text.clone(),
		Some(other) => other.to_string(),
	};
	Ok(Secret {
		value,
		version: data["metadata"]["version"].as_i64(),
	})
}

pub(super) async fn list(client: &mut Client, dir: &str) -> Result<Vec<String>, Failure> {
	let dir = optional_segments(dir)?;
	let answer = kv(client, "metadata", &dir, &[("list", "true".to_owned())]).await?;
	Ok(answer["data"]["keys"]
		.as_array()
		.ok_or(Failure::Answer)?
		.iter()
		.filter_map(|k| k.as_str().map(str::to_owned))
		.collect())
}

pub(super) async fn test(client: &mut Client) -> Result<(), Failure> {
	let token = token(client).await?;
	let request = client
		.request(Method::GET, ["v1", "auth", "token", "lookup-self"], &[])
		.await?
		.header("X-Vault-Token", token);
	send(namespaced(client, request)).await.map(|_| ())
}
