//! Bitbucket Cloud client: an API token or a workspace or repository access token, sent as a
//! bearer token, against `https://api.bitbucket.org/2.0`, for the repositories of one
//! workspace. Clones use the static user name `x-token-auth` with the token.
//!
//! Each shape is the documented one (<https://developer.atlassian.com/cloud/bitbucket/rest/>):
//! - repositories: `GET /repositories/{workspace}` (`q`, `sort`, `pagelen`, `page`; `next` names
//!   the following page), `GET /repositories/{workspace}/{repo}` (`mainbranch`),
//!   `GET /repositories/{workspace}/{repo}/refs/branches`;
//! - webhooks: `POST /repositories/{workspace}/{repo}/hooks` (`url`, `secret`, `events`; the
//!   answer's `uuid` has braces) and `DELETE …/hooks/{uuid}`; deliveries carry `X-Event-Key`,
//!   `X-Request-UUID` and `X-Hub-Signature: sha256=…` (`webhooks`);
//! - commit statuses: `GET …/commit/{sha}/statuses` (`state` is `SUCCESSFUL`, `FAILED`,
//!   `INPROGRESS` or `STOPPED`) and `POST …/commit/{sha}/statuses/build` (`key`, `state`,
//!   `name`, `description` and a required `url`);
//! - changed files: `GET …/diffstat/{spec}`, where `a..b` is the changes of `a` against `b`, the
//!   opposite order of `git diff`;
//! - pull requests: `GET …/pullrequests/{id}`, comments `POST …/pullrequests/{id}/comments` and
//!   `PUT …/comments/{id}` with `{"content": {"raw": …}}`, and
//!   `GET …/permissions-config/users/{user}` for who may write.
//!
//! A pull request's commit hash is 12 characters in the API and in webhooks; [`full_sha`] asks
//! for the whole one.

use reqwest::RequestBuilder;
use serde::Deserialize;
use serde_json::json;

use super::Credentials;
use super::api::{
	Identity, PAGE_SIZE, Repo, RepoPage, StatusPost, StatusState, Target, checked_sha, dedup,
	is_own_context, is_zero_sha, json as read_json, segment, send, short_description, valid_repo,
	with_json, with_query, wrong_credentials,
};
use super::github::default_first;
use super::pulls::PullRequest;
use crate::autodeploy::rules::{Check, Ci, combine};
use crate::error::ServerError;

/// The user name Bitbucket takes with a token in a clone URL.
pub(super) const CLONE_USER: &str = "x-token-auth";

/// Bitbucket Cloud's web address, where the API is at `api.bitbucket.org`.
pub(super) const CLOUD: &str = "https://bitbucket.org";

/// The API root for a provider at `base_url`: Bitbucket Cloud's, or `{base_url}/2.0` for any
/// other address (a proxy in front of it, or a test server).
fn api(base_url: &str) -> String {
	if base_url == CLOUD {
		"https://api.bitbucket.org/2.0".to_owned()
	} else {
		format!("{base_url}/2.0")
	}
}

fn credentials<'a>(t: &'a Target<'_>) -> Result<(&'a str, &'a str), ServerError> {
	match t.credentials {
		Credentials::Bitbucket { token, workspace } => Ok((token, workspace)),
		_ => Err(wrong_credentials()),
	}
}

pub(super) fn req(
	t: &Target<'_>,
	method: reqwest::Method,
	path: &str,
) -> Result<RequestBuilder, ServerError> {
	let (token, _) = credentials(t)?;
	Ok(t.http
		.request(method, format!("{}{path}", api(t.base_url)))
		.bearer_auth(token)
		.header("user-agent", "podkit"))
}

pub(super) fn checked(repo: &str) -> Result<&str, ServerError> {
	if valid_repo(repo) && repo.split('/').count() == 2 {
		Ok(repo)
	} else {
		Err(ServerError::Validation(
			"That repository name is not valid.".to_owned(),
		))
	}
}

