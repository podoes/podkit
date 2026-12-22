//! Changing a password and resetting a forgotten one (`docs/registration.md`, "Passwords").
//! The reset mail goes to a mail sink on the `acme` node; podkit reaches it through `SMTP_HOST`.

use anyhow::{Context, Result, bail, ensure};
use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::ctx::{Ctx, until};

/// The role invited accounts get: Member.
const MEMBER: i64 = 2;
const PASSWORD: &str = "e2e-password-0123456789";
const NEW: &str = "e2e-new-password-9876543210";
/// The mail sink's web address: its API lists what podkit sent.
const SINK_NODE: &str = "acme";
const SINK_PORT: u16 = 8025;

async fn call(
	ctx: &Ctx,
	method: &str,
	path: &str,
	bearer: Option<&str>,
	body: Option<&Value>,
) -> Result<(StatusCode, Value)> {
	let method = method.parse::<reqwest::Method>()?;
	let mut req = cli::client().request(method, format!("{}{path}", ctx.url));
	if let Some(token) = bearer {
		req = req.bearer_auth(token);
	}
	if let Some(body) = body {
		req = req.json(body);
	}
	let response = req.send().await.with_context(|| path.to_owned())?;
	let status = response.status();
	let text = response.text().await?;
	Ok((status, serde_json::from_str(&text).unwrap_or(Value::Null)))
}

fn expect(what: &str, want: StatusCode, got: Result<(StatusCode, Value)>) -> Result<Value> {
	let (status, body) = got?;
	ensure!(status == want, "{what}: {status} {body}, wanted {want}");
	Ok(body)
}

/// A new account in the lab's team, made the way an invited person makes one.
async fn new_account(ctx: &Ctx, label: &str) -> Result<String> {
	let email = format!("e2e-pw-{}-{label}@e2e.test", ctx.run_id);
	let invite = ctx
		.post(
			&ctx.team_path("/invites"),
			&json!({ "email": email, "role_id": MEMBER }),
		)
		.await
		.context("invite the account")?;
	let link = invite["link"]
		.as_str()
		.context("the invite was emailed or has no link")?;
	let token = link.rsplit('/').next().context("the link has a token")?;
	expect(
		"sign up with the invite",
		StatusCode::CREATED,
		call(
			ctx,
			"POST",
			"/api/v1/auth/register",
			None,
			Some(
				&json!({ "name": "E2E Password", "email": email, "password": PASSWORD, "invite": token }),
			),
		)
		.await,
	)?;
	Ok(email)
}

async fn login(ctx: &Ctx, email: &str, password: &str) -> Result<(StatusCode, Value)> {
	call(
		ctx,
		"POST",
		"/api/v1/auth/login",
		None,
		Some(&json!({ "email": email, "password": password })),
	)
	.await
}

async fn session(ctx: &Ctx, email: &str, password: &str) -> Result<String> {
	let body = expect("sign in", StatusCode::OK, login(ctx, email, password).await)?;
	Ok(body["token"]
		.as_str()
		.context("the sign-in has no token")?
		.to_owned())
}

async fn me(ctx: &Ctx, token: &str) -> Result<StatusCode> {
	Ok(call(ctx, "GET", "/api/v1/me", Some(token), None).await?.0)
}

/// A signed-in person changes the password: the wrong current one is refused, the right one
/// works, the other session is signed out and the one that changed it is not.
pub async fn change(ctx: &Ctx) -> Result<()> {
	let email = new_account(ctx, "change").await?;
	let here = session(ctx, &email, PASSWORD).await?;
	let elsewhere = session(ctx, &email, PASSWORD).await?;

	let change = |current: &'static str| {
		let here = here.clone();
		async move {
			call(
				ctx,
				"POST",
				"/api/v1/auth/password",
				Some(&here),
				Some(&json!({ "current_password": current, "new_password": NEW })),
			)
			.await
		}
	};
	expect(
		"a wrong current password",
		StatusCode::BAD_REQUEST,
		change("not it").await,
	)?;
	let done = expect("the change", StatusCode::OK, change(PASSWORD).await)?;
	ensure!(
		done["sessions_ended"] == 1,
		"one other session ends: {done}"
	);

	ensure!(
		me(ctx, &here).await? == StatusCode::OK,
		"the session that changed it was signed out"
	);
	ensure!(
		me(ctx, &elsewhere).await? == StatusCode::UNAUTHORIZED,
		"the other session still works"
	);
	expect(
		"the old password",
		StatusCode::UNAUTHORIZED,
		login(ctx, &email, PASSWORD).await,
	)?;
	session(ctx, &email, NEW).await?;
	Ok(())
}

