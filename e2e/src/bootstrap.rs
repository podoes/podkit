//! Lab hooks: make an administrator, a team and an API token, and clean up after a run.

use std::io::Write;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

const EMAIL: &str = "admin@e2e.test";
const PASSWORD: &str = "e2e-password-0123456789";

fn var(name: &str) -> Result<String> {
	std::env::var(name).with_context(|| format!("{name} is not set"))
}

/// Append `KEY=VALUE` lines to `$PROVA_ENV_OUT`: what later scenarios see.
fn export(pairs: &[(&str, &str)]) -> Result<()> {
	let mut out = std::fs::OpenOptions::new()
		.append(true)
		.open(var("PROVA_ENV_OUT")?)
		.context("open $PROVA_ENV_OUT")?;
	for (k, v) in pairs {
		writeln!(out, "{k}={v}")?;
	}
	Ok(())
}

async fn call(
	method: Method,
	url: &str,
	bearer: Option<&str>,
	body: Option<&Value>,
) -> Result<(StatusCode, Value)> {
	let mut req = cli::client()
		.request(method, url)
		.header("accept", "application/json");
	if let Some(b) = bearer {
		req = req.bearer_auth(b);
	}
	if let Some(b) = body {
		req = req
			.header("content-type", "application/json")
			.body(b.to_string());
	}
	let resp = req.send().await.with_context(|| format!("request {url}"))?;
	let status = resp.status();
	let text = resp.text().await.unwrap_or_default();
	Ok((status, serde_json::from_str(&text).unwrap_or(Value::Null)))
}

async fn expect(
	method: Method,
	url: &str,
	bearer: Option<&str>,
	body: Option<&Value>,
	ok: &[u16],
) -> Result<Value> {
	let (status, value) = call(method.clone(), url, bearer, body).await?;
	if !ok.contains(&status.as_u16()) {
		bail!("{method} {url}: {status}: {value}");
	}
	Ok(value)
}

async fn wait_healthy(url: &str) -> Result<()> {
	let client = cli::client();
	let deadline = std::time::Instant::now() + Duration::from_secs(180);
	loop {
		if let Ok(r) = client.get(format!("{url}/health")).send().await
			&& r.status() == StatusCode::OK
		{
			return Ok(());
		}
		if std::time::Instant::now() >= deadline {
			bail!("{url}/health: not ok after 180s");
		}
		tokio::time::sleep(Duration::from_secs(2)).await;
	}
}

async fn login(url: &str, email: &str, password: &str) -> Result<String> {
	let body = json!({"email": email, "password": password});
	let v = expect(
		Method::POST,
		&format!("{url}/api/v1/auth/login"),
		None,
		Some(&body),
		&[200],
	)
	.await?;
	Ok(v["token"]
		.as_str()
		.context("login answered no token")?
		.to_owned())
}

async fn make_token(url: &str, session: &str, team: &str) -> Result<String> {
	let name = format!("e2e-{}", std::env::var("PROVA_RUN_ID").unwrap_or_default());
	let body = json!({"name": name, "scopes": ["root"], "project_ids": [], "expires_in_days": 1});
	let v = expect(
		Method::POST,
		&format!("{url}/api/v1/teams/{team}/api-tokens"),
		Some(session),
		Some(&body),
		&[200, 201],
	)
	.await?;
	Ok(v["secret"]
		.as_str()
		.context("token answered no secret")?
		.to_owned())
}

fn base_url() -> Result<String> {
	if let Ok(url) = std::env::var("PODKIT_URL") {
		return Ok(url.trim_end_matches('/').to_owned());
	}
	let host = var("PROVA_NODE_SERVER_HOST")?;
	let port = std::env::var("PROVA_NODE_SERVER_PORT_8080").unwrap_or_else(|_| "8080".into());
	Ok(format!("http://{host}:{port}"))
}

/// Lab setup for a fresh podkit: wait for it, make the administrator, a team and a token.
pub async fn lab() -> Result<()> {
	let url = base_url()?;
	wait_healthy(&url).await?;
	let register = json!({
		"name": "E2E Admin", "email": EMAIL, "password": PASSWORD,
		"setup_token": var("PODKIT_SETUP_TOKEN")?,
	});
	let (status, value) = call(
		Method::POST,
		&format!("{url}/api/v1/auth/register"),
		None,
		Some(&register),
	)
	.await?;
	if ![201, 400, 409].contains(&status.as_u16()) {
		bail!("register: {status}: {value}");
	}
	let session = login(&url, EMAIL, PASSWORD).await?;
	let teams = expect(
		Method::GET,
		&format!("{url}/api/v1/teams"),
		Some(&session),
		None,
		&[200],
	)
	.await?;
	let team = if let Some(t) = teams.as_array().and_then(|t| t.first()) {
		t["id"].to_string()
	} else {
		let body = json!({"name": "E2E", "slug": "e2e"});
		let made = expect(
			Method::POST,
			&format!("{url}/api/v1/teams"),
			Some(&session),
			Some(&body),
			&[200, 201],
		)
		.await?;
		made["id"].to_string()
	};
	// A fresh instance has no template catalog until an administrator downloads it (docs/templates.md).
	if let Err(e) = expect(
		Method::POST,
		&format!("{url}/api/v1/templates/refresh"),
		Some(&session),
		None,
		&[200],
	)
	.await
	{
		eprintln!("warning: the template catalog was not downloaded: {e:#}");
	}
	let token = make_token(&url, &session, &team).await?;
	wait_local_server(&url, &session, &team).await?;
	export(&[
		("PODKIT_URL", &url),
		("PODKIT_EMAIL", EMAIL),
		("PODKIT_PASSWORD", PASSWORD),
		("PODKIT_TOKEN", &token),
		("PODKIT_TEAM", &team),
	])
}

