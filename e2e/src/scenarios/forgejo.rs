//! Git pushes and pull requests at a Forgejo: autodeploy and previews.
//!
//! The lab's `forgejo` node runs a Forgejo with one administrator. Podkit connects to it as a
//! Gitea provider, makes the push webhook itself (the server has a `PUBLIC_URL` Forgejo can
//! reach) and builds a one-line Dockerfile on top of whoami, whose `WHOAMI_NAME` shows which
//! commit is serving.

use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

use super::common::{Deployed, Session, expect_page, local_server};
use crate::ctx::{Ctx, until};

const ADMIN: &str = "e2e-admin";
const PASSWORD: &str = "e2e-password-0123456789";
const PODMAN_PS: &str = "cd /tmp && runuser -u podkit -- env XDG_RUNTIME_DIR=/run/user/$(id -u podkit) podman ps --format '{{.Names}}'";

/// The Dockerfile of the test application: whoami, named `name`.
pub(super) fn dockerfile(name: &str) -> String {
	format!("FROM docker.io/traefik/whoami:v1.10\nENV WHOAMI_NAME={name}\n")
}

/// The test CA every node of the lab trusts; it signs Forgejo's certificate.
const CA: &str = "/etc/podkit-e2e/pebble-ca.pem";

/// The lab's Forgejo, as its administrator.
pub(super) struct Forgejo {
	http: reqwest::Client,
	pub(super) base: String,
	pub(super) token: String,
}

impl Forgejo {
	pub(super) async fn connect(ctx: &Ctx, label: &str) -> Result<Self> {
		let base = ctx
			.nodes
			.url("forgejo", 3000)?
			.replacen("http://", "https://", 1);
		let _ = cli::client();
		let http = reqwest::Client::builder()
			.add_root_certificate(reqwest::Certificate::from_pem(
				&std::fs::read(CA).with_context(|| CA.to_owned())?,
			)?)
			.build()?;
		let made = http
			.post(format!("{base}/api/v1/users/{ADMIN}/tokens"))
			.basic_auth(ADMIN, Some(PASSWORD))
			.json(&json!({"name": format!("e2e-{}-{label}", ctx.run_id), "scopes": ["all"]}))
			.timeout(Duration::from_secs(30))
			.send()
			.await
			.context("make a Forgejo token")?;
		let status = made.status();
		let body: Value = made.json().await.unwrap_or(Value::Null);
		ensure!(
			status.is_success(),
			"make a Forgejo token: {status}: {body}"
		);
		let token = body["sha1"]
			.as_str()
			.or_else(|| body["token"].as_str())
			.context("Forgejo answered no token")?
			.to_owned();
		Ok(Self { http, base, token })
	}

	/// One API call; `None` for a 404.
	async fn call(&self, method: Method, path: &str, body: Option<Value>) -> Result<Option<Value>> {
		let mut req = self
			.http
			.request(method.clone(), format!("{}/api/v1{path}", self.base))
			.header("authorization", format!("token {}", self.token))
			.timeout(Duration::from_secs(30));
		if let Some(b) = &body {
			req = req.json(b);
		}
		let r = req
			.send()
			.await
			.with_context(|| format!("{method} {path}"))?;
		let status = r.status();
		if status == StatusCode::NOT_FOUND {
			return Ok(None);
		}
		let text = r.text().await?;
		ensure!(status.is_success(), "{method} {path}: {status}: {text}");
		Ok(Some(serde_json::from_str(&text).unwrap_or(Value::Null)))
	}

	async fn must(&self, method: Method, path: &str, body: Option<Value>) -> Result<Value> {
		self.call(method.clone(), path, body)
			.await?
			.with_context(|| format!("{method} {path}: not found"))
	}

	/// A private repository of the administrator with a `main` branch; `owner/name`.
	pub(super) async fn create_repo(&self, name: &str) -> Result<String> {
		let repo = self
			.must(
				Method::POST,
				"/user/repos",
				Some(json!({
					"name": name, "private": true, "auto_init": true, "default_branch": "main",
				})),
			)
			.await?;
		Ok(repo["full_name"]
			.as_str()
			.context("the repository has no name")?
			.to_owned())
	}