/// Whether a refusal says the thing is not there or not ours to see.
fn denied(e: &ServerError) -> bool {
	matches!(e, ServerError::GitProvider(m) if m.contains("answered 404") || m.contains("HTTP 403"))
}

#[derive(Deserialize)]
struct Page<T> {
	#[serde(default = "Vec::new")]
	values: Vec<T>,
	#[serde(default)]
	next: Option<String>,
}

#[derive(Deserialize)]
struct RepoRow {
	full_name: String,
	#[serde(default = "yes")]
	is_private: bool,
	#[serde(default)]
	mainbranch: Option<Named>,
}

fn yes() -> bool {
	true
}

#[derive(Deserialize)]
struct Named {
	#[serde(default)]
	name: String,
}

pub(super) async fn test(t: &Target<'_>) -> Result<Identity, ServerError> {
	let (_, workspace) = credentials(t)?;
	let workspace = checked_workspace(workspace)?;
	let page: Page<RepoRow> = read_json(
		send(
			req(
				t,
				reqwest::Method::GET,
				&with_query(&format!("/repositories/{workspace}"), &[("pagelen", "1")]),
			)?,
			t.base_url,
			"read the workspace",
		)
		.await?,
		t.base_url,
	)
	.await?;
	Ok(Identity {
		login: workspace.to_owned(),
		detail: if page.values.is_empty() {
			format!("Reached the workspace {workspace}, which shows no repository to this token.")
		} else {
			format!("Reached the workspace {workspace}.")
		},
	})
}

/// A workspace id is its slug: letters, digits, `-`, `_` and `.`.
pub fn checked_workspace(workspace: &str) -> Result<&str, ServerError> {
	let ok = !workspace.is_empty()
		&& workspace.len() <= 100
		&& !workspace.starts_with(['-', '.'])
		&& workspace
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
	if ok {
		Ok(workspace)
	} else {
		Err(ServerError::Validation(
			"The workspace is its short name in Bitbucket's address, like acme in bitbucket.org/acme."
				.to_owned(),
		))
	}
}

pub(super) async fn repos(t: &Target<'_>, query: &str, page: u32) -> Result<RepoPage, ServerError> {
	let (_, workspace) = credentials(t)?;
	let workspace = checked_workspace(workspace)?;
	let (pagelen, page) = (PAGE_SIZE.to_string(), page.to_string());
	// BBQL: a quote or backslash in the search would end the string.
	let needle: String = query
		.trim()
		.chars()
		.filter(|c| !matches!(c, '"' | '\\') && !c.is_control())
		.collect();
	let filter = format!("name ~ \"{needle}\"");
	let mut params = vec![
		("sort", "-updated_on"),
		("pagelen", pagelen.as_str()),
		("page", page.as_str()),
	];
	if !needle.is_empty() {
		params.push(("q", filter.as_str()));
	}
	let r = req(
		t,
		reqwest::Method::GET,
		&with_query(&format!("/repositories/{workspace}"), &params),
	)?;
	let rows: Page<RepoRow> = read_json(
		send(r, t.base_url, "list the repositories").await?,
		t.base_url,
	)
	.await?;
	let next_page = rows
		.next
		.is_some()
		.then(|| page.parse::<u32>().unwrap_or(1) + 1);
	Ok(RepoPage {
		repos: rows
			.values
			.into_iter()
			.map(|r| Repo {
				full_name: r.full_name,
				default_branch: r
					.mainbranch
					.map(|b| b.name)
					.filter(|b| !b.is_empty())
					.unwrap_or_else(|| "main".to_owned()),
				private: r.is_private,
			})
			.collect(),
		next_page,
	})
}

