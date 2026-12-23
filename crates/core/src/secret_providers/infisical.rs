//! Infisical with a machine identity (Universal Auth).

use reqwest::Method;
use serde_json::json;

use super::{Client, Failure, Secret, optional_segments, segments, send};

async fn token(client: &mut Client) -> Result<String, Failure> {
	if let Some(token) = &client.token {
		return Ok(token.clone());
	}
	let body = json!({
		"clientId": client.config.client_id,
		"clientSecret": client.credential()?,
	});
	let login = client
		.request(
			Method::POST,
			["api", "v1", "auth", "universal-auth", "login"],
			&[],
		)
		.await?
		.json(&body);
	let token = send(login).await?["accessToken"]
		.as_str()
		.ok_or(Failure::Answer)?
		.to_owned();
	client.token = Some(token.clone());
	Ok(token)
}

/// The query every read sends: the project, the environment and the folder.
fn query(client: &Client, folder: &[&str]) -> Result<[(&'static str, String); 3], Failure> {
	let mut parts = optional_segments(&client.config.path)?;
	parts.extend(folder);
	Ok([
		("workspaceId", client.config.project_id.clone()),
		("environment", client.config.environment.clone()),
		("secretPath", format!("/{}", parts.join("/"))),
	])
}

pub(super) async fn get(client: &mut Client, reference: &str) -> Result<Secret, Failure> {
	let mut folder = segments(reference)?;
	let name = folder.pop().ok_or(Failure::Reference)?;
	let query = query(client, &folder)?;
	let token = token(client).await?;
	let request = client
		.request(Method::GET, ["api", "v3", "secrets", "raw", name], &query)
		.await?
		.bearer_auth(token);
	let answer = send(request).await?;
	let secret = &answer["secret"];
	Ok(Secret {
		value: secret["secretValue"]
			.as_str()
			.ok_or(Failure::Answer)?
			.to_owned(),
		version: secret["version"].as_i64(),
	})
}

pub(super) async fn list(client: &mut Client, dir: &str) -> Result<Vec<String>, Failure> {
	let query = query(client, &optional_segments(dir)?)?;
	let token = token(client).await?;
	let request = client
		.request(Method::GET, ["api", "v3", "secrets", "raw"], &query)
		.await?
		.bearer_auth(token);
	Ok(send(request).await?["secrets"]
		.as_array()
		.ok_or(Failure::Answer)?
		.iter()
		.filter_map(|s| s["secretKey"].as_str().map(str::to_owned))
		.collect())
}

pub(super) async fn test(client: &mut Client) -> Result<(), Failure> {
	list(client, "").await.map(|_| ())
}