/// The first message in the sink for `email`, as its text.
async fn mail_for(ctx: &Ctx, email: &str) -> Result<Option<String>> {
	let base = ctx.nodes.url(SINK_NODE, SINK_PORT)?;
	let list: Value = cli::client()
		.get(format!("{base}/api/v1/messages"))
		.send()
		.await?
		.json()
		.await?;
	let Some(id) = list["messages"]
		.as_array()
		.into_iter()
		.flatten()
		.find_map(|m| {
			let to = m["To"].as_array()?;
			to.iter()
				.any(|t| t["Address"] == email)
				.then(|| m["ID"].as_str().map(str::to_owned))
				.flatten()
		})
	else {
		return Ok(None);
	};
	let message: Value = cli::client()
		.get(format!("{base}/api/v1/message/{id}"))
		.send()
		.await?
		.json()
		.await?;
	Ok(message["Text"].as_str().map(str::to_owned))
}

/// Somebody who forgot the password asks for a link: the answer is the same for an address
/// with no account, only the inbox of the account gets mail, the link works once and ends
/// every session.
pub async fn reset(ctx: &Ctx) -> Result<()> {
	let email = new_account(ctx, "reset").await?;
	let before = session(ctx, &email, PASSWORD).await?;
	let stranger = format!("e2e-pw-{}-nobody@e2e.test", ctx.run_id);

	let known = expect(
		"a reset request",
		StatusCode::ACCEPTED,
		forgot(ctx, &email).await,
	)?;
	let unknown = expect(
		"a reset request for nobody",
		StatusCode::ACCEPTED,
		forgot(ctx, &stranger).await,
	)?;
	ensure!(known == unknown, "the answers differ: {known} / {unknown}");

	let text = until("the reset mail", 90, || async {
		mail_for(ctx, &email).await
	})
	.await?;
	let marker = "/login/reset/";
	let at = text.find(marker).context("the mail has no reset link")? + marker.len();
	let token = text[at..].chars().take(64).collect::<String>();
	ensure!(token.len() == 64, "the link's token is {token:?}");
	ensure!(
		mail_for(ctx, &stranger).await?.is_none(),
		"mail went to an address with no account"
	);

	let page = cli::client()
		.get(format!("{}{marker}{token}", ctx.url))
		.send()
		.await?;
	ensure!(
		page.status() == StatusCode::OK,
		"the reset page: {}",
		page.status()
	);

	let set = |password: &'static str| {
		let token = token.clone();
		async move {
			call(
				ctx,
				"POST",
				"/api/v1/auth/password/reset",
				None,
				Some(&json!({ "token": token, "password": password })),
			)
			.await
		}
	};
	expect("the reset", StatusCode::NO_CONTENT, set(NEW).await)?;
	if let Err(e) = expect(
		"the link a second time",
		StatusCode::BAD_REQUEST,
		set("another-password-12345").await,
	) {
		bail!("the link works twice: {e:#}");
	}
	ensure!(
		me(ctx, &before).await? == StatusCode::UNAUTHORIZED,
		"a session survived the reset"
	);
	expect(
		"the old password",
		StatusCode::UNAUTHORIZED,
		login(ctx, &email, PASSWORD).await,
	)?;
	session(ctx, &email, NEW).await?;
	Ok(())
}

async fn forgot(ctx: &Ctx, email: &str) -> Result<(StatusCode, Value)> {
	call(
		ctx,
		"POST",
		"/api/v1/auth/password/forgot",
		None,
		Some(&json!({ "email": email })),
	)
	.await
}