pub(super) async fn branches(t: &Target<'_>, repo: &str) -> Result<Vec<String>, ServerError> {
	let repo = checked(repo)?;
	let info: RepoRow = read_json(
		send(
			req(t, reqwest::Method::GET, &format!("/repositories/{repo}"))?,
			t.base_url,
			"read the repository",
		)
		.await?,
		t.base_url,
	)
	.await?;
	let mut names = Vec::new();
	for page in 1..=10 {
		let r = req(
			t,
			reqwest::Method::GET,
			&with_query(
				&format!("/repositories/{repo}/refs/branches"),
				&[("pagelen", "100"), ("page", &page.to_string())],
			),
		)?;
		let batch: Page<Named> =
			read_json(send(r, t.base_url, "list the branches").await?, t.base_url).await?;
		names.extend(batch.values.into_iter().map(|b| b.name));
		if batch.next.is_none() {
			break;
		}
	}
	Ok(default_first(
		names,
		info.mainbranch.as_ref().map(|b| b.name.as_str()),
	))
}

/// What a webhook of an application listens to: pushes (branches and tags), pull request
/// changes and comments.
const EVENTS: [&str; 6] = [
	"repo:push",
	"pullrequest:created",
	"pullrequest:updated",
	"pullrequest:fulfilled",
	"pullrequest:rejected",
	"pullrequest:comment_created",
];

#[derive(Deserialize)]
struct Hook {
	uuid: String,
}

pub(super) async fn create_hook(
	t: &Target<'_>,
	repo: &str,
	url: &str,
	secret: &str,
) -> Result<String, ServerError> {
	let repo = checked(repo)?;
	let r = with_json(
		req(
			t,
			reqwest::Method::POST,
			&format!("/repositories/{repo}/hooks"),
		)?,
		&json!({
			"description": "podkit",
			"url": url,
			"active": true,
			"secret": secret,
			"skip_cert_verification": false,
			"events": EVENTS,
		}),
	);
	let hook: Hook =
		read_json(send(r, t.base_url, "create the webhook").await?, t.base_url).await?;
	Ok(hook.uuid)
}

pub(super) async fn delete_hook(t: &Target<'_>, repo: &str, hook: &str) -> Result<(), ServerError> {
	let repo = checked(repo)?;
	let uuid = hook.trim_matches(['{', '}']);
	if uuid.is_empty() || !uuid.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
		return Ok(());
	}
	let r = req(
		t,
		reqwest::Method::DELETE,
		&format!(
			"/repositories/{repo}/hooks/{}",
			segment(&format!("{{{uuid}}}"))
		),
	)?;
	send(r, t.base_url, "delete the webhook").await?;
	Ok(())
}

// ---- checks, changed files, statuses ------------------------------------------------------

#[derive(Deserialize)]
struct Status {
	#[serde(default)]
	state: String,
	#[serde(default)]
	key: String,
	#[serde(default)]
	name: String,
}

/// The key a commit status of `context` is posted under: `podkit/deploy` is `podkit-deploy`.
fn status_key(context: &str) -> String {
	context.replace('/', "-")
}

fn status_check(state: &str) -> Check {
	match state {
		"SUCCESSFUL" => Check::Ok,
		"INPROGRESS" => Check::Running,
		// FAILED, STOPPED
		_ => Check::Failed,
	}
}

pub(super) async fn ci(t: &Target<'_>, repo: &str, sha: &str) -> Result<Ci, ServerError> {
	let repo = checked(repo)?;
	let sha = checked_sha(sha)?;
	let req = req(
		t,
		reqwest::Method::GET,
		&with_query(
			&format!("/repositories/{repo}/commit/{sha}/statuses"),
			&[("pagelen", "100")],
		),
	)?;
	let rows: Page<Status> = read_json(
		send(req, t.base_url, "read the commit statuses").await?,
		t.base_url,
	)
	.await?;
	let checks: Vec<(String, Check)> = rows
		.values
		.into_iter()
		.filter(|s| {
			!(is_own_context(&s.name)
				|| [super::api::STATUS_CONTEXT, super::api::PREVIEW_CONTEXT]
					.iter()
					.any(|c| status_key(c) == s.key))
		})
		.map(|s| {
			let name = if s.name.is_empty() { s.key } else { s.name };
			(name, status_check(&s.state))
		})
		.collect();
	Ok(combine(&checks))
}

#[derive(Deserialize)]
struct Diffstat {
	#[serde(default)]
	new: Option<Path>,
	#[serde(default)]
	old: Option<Path>,
}