	/// Writes `path` on `branch` in one commit; the commit's id.
	pub(super) async fn commit(
		&self,
		repo: &str,
		branch: &str,
		path: &str,
		text: &str,
	) -> Result<String> {
		let existing = self
			.call(
				Method::GET,
				&format!("/repos/{repo}/contents/{path}?ref={branch}"),
				None,
			)
			.await?;
		let mut body = json!({
			"branch": branch,
			"message": format!("set {path}"),
			"content": STANDARD.encode(text),
		});
		let method = match existing {
			Some(file) => {
				body["sha"] = file["sha"].clone();
				Method::PUT
			}
			None => Method::POST,
		};
		let done = self
			.must(
				method,
				&format!("/repos/{repo}/contents/{path}"),
				Some(body),
			)
			.await?;
		Ok(done["commit"]["sha"]
			.as_str()
			.context("the commit has no id")?
			.to_owned())
	}

	async fn branch(&self, repo: &str, name: &str, from: &str) -> Result<()> {
		self.must(
			Method::POST,
			&format!("/repos/{repo}/branches"),
			Some(json!({"new_branch_name": name, "old_branch_name": from})),
		)
		.await
		.map(|_| ())
	}

	async fn open_pull(&self, repo: &str, head: &str) -> Result<i64> {
		let pull = self
			.must(
				Method::POST,
				&format!("/repos/{repo}/pulls"),
				Some(json!({"title": "e2e preview", "head": head, "base": "main"})),
			)
			.await?;
		pull["number"]
			.as_i64()
			.context("the pull request has no number")
	}

	async fn close_pull(&self, repo: &str, number: i64) -> Result<()> {
		self.must(
			Method::PATCH,
			&format!("/repos/{repo}/pulls/{number}"),
			Some(json!({"state": "closed"})),
		)
		.await
		.map(|_| ())
	}

	/// The texts of the comments of a pull request, oldest first.
	async fn comments(&self, repo: &str, number: i64) -> Result<Vec<String>> {
		let list = self
			.must(
				Method::GET,
				&format!("/repos/{repo}/issues/{number}/comments"),
				None,
			)
			.await?;
		Ok(list
			.as_array()
			.map(|l| {
				l.iter()
					.filter_map(|c| c["body"].as_str().map(str::to_owned))
					.collect()
			})
			.unwrap_or_default())
	}

	pub(super) async fn delete_repo(&self, repo: &str) -> Result<()> {
		self.must(Method::DELETE, &format!("/repos/{repo}"), None)
			.await
			.map(|_| ())
	}
}

/// What a scenario starts from: a repository whose `main` holds the test Dockerfile, connected
/// as a provider, and an application that clones it. The application is not deployed.
struct Setup {
	forgejo: Forgejo,
	repo: String,
	first: String,
	provider: String,
	app: Deployed,
}

async fn set_up(ctx: &Ctx, label: &str) -> Result<Setup> {
	let server = local_server(ctx, 180).await?;
	let forgejo = Forgejo::connect(ctx, label).await?;
	let repo = forgejo
		.create_repo(&format!("{label}-{}", ctx.run_id))
		.await?;
	let first = forgejo
		.commit(&repo, "main", "Dockerfile", &dockerfile("first"))
		.await?;

	let provider = ctx
		.post(
			&ctx.team_path("/git-providers"),
			&json!({
				"kind": "gitea", "name": format!("e2e {label} {}", ctx.run_id),
				"base_url": forgejo.base, "token": forgejo.token,
			}),
		)
		.await
		.context("connect Forgejo as a git provider")?["id"]
		.to_string();

	let slug = format!("e2e-{}-{label}", ctx.run_id);
	let project = ctx
		.post(
			&ctx.team_path("/projects"),
			&json!({"name": format!("E2E {label}"), "slug": slug}),
		)
		.await?["id"]
		.to_string();
	let created = ctx
		.post(
			&ctx.team_path(&format!("/projects/{project}/applications")),
			&json!({
				"name": format!("E2E {label}"), "slug": slug, "server_id": server["id"],
				"git_provider_id": provider.parse::<i64>()?, "git_repo": repo,
				"git_ref": "main", "container_port": 80,
			}),
		)
		.await
		.context("create the application from the repository")?;
	ensure!(
		created["notice"].is_null(),
		"the push webhook was not made: {}",
		created["notice"]
	);
	let app = Deployed {
		project,
		app: created["id"].to_string(),
		url: created["url"]
			.as_str()
			.context("the application has no url")?
			.to_owned(),
	};
	Ok(Setup {
		forgejo,
		repo,
		first,
		provider,
		app,
	})
}

