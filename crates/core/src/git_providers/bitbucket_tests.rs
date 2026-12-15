//! Bitbucket Cloud against a stub of its 2.0 API: connecting, listing, cloning, the webhook an
//! application gets, what a push does, commit checks, changed files, statuses, and pull
//! requests. The previews lifecycle is in `previews::tests`.
//!
//! `cargo test -p podkit-core -- bitbucket`

use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::api::{StatusPost, StatusState};
use super::service;
use super::stubs::{self, BITBUCKET_TOKEN, BITBUCKET_WORKSPACE};
use super::tests::{
	Headers, bitbucket_provider, create_app, post_raw, project_and_server, sign, world,
};
use crate::autodeploy::rules::Ci;
use crate::ids::{GitProviderId, UserId};
use crate::tests::{call, count, user_id, user_with_team};

fn url(team: i64) -> String {
	format!("/api/v1/teams/{team}/git-providers")
}

const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn bitbucket_connects_lists_pages_and_never_returns_its_token(db: PgPool) {
	let bb = stubs::bitbucket().await;
	let (_, app) = world(db.clone(), false).await;
	let (token, team) = user_with_team(&app, "alice").await;
	let t = Some(token.as_str());
	let body = |extra: Value| {
		let mut base = json!({
			"kind": "bitbucket", "name": "bb", "base_url": bb.url,
			"token": BITBUCKET_TOKEN, "workspace": BITBUCKET_WORKSPACE,
		});
		for (k, v) in extra.as_object().unwrap() {
			base[k] = v.clone();
		}
		base
	};

	// A workspace is needed, and is a short name.
	for bad in [
		json!({ "workspace": null }),
		json!({ "workspace": "ac me" }),
		json!({ "workspace": "../x" }),
	] {
		let (s, err) = call(&app, "POST", &url(team), t, Some(body(bad.clone()))).await;
		assert_eq!(s, StatusCode::BAD_REQUEST, "{bad} {err}");
	}
	// A token the workspace does not accept, or a workspace the token cannot see, is refused
	// with the reason and nothing is stored.
	let (s, _) = call(
		&app,
		"POST",
		&url(team),
		t,
		Some(body(json!({ "token": "nope" }))),
	)
	.await;
	assert!(s.is_client_error() || s.is_server_error(), "{s}");
	let (s, _) = call(
		&app,
		"POST",
		&url(team),
		t,
		Some(body(json!({ "workspace": "other" }))),
	)
	.await;
	assert!(!s.is_success(), "{s}");
	assert_eq!(count(&db, "git_providers").await, 0);

	let (s, made) = call(&app, "POST", &url(team), t, Some(body(json!({})))).await;
	assert_eq!(s, StatusCode::CREATED, "{made}");
	assert_eq!(made["kind"], "bitbucket");
	assert!(!made.to_string().contains(BITBUCKET_TOKEN), "{made}");
	let id = made["id"].as_i64().unwrap();

	let (_, p1) = call(
		&app,
		"GET",
		&format!("{}/{id}/repos?page=1", url(team)),
		t,
		None,
	)
	.await;
	assert_eq!(p1["repos"].as_array().unwrap().len(), 20);
	assert_eq!(p1["repos"][0]["default_branch"], "master");
	assert_eq!(p1["repos"][0]["private"], true);
	assert_eq!(p1["next_page"], 2);
	let (_, p3) = call(
		&app,
		"GET",
		&format!("{}/{id}/repos?page=3", url(team)),
		t,
		None,
	)
	.await;
	assert_eq!(p3["repos"].as_array().unwrap().len(), 5);
	assert_eq!(p3["next_page"], Value::Null);
	// Searched on the server, and a quote cannot end the string it is in.
	let (_, hit) = call(
		&app,
		"GET",
		&format!("{}/{id}/repos?q=app-31", url(team)),
		t,
		None,
	)
	.await;
	assert_eq!(hit["repos"][0]["full_name"], "acme/app-31");
	let (_, _) = call(
		&app,
		"GET",
		&format!("{}/{id}/repos?q=app%22-3%5C", url(team)),
		t,
		None,
	)
	.await;
	let asked = bb.state.asked.lock().unwrap().clone();
	assert!(
		asked.iter().any(|a| a.contains(r#"name ~ \"app-3\""#)),
		"the quote and backslash were dropped: {asked:?}"
	);
	let (_, branches) = call(
		&app,
		"GET",
		&format!("{}/{id}/branches?repo=acme/app-31", url(team)),
		t,
		None,
	)
	.await;
	assert_eq!(branches, json!(["master", "feature"]));
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn bitbucket_applications_clone_with_the_token_and_get_a_webhook_they_lose_on_delete(
	db: PgPool,
) {
	let bb = stubs::bitbucket().await;
	let (st, app) = world(db.clone(), true).await;
	let (token, team) = user_with_team(&app, "alice").await;
	let alice = UserId(user_id(&db, "alice").await);
	let place = project_and_server(&app, &token, team).await;
	let provider = bitbucket_provider(&st, alice, team, &bb.url).await;

	let (s, a) = create_app(
		&app,
		&token,
		team,
		place,
		provider.id,
		"acme/app-02",
		"bb-app",
	)
	.await;
	assert_eq!(s, StatusCode::OK, "{a}");
	assert_eq!(a["repo_url"], format!("{}/acme/app-02.git", bb.url));
	assert_eq!(a["notice"], Value::Null, "the webhook was made");
	let secret = a["webhook_secret"].as_str().unwrap().to_owned();
	let id = a["id"].as_i64().unwrap();
	{
		let made = bb.state.hooks_made.lock().unwrap();
		assert_eq!(made.len(), 1);
		assert_eq!(made[0].0, "acme/app-02");
		assert_eq!(
			made[0].1["url"],
			format!("https://podkit.test/webhooks/deploy/{id}")
		);
		assert_eq!(made[0].1["secret"], secret.as_str());
		assert_eq!(
			made[0].1["events"],
			json!([
				"repo:push",
				"pullrequest:created",
				"pullrequest:updated",
				"pullrequest:fulfilled",
				"pullrequest:rejected",
				"pullrequest:comment_created"
			])
		);
	}

	// The deploy clones with the fixed user name and the stored token.
	let access = service::clone_access(&st, provider.id, "acme/app-02")
		.await
		.unwrap();
	assert_eq!(access.repo_url, format!("{}/acme/app-02.git", bb.url));
	assert_eq!(access.username.as_deref(), Some("x-token-auth"));
	assert_eq!(access.token, BITBUCKET_TOKEN);

	// Deleting the application takes the webhook down, by the uuid Bitbucket gave.
	let project = place.0;
	let (s, _) = call(
		&app,
		"DELETE",
		&format!("/api/v1/teams/{team}/projects/{project}/applications/{id}"),
		Some(token.as_str()),
		None,
	)
	.await;
	assert_eq!(s, StatusCode::OK);
	assert_eq!(
		bb.state.hooks_deleted.lock().unwrap().as_slice(),
		&[(
			"acme/app-02".to_owned(),
			"{7c1e4f6a-0000-4000-8000-000000000005}".to_owned()
		)]
	);
}

/// A `repo:push` payload moving `changes` as `(type, name, before, after)`.
fn push(changes: &[(&str, &str, Option<&str>, Option<&str>)]) -> Vec<u8> {
	let changes: Vec<Value> = changes
		.iter()
		.map(|(kind, name, old, new)| {
			json!({
				"old": old.map(|h| json!({ "type": kind, "name": name, "target": { "hash": h } })),
				"new": new.map(|h| json!({
					"type": kind, "name": name,
					"target": { "hash": h, "message": "ship it" },
				})),
				"commits": new.map(|h| vec![json!({ "hash": h })]).unwrap_or_default(),
			})
		})
		.collect();
	json!({
		"push": { "changes": changes },
		"repository": { "full_name": "acme/app-02" },
	})
	.to_string()
	.into_bytes()
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn bitbucket_push_webhook_deploys_the_followed_branch_and_nothing_else(db: PgPool) {
	let bb = stubs::bitbucket().await;
	let (st, app) = world(db.clone(), true).await;
	let (token, team) = user_with_team(&app, "alice").await;
	let alice = UserId(user_id(&db, "alice").await);
	let place = project_and_server(&app, &token, team).await;
	let provider = bitbucket_provider(&st, alice, team, &bb.url).await;
	let (_, a) = create_app(
		&app,
		&token,
		team,
		place,
		provider.id,
		"acme/app-02",
		"bb-app",
	)
	.await;
	let secret = a["webhook_secret"].as_str().unwrap().to_owned();
	let hook = format!("/webhooks/deploy/{}", a["id"]);
	let go = |event: &str, delivery: &str, signature: String, body: Vec<u8>| {
		let (app, hook) = (app.clone(), hook.clone());
		let headers: Headers = vec![
			("x-event-key", event.to_owned()),
			("x-request-uuid", delivery.to_owned()),
			("x-hub-signature", signature),
		];
		async move { post_raw(&app, &hook, &headers, &body).await }
	};

	// `main` is what the application follows. `git_ref` is `main`.
	let body = push(&[("branch", "main", Some(SHA_A), Some(SHA_B))]);
	let (s, _) = go("repo:push", "r1", "sha256=00".to_owned(), body.clone()).await;
	assert_eq!(s, StatusCode::FORBIDDEN, "a bad signature deploys nothing");
	let (s, r) = go("repo:push", "r1", sign(&secret, &body), body.clone()).await;
	assert_eq!(s, StatusCode::ACCEPTED, "{r}");
	assert_eq!(count(&db, "deployments").await, 1);
	// Redelivered: ignored.
	let (s, r) = go("repo:push", "r1", sign(&secret, &body), body.clone()).await;
	assert_eq!((s, r["ignored"].clone()), (StatusCode::OK, json!(true)));
	assert_eq!(count(&db, "deployments").await, 1);
	// Another branch, a tag nobody deploys, a removed branch: nothing.
	for (name, change) in [
		(
			"r2",
			push(&[("branch", "feature", Some(SHA_A), Some(SHA_B))]),
		),
		("r3", push(&[("tag", "v1", None, Some(SHA_B))])),
		("r4", push(&[("branch", "main", Some(SHA_B), None)])),
	] {
		let (s, r) = go("repo:push", name, sign(&secret, &change), change).await;
		assert_eq!(
			(s, r["ignored"].clone()),
			(StatusCode::OK, json!(true)),
			"{name}"
		);
	}
	assert_eq!(count(&db, "deployments").await, 1);
	// One delivery that moves several branches deploys the one that is followed.
	let both = push(&[
		("branch", "feature", Some(SHA_A), Some(SHA_B)),
		("branch", "main", Some(SHA_A), Some(SHA_B)),
	]);
	let (s, r) = go("repo:push", "r5", sign(&secret, &both), both).await;
	assert_eq!(s, StatusCode::ACCEPTED, "{r}");
	assert_eq!(count(&db, "deployments").await, 2);
	// Other events are not pushes.
	let (s, r) = go("repo:fork", "r6", sign(&secret, &body), body.clone()).await;
	assert_eq!((s, r["ignored"].clone()), (StatusCode::OK, json!(true)));
	assert_eq!(count(&db, "deployments").await, 2);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn bitbucket_checks_changed_files_and_statuses_use_its_shapes(db: PgPool) {
	let bb = stubs::bitbucket().await;
	let (st, app) = world(db.clone(), false).await;
	let (_, team) = user_with_team(&app, "alice").await;
	let alice = UserId(user_id(&db, "alice").await);
	let provider = bitbucket_provider(&st, alice, team, &bb.url).await;
	let id: GitProviderId = provider.id;
	let repo = "acme/app-02";

	// Checks: statuses add up, and podkit's own are left out.
	assert_eq!(
		service::ci(&st, id, repo, SHA_A).await.unwrap(),
		Ci::NoChecks
	);
	*bb.state.commits.checks.lock().unwrap() = Some(json!({ "values": [
		{ "key": "lint", "name": "lint", "state": "SUCCESSFUL" },
		{ "key": "podkit-deploy", "name": "podkit/deploy", "state": "FAILED" },
	]}));
	assert_eq!(service::ci(&st, id, repo, SHA_A).await.unwrap(), Ci::Pass);
	*bb.state.commits.checks.lock().unwrap() = Some(json!({ "values": [
		{ "key": "lint", "name": "lint", "state": "SUCCESSFUL" },
		{ "key": "tests", "name": "unit tests", "state": "INPROGRESS" },
	]}));
	assert_eq!(
		service::ci(&st, id, repo, SHA_A).await.unwrap(),
		Ci::Pending
	);
	*bb.state.commits.checks.lock().unwrap() = Some(json!({ "values": [
		{ "key": "tests", "name": "unit tests", "state": "FAILED" },
	]}));
	assert!(
		matches!(service::ci(&st, id, repo, SHA_A).await.unwrap(), Ci::Fail(m) if m.contains("unit tests"))
	);
	assert!(service::ci(&st, id, repo, "not-a-sha").await.is_err());

	// Changed files: a range is `after..before`, Bitbucket's order; a new branch reads its commits.
	*bb.state.commits.files.lock().unwrap() = vec!["src/a.rs".to_owned(), "README.md".to_owned()];
	let files = service::changed_files(&st, id, repo, Some(SHA_A), SHA_B, &[])
		.await
		.unwrap();
	assert_eq!(files, ["src/a.rs", "README.md"]);
	let zeros = "0".repeat(40);
	service::changed_files(
		&st,
		id,
		repo,
		Some(&zeros),
		SHA_B,
		&[SHA_A.to_owned(), SHA_B.to_owned()],
	)
	.await
	.unwrap();
	assert_eq!(
		bb.state.commits.file_reads.lock().unwrap().as_slice(),
		&[
			format!("{SHA_B}..{SHA_A}"),
			SHA_A.to_owned(),
			SHA_B.to_owned()
		]
	);

	// Statuses: the key has no slash, the name is the context, and a link is required.
	let post = |state, link| {
		let st = st.clone();
		async move {
			service::post_status(
				&st,
				id,
				repo,
				SHA_A,
				&StatusPost {
					context: "podkit/deploy",
					state,
					description: "Deploying",
					link,
				},
			)
			.await
			.unwrap();
		}
	};
	post(StatusState::Pending, None).await;
	post(StatusState::Cancelled, Some("https://podkit.test/d/1")).await;
	let posted = bb.state.commits.posted.lock().unwrap().clone();
	assert_eq!(posted[0].0, format!("{repo}@{SHA_A}"));
	assert_eq!(posted[0].1["key"], "podkit-deploy");
	assert_eq!(posted[0].1["name"], "podkit/deploy");
	assert_eq!(posted[0].1["state"], "INPROGRESS");
	assert_eq!(posted[0].1["url"], format!("{}/{repo}", bb.url));
	assert_eq!(posted[1].1["state"], "STOPPED");
	assert_eq!(posted[1].1["url"], "https://podkit.test/d/1");
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn bitbucket_pull_requests_are_read_whole_commented_once_and_writers_are_asked_about(
	db: PgPool,
) {
	let bb = stubs::bitbucket().await;
	let (st, app) = world(db.clone(), false).await;
	let (token, team) = user_with_team(&app, "alice").await;
	let alice = UserId(user_id(&db, "alice").await);
	let _ = (token, app);
	let provider = bitbucket_provider(&st, alice, team, &bb.url).await;
	let id = provider.id;
	let repo = "acme/app-02";

	*bb.state.pulls.pr.lock().unwrap() = Some(stubs::PrStub {
		number: 7,
		open: true,
		merged: false,
		title: "Add things".to_owned(),
		sha: SHA_B.to_owned(),
		head_ref: "feature".to_owned(),
		head_repo: "bob/fork".to_owned(),
		base_ref: "main".to_owned(),
		base_repo: repo.to_owned(),
	});
	// The pull request gives twelve characters; the whole id is read from the commit.
	let pull = service::pull_request(&st, id, repo, 7).await.unwrap();
	assert_eq!((pull.number, pull.open, pull.merged), (7, true, false));
	assert_eq!(pull.head_sha, SHA_B);
	assert_eq!(
		(pull.head_ref.as_str(), pull.head_repo.as_str()),
		("feature", "bob/fork")
	);
	assert_eq!(
		service::full_sha(&st, id, repo, &SHA_B[..12])
			.await
			.unwrap(),
		SHA_B
	);
	assert_eq!(
		service::full_sha(&st, id, repo, SHA_B).await.unwrap(),
		SHA_B,
		"a whole id is not asked about"
	);
	for (declined, merged) in [(true, false), (false, true)] {
		{
			let mut stub = bb.state.pulls.pr.lock().unwrap();
			let pr = stub.as_mut().unwrap();
			pr.open = false;
			pr.merged = merged;
		}
		let pull = service::pull_request(&st, id, repo, 7).await.unwrap();
		assert_eq!(
			(pull.open, pull.merged),
			(false, merged),
			"declined={declined}"
		);
	}

	// One comment, edited in place; a deleted one is made again.
	let first = service::upsert_comment(&st, id, repo, 7, None, "Building")
		.await
		.unwrap();
	let again = service::upsert_comment(&st, id, repo, 7, Some(&first), "Ready")
		.await
		.unwrap();
	assert_eq!(first, again);
	assert_eq!(bb.state.pulls.bodies(7), ["Ready"]);
	bb.state.pulls.comments.lock().unwrap()[0].deleted = true;
	let third = service::upsert_comment(&st, id, repo, 7, Some(&first), "Back")
		.await
		.unwrap();
	assert_ne!(third, first);
	assert_eq!(bb.state.pulls.bodies(7), ["Back"]);

	// Who may write: admin and write, not read or none; a user that is no user name is refused.
	for (level, may) in [
		("admin", true),
		("write", true),
		("read", false),
		("none", false),
	] {
		*bb.state.pulls.permission.lock().unwrap() = level.to_owned();
		assert_eq!(
			service::can_write(&st, id, repo, "557058:abc-123", None)
				.await
				.unwrap(),
			may,
			"{level}"
		);
	}
	assert!(
		service::can_write(&st, id, repo, "a/b", None)
			.await
			.is_err()
	);
	assert!(service::can_write(&st, id, repo, "", None).await.is_err());
}