#[derive(Deserialize)]
struct Path {
	#[serde(default)]
	path: String,
}

async fn diffstat(
	t: &Target<'_>,
	repo: &str,
	spec: &str,
	files: &mut Vec<String>,
) -> Result<(), ServerError> {
	for page in 1..=10 {
		let r = req(
			t,
			reqwest::Method::GET,
			&with_query(
				&format!("/repositories/{repo}/diffstat/{spec}"),
				&[
					("pagelen", "500"),
					("page", &page.to_string()),
					("topic", "false"),
				],
			),
		)?;
		let batch: Page<Diffstat> = read_json(
			send(r, t.base_url, "read the changed files").await?,
			t.base_url,
		)
		.await?;
		for d in batch.values {
			// A renamed or removed file counts under both of its names.
			files.extend(d.new.into_iter().chain(d.old).map(|p| p.path));
		}
		if batch.next.is_none() {
			break;
		}
	}
	Ok(())
}

/// With `before` the range is `after..before` (Bitbucket's order is the opposite of
/// `git diff`'s); a push that made its ref has none, so each of its commits is read, at most 20.
pub(super) async fn changed_files(
	t: &Target<'_>,
	repo: &str,
	before: Option<&str>,
	after: &str,
	commits: &[String],
) -> Result<Vec<String>, ServerError> {
	let repo = checked(repo)?;
	let after = checked_sha(after)?;
	let mut files = Vec::new();
	if let Some(before) = before.filter(|b| !is_zero_sha(b)) {
		diffstat(
			t,
			repo,
			&format!("{after}..{}", checked_sha(before)?),
			&mut files,
		)
		.await?;
	} else {
		let mut ids: Vec<&str> = commits.iter().map(String::as_str).take(20).collect();
		if ids.is_empty() {
			ids.push(after);
		}
		for id in ids {
			diffstat(t, repo, checked_sha(id)?, &mut files).await?;
		}
	}
	Ok(dedup(files))
}

pub(super) async fn post_status(
	t: &Target<'_>,
	repo: &str,
	sha: &str,
	post: &StatusPost<'_>,
) -> Result<(), ServerError> {
	let repo = checked(repo)?;
	let sha = checked_sha(sha)?;
	let req = req(
		t,
		reqwest::Method::POST,
		&format!("/repositories/{repo}/commit/{sha}/statuses/build"),
	)?;
	let state = match post.state {
		StatusState::Pending => "INPROGRESS",
		StatusState::Success => "SUCCESSFUL",
		StatusState::Failure => "FAILED",
		StatusState::Cancelled => "STOPPED",
	};
	let body = json!({
		"key": status_key(post.context),
		"name": post.context,
		"state": state,
		"description": short_description(post.description),
		// Required by Bitbucket: the repository when podkit has no address to give.
		"url": post.link.map_or_else(|| format!("{}/{repo}", t.base_url), str::to_owned),
	});
	send(with_json(req, &body), t.base_url, "post the commit status").await?;
	Ok(())
}

// ---- pull requests ------------------------------------------------------------------------

#[derive(Deserialize)]
struct Side {
	#[serde(default)]
	branch: Option<Named>,
	#[serde(default)]
	commit: Option<Hash>,
	#[serde(default)]
	repository: Option<FullName>,
}

#[derive(Deserialize)]
struct Hash {
	#[serde(default)]
	hash: String,
}

#[derive(Deserialize)]
struct FullName {
	#[serde(default)]
	full_name: String,
}

#[derive(Deserialize)]
struct Pull {
	id: i64,
	#[serde(default)]
	title: String,
	#[serde(default)]
	state: String,
	source: Side,
	destination: Side,
}

/// The whole hash of a commit that may be given shorter. Anything else is returned as it is.
pub(super) async fn full_sha(t: &Target<'_>, repo: &str, sha: &str) -> Result<String, ServerError> {
	if sha.len() >= 40 {
		return Ok(sha.to_owned());
	}
	let repo = checked(repo)?;
	let sha = checked_sha(sha)?;
	let found: Hash = read_json(
		send(
			req(
				t,
				reqwest::Method::GET,
				&format!("/repositories/{repo}/commit/{sha}"),
			)?,
			t.base_url,
			"read the commit",
		)
		.await?,
		t.base_url,
	)
	.await?;
	Ok(found.hash)
}