impl Setup {
	/// Delete the application, the provider and the repository.
	async fn tear_down(&self, ctx: &Ctx) -> Result<()> {
		self.app.delete(ctx).await?;
		ctx.delete(&ctx.team_path(&format!("/git-providers/{}", self.provider)))
			.await
			.context("delete the provider")?;
		self.forgejo.delete_repo(&self.repo).await
	}
}

/// What the "Recent pushes" card of an application's Git page says, as text: tags dropped,
/// whitespace squeezed. Empty when no push reached the application; a push that no rule
/// deploys leaves no row.
fn recent_pushes(html: &str) -> Result<String> {
	// The card ends with its table; what follows is the page's own dialogs.
	let start = html.find("Recent pushes").unwrap_or(0);
	let end = html[start..]
		.find("</table>")
		.map_or(html.len(), |at| start + at);
	let mut out = String::new();
	let mut in_tag = false;
	for c in html[..end].chars() {
		match c {
			'<' => in_tag = true,
			'>' => {
				in_tag = false;
				out.push(' ');
			}
			c if !in_tag => out.push(c),
			_ => {}
		}
	}
	let text = out.split_whitespace().collect::<Vec<_>>().join(" ");
	let (_, after) = text
		.split_once("Recent pushes What became of the latest pushes to this repository.")
		.with_context(|| format!("the Git page has no card of recent pushes: {text}"))?;
	let card = after.trim();
	Ok(if card.starts_with("No pushes yet") {
		String::new()
	} else {
		card.to_owned()
	})
}

/// Containers the server runs for applications of podkit, except those of application `except`.
async fn app_containers(ctx: &Ctx, except: &str) -> Result<usize> {
	let own = format!("podkit-app-{except}-");
	let out = ctx.nodes.ssh("server", PODMAN_PS).await?;
	Ok(out
		.lines()
		.filter(|n| n.starts_with("podkit-app-") && !n.starts_with(&own))
		.count())
}

/// A push to the branch the application follows deploys it, and the deployment is the pushed
/// commit.
pub async fn autodeploy(ctx: &Ctx) -> Result<()> {
	let s = set_up(ctx, "autodeploy").await?;
	let base = ctx.nodes.url("server", 80)?;

	s.app.deploy(ctx).await?;
	let seen = s.app.deployments(ctx).await?;
	ensure!(
		seen.iter().any(|d| d["commit_sha"] == s.first.as_str()),
		"the first deployment is not of the repository's commit {}: {seen:?}",
		s.first
	);
	expect_page(&base, s.app.host(), "Name: first", 60).await?;

	let known: Vec<Value> = seen.iter().map(|d| d["id"].clone()).collect();
	let pushed = s
		.forgejo
		.commit(&s.repo, "main", "Dockerfile", &dockerfile("second"))
		.await?;
	until("a deployment of the pushed commit runs", 600, || async {
		for d in s.app.deployments(ctx).await? {
			if known.contains(&d["id"]) {
				continue;
			}
			match d["status"].as_str() {
				Some("running") if d["commit_sha"] == pushed.as_str() => return Ok(Some(())),
				Some(st @ ("failed" | "crashed" | "cancelled")) => {
					bail!(
						"the deployment the push started {st}: {}",
						d["error_message"]
					)
				}
				_ => {}
			}
		}
		Ok(None)
	})
	.await?;
	expect_page(&base, s.app.host(), "Name: second", 60).await?;

	s.tear_down(ctx).await
}

/// What the application itself deployed while its pull request got a preview.
async fn only_main_deployed_the_app(
	ctx: &Ctx,
	s: &Setup,
	session: &Session,
	page: &str,
) -> Result<()> {
	// Forgejo hands a push on to its webhooks from a queue, so the setup commit to `main`, made
	// before the application's webhook existed, can still reach it and deploy the application
	// once (#487). That is a push to the followed branch and a correct deploy. What must never
	// happen is a deploy that comes from the pull request's branch: it would put the
	// proposed change in production.
	let rows = recent_pushes(&session.get(page).await?)?;
	ensure!(
		!rows.split_whitespace().any(|w| w == "preview"),
		"the pull request's branch was handled as a push to deploy: {rows}"
	);
	for d in s.app.deployments(ctx).await? {
		ensure!(
			d["commit_sha"] == s.first.as_str(),
			"the application itself deployed {}, which is not the commit of `main` ({}): {d}",
			d["commit_sha"],
			s.first
		);
	}
	Ok(())
}