/// The scenarios start as soon as the setup ends, and many of them need the team's local server.
async fn wait_local_server(url: &str, session: &str, team: &str) -> Result<()> {
	let servers = format!("{url}/api/v1/teams/{team}/servers");
	for _ in 0..60 {
		let list = expect(Method::GET, &servers, Some(session), None, &[200]).await?;
		if list.as_array().is_some_and(|l| {
			l.iter()
				.any(|s| s["is_local"] == true && s["status"] == "active")
		}) {
			return Ok(());
		}
		tokio::time::sleep(Duration::from_secs(2)).await;
	}
	bail!("the team's local server did not become active in 120 s")
}

/// Lab setup for the dogfood instance: remove leftovers of earlier runs and make a throwaway team.
pub async fn dogfood() -> Result<()> {
	let url = var("PODKIT_URL")?.trim_end_matches('/').to_owned();
	let session = login(&url, &var("DOGFOOD_EMAIL")?, &var("DOGFOOD_PASSWORD")?).await?;
	let (status, teams) = call(
		Method::GET,
		&format!("{url}/api/v1/instance/teams?limit=200"),
		Some(&session),
		None,
	)
	.await?;
	if status.as_u16() == 404 {
		return dogfood_member(&url, &session).await;
	}
	anyhow::ensure!(status.as_u16() == 200, "list teams: {status}: {teams}");
	for t in teams["items"].as_array().into_iter().flatten() {
		if t["slug"].as_str().is_some_and(|s| s.starts_with("e2e-")) {
			let id = &t["id"];
			expect(
				Method::DELETE,
				&format!("{url}/api/v1/instance/teams/{id}"),
				Some(&session),
				None,
				&[204],
			)
			.await
			.with_context(|| format!("delete leftover team {}", t["slug"]))?;
		}
	}
	let run = var("PROVA_RUN_ID")?;
	let body = json!({"name": format!("E2E {run}"), "slug": format!("e2e-{run}")});
	let team = expect(
		Method::POST,
		&format!("{url}/api/v1/teams"),
		Some(&session),
		Some(&body),
		&[200, 201],
	)
	.await?["id"]
		.to_string();
	let token = make_token(&url, &session, &team).await?;
	export(&[
		("PODKIT_URL", &url),
		("PODKIT_TOKEN", &token),
		("PODKIT_TEAM", &team),
		("PODKIT_SESSION", &session),
	])
}

/// Delete the throwaway team of [`dogfood`].
pub async fn teardown_dogfood() -> Result<()> {
	if std::env::var_os("PODKIT_SESSION").is_none() {
		return Ok(());
	}
	let url = var("PODKIT_URL")?.trim_end_matches('/').to_owned();
	let team = var("PODKIT_TEAM")?;
	expect(
		Method::DELETE,
		&format!("{url}/api/v1/instance/teams/{team}"),
		Some(&var("PODKIT_SESSION")?),
		None,
		&[204],
	)
	.await
	.map(|_| ())
}

/// An account that is not the instance administrator cannot make teams: use the team `e2e`
/// the administrator made for it. Scenarios delete what they create, and nothing is torn down.
async fn dogfood_member(url: &str, session: &str) -> Result<()> {
	let teams = expect(
		Method::GET,
		&format!("{url}/api/v1/teams"),
		Some(session),
		None,
		&[200],
	)
	.await?;
	let Some(team) = teams
		.as_array()
		.into_iter()
		.flatten()
		.find(|t| t["slug"] == "e2e")
	else {
		bail!(
			"DOGFOOD_EMAIL is not the instance administrator and is in no team with the slug e2e: \
			 as the administrator, make a team e2e (it gets the local server) and add the account as Owner"
		);
	};
	let team = team["id"].to_string();
	let token = make_token(url, session, &team).await?;
	export(&[
		("PODKIT_URL", url),
		("PODKIT_TOKEN", &token),
		("PODKIT_TEAM", &team),
	])
}