pub(super) async fn pull_request(
	t: &Target<'_>,
	repo: &str,
	number: i64,
) -> Result<PullRequest, ServerError> {
	let repo = checked(repo)?;
	let pull: Pull = read_json(
		send(
			req(
				t,
				reqwest::Method::GET,
				&format!("/repositories/{repo}/pullrequests/{number}"),
			)?,
			t.base_url,
			"read the pull request",
		)
		.await?,
		t.base_url,
	)
	.await?;
	let hash = pull
		.source
		.commit
		.map(|c| c.hash)
		.filter(|h| !h.is_empty())
		.unwrap_or_default();
	let head_sha = if hash.is_empty() {
		hash
	} else {
		full_sha(t, repo, &hash).await?
	};
	Ok(PullRequest {
		number: pull.id,
		title: pull.title,
		open: pull.state == "OPEN",
		merged: pull.state == "MERGED",
		head_sha,
		head_ref: pull.source.branch.map(|b| b.name).unwrap_or_default(),
		head_repo: pull
			.source
			.repository
			.map(|r| r.full_name)
			.unwrap_or_default(),
		base_ref: pull.destination.branch.map(|b| b.name).unwrap_or_default(),
		base_repo: pull
			.destination
			.repository
			.map_or_else(|| repo.to_owned(), |r| r.full_name),
	})
}

#[derive(Deserialize)]
struct Permission {
	#[serde(default)]
	permission: String,
}

/// Whether `user` (an account id, or a uuid in braces) may write to `repo`. Reading permissions
/// takes admin rights on the repository: when the token has none, nobody can be vouched for.
pub(super) async fn can_write(t: &Target<'_>, repo: &str, user: &str) -> Result<bool, ServerError> {
	let repo = checked(repo)?;
	if user.is_empty()
		|| user.len() > 100
		|| !user
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'-' | b'_' | b'{' | b'}'))
	{
		return Err(ServerError::Validation(
			"That user name is not valid.".to_owned(),
		));
	}
	let r = req(
		t,
		reqwest::Method::GET,
		&format!(
			"/repositories/{repo}/permissions-config/users/{}",
			segment(user)
		),
	)?;
	match send(r, t.base_url, "read the commenter's permission").await {
		Ok(res) => {
			let p: Permission = read_json(res, t.base_url).await?;
			Ok(matches!(p.permission.as_str(), "admin" | "write"))
		}
		Err(e) if denied(&e) => Ok(false),
		Err(e) => Err(e),
	}
}

#[derive(Deserialize)]
struct Made {
	id: i64,
}

pub(super) async fn make_comment(
	t: &Target<'_>,
	repo: &str,
	number: i64,
	body: &str,
) -> Result<String, ServerError> {
	let repo = checked(repo)?;
	let r = req(
		t,
		reqwest::Method::POST,
		&format!("/repositories/{repo}/pullrequests/{number}/comments"),
	)?;
	let made: Made = read_json(
		send(
			with_json(r, &json!({ "content": { "raw": body } })),
			t.base_url,
			"comment on the pull request",
		)
		.await?,
		t.base_url,
	)
	.await?;
	Ok(made.id.to_string())
}

pub(super) async fn edit_comment(
	t: &Target<'_>,
	repo: &str,
	number: i64,
	id: &str,
	body: &str,
) -> Result<(), ServerError> {
	let repo = checked(repo)?;
	let r = req(
		t,
		reqwest::Method::PUT,
		&format!("/repositories/{repo}/pullrequests/{number}/comments/{id}"),
	)?;
	send(
		with_json(r, &json!({ "content": { "raw": body } })),
		t.base_url,
		"edit the comment",
	)
	.await?;
	Ok(())
}