/// A pull request gets a preview that serves its head, and closing the pull request takes the
/// preview, its environment and its container away.
pub async fn previews(ctx: &Ctx) -> Result<()> {
	let s = set_up(ctx, "previews").await?;
	let base = ctx.nodes.url("server", 80)?;
	ensure!(
		app_containers(ctx, &s.app.app).await? == 0,
		"an application container of another application already runs on the server"
	);
	let environments = ctx.team_path(&format!("/projects/{}/environments", s.app.project));
	let before = ctx.get(&environments).await?.as_array().map_or(0, Vec::len);

	let session = Session::open(ctx).await?;
	let page = format!(
		"/teams/{}/projects/{}/apps/{}/git",
		ctx.team, s.app.project, s.app.app
	);
	let saved = session
		.post(
			&page,
			&json!({
				"ad_enabled": true, "pv_enabled": true, "pv_command": "", "pv_max": 3,
				"pv_ttl": 7, "pv_mem": "", "pv_cpu": "", "pv_fork": false,
			}),
		)
		.await?;
	ensure!(
		saved.contains("Saved"),
		"previews were not turned on: {saved}"
	);

	s.forgejo.branch(&s.repo, "preview", "main").await?;
	s.forgejo
		.commit(&s.repo, "preview", "Dockerfile", &dockerfile("preview"))
		.await?;
	let number = s.forgejo.open_pull(&s.repo, "preview").await?;

	let url = until(
		"the pull request says its preview is ready",
		600,
		|| async {
			for body in s.forgejo.comments(&s.repo, number).await? {
				if body.contains("**Failed**") {
					bail!("the preview failed: {body}");
				}
				if let Some((_, rest)) = body.split_once("**Ready:** ") {
					return Ok(rest.split_whitespace().next().map(str::to_owned));
				}
			}
			Ok(None)
		},
	)
	.await?;
	let host = url
		.split_once("://")
		.map_or(url.as_str(), |(_, rest)| rest)
		.split(['/', ':'])
		.next()
		.unwrap_or_default();
	expect_page(&base, host, "Name: preview", 60).await?;
	let grown = ctx.get(&environments).await?.as_array().map_or(0, Vec::len);
	ensure!(
		grown == before + 1,
		"the preview made {} environments, not one",
		grown.saturating_sub(before)
	);
	ensure!(
		app_containers(ctx, &s.app.app).await? == 1,
		"the server does not run exactly the preview's container besides the application's own"
	);
	only_main_deployed_the_app(ctx, &s, &session, &page).await?;

	s.forgejo.close_pull(&s.repo, number).await?;
	until("the preview's environment is removed", 300, || async {
		let now = ctx.get(&environments).await?.as_array().map_or(0, Vec::len);
		Ok((now == before).then_some(()))
	})
	.await?;
	until("the preview's container is gone", 120, || async {
		Ok((app_containers(ctx, &s.app.app).await? == 0).then_some(()))
	})
	.await?;
	let left = cli::client()
		.get(format!("{base}/"))
		.header("host", host)
		.timeout(Duration::from_secs(10))
		.send()
		.await;
	if let Ok(r) = left {
		let status = r.status();
		let body = r.text().await.unwrap_or_default();
		ensure!(
			!(status.is_success() && body.contains("Name: preview")),
			"the removed preview's address still serves its page"
		);
	}

	s.tear_down(ctx).await
}

#[cfg(test)]
mod tests {
	use super::recent_pushes;

	const HEAD: &str =
		"<h3>Recent pushes</h3><p>What became of the latest pushes to this repository.</p>";

	#[test]
	fn recent_pushes_are_the_rows_of_the_card() {
		let html = format!(
			"{HEAD}<table><caption>Recent pushes</caption><tr><th>Commit</th><th>Branch</th>\
			<th>Result</th><th>When</th></tr>\
			<tr><td>ac8302f</td><td>set Dockerfile</td><td>main</td><td>Deployed</td></tr></table>\
			<dialog>Delete the preview</dialog>"
		);
		assert_eq!(
			recent_pushes(&html).unwrap(),
			"Recent pushes Commit Branch Result When ac8302f set Dockerfile main Deployed"
		);
	}

	#[test]
	fn a_page_without_pushes_has_none_and_a_page_without_the_card_is_an_error() {
		let empty = format!(
			"{HEAD}<p>No pushes yet</p><p>Pushes that reach this application show up here.</p>\
			<dialog>Delete the preview</dialog>"
		);
		assert_eq!(recent_pushes(&empty).unwrap(), "");
		assert!(recent_pushes("<p>nothing</p>").is_err());
	}
}
