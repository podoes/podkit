//! The command line's daily commands against a live control plane: `exec`, `run`, `connect`,
//! and the token scope `exec` needs.

use anyhow::{Context, Result, ensure};
use cli::api::Api;
use cli::args::Place;
use cli::commands::{self, Ctx as Cli, Target};
use cli::config::{Settings, Source};
use cli::session::{self, Exec, Io};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::common::{add_image_app, local_server};
use super::pitr::{create, database_ids, remove, running};
use crate::ctx::{Ctx, fail, until};

/// An image that serves on port 80 and has `echo`.
const IMAGE: &str = "docker.io/library/nginx:alpine";

/// `podkit exec web -- echo ok` prints `ok` and exits 0, `podkit run web -- env` shows the
/// variables, `podkit connect` reaches the database without a password, and a token without
/// the `exec` scope is refused with a message naming it.
pub async fn live(ctx: &Ctx) -> Result<()> {
	let server = local_server(ctx, 180).await?["id"].clone();
	let slug = format!("e2e-{}-cli", ctx.run_id);
	let project = ctx
		.post(
			&ctx.team_path("/projects"),
			&json!({"name": "E2E command line", "slug": slug}),
		)
		.await?["id"]
		.to_string();
	let mut tokens = Vec::new();
	let proven = prove(ctx, &project, &server, &mut tokens).await;

	let mut cleanup = Vec::new();
	for id in tokens {
		cleanup.push(
			ctx.delete(&ctx.team_path(&format!("/api-tokens/{id}")))
				.await
				.context("revoke the token")
				.map(drop),
		);
	}
	for id in database_ids(ctx, &project).await? {
		cleanup.push(remove(ctx, &project, &id).await);
	}
	let apps = ctx
		.get(&ctx.team_path(&format!("/projects/{project}/applications")))
		.await?;
	for app in apps.as_array().into_iter().flatten() {
		cleanup.push(
			ctx.delete(&ctx.team_path(&format!("/projects/{project}/applications/{}", app["id"])))
				.await
				.context("delete the application")
				.map(drop),
		);
	}
	let deleted = ctx
		.delete(&ctx.team_path(&format!("/projects/{project}")))
		.await
		.context("delete the project")
		.map(drop);
	proven
		.and(cleanup.into_iter().collect::<Result<()>>())
		.and(deleted)
}

/// Makes a token with `scopes`, remembers it for the cleanup and returns its secret.
async fn token(ctx: &Ctx, scopes: &[&str], made: &mut Vec<Value>) -> Result<String> {
	let token = ctx
		.post(
			&ctx.team_path("/api-tokens"),
			&json!({
				"name": format!("e2e-{}-cli-{}", ctx.run_id, made.len()),
				"scopes": scopes,
				"project_ids": [],
				"expires_in_days": 1,
			}),
		)
		.await?;
	made.push(token["id"].clone());
	token["secret"]
		.as_str()
		.map(str::to_owned)
		.context("the new token has no secret")
}

/// The command line as `token`.
fn command_line(ctx: &Ctx, token: &str) -> Result<Cli> {
	Cli::new(Settings {
		url: ctx.url.clone(),
		url_from: Source::Env,
		token: Some(token.to_owned()),
		token_from: Source::Env,
		team: Some(ctx.team.clone()),
		project: None,
	})
	.map_err(fail)
}

/// Runs `argv` in `target` with `input`, without a terminal; its status and output.
async fn exec(api: &Api, target: &Target, argv: &[String], input: &str) -> Result<(i64, String)> {
	let socket = api
		.socket(&target.path(true, (80, 24)))
		.await
		.map_err(fail)?;
	let (send, receive) = mpsc::channel(1);
	send.send(input.as_bytes().to_vec()).await?;
	drop(send);
	let (mut output, mut errors) = (Vec::new(), Vec::new());
	let code = session::run(
		socket,
		Some(Exec { argv, tty: false }),
		Io {
			input: receive,
			resizes: mpsc::channel(1).1,
			output: &mut output,
			errors: &mut errors,
		},
	)
	.await
	.map_err(fail)?;
	output.extend(errors);
	Ok((code, String::from_utf8_lossy(&output).into_owned()))
}

async fn prove(ctx: &Ctx, project: &str, server: &Value, tokens: &mut Vec<Value>) -> Result<()> {
	let app = add_image_app(ctx, project, "cli", server, IMAGE, json!({})).await?;
	let cli = command_line(
		ctx,
		&token(ctx, &["read:sensitive", "write", "exec"], tokens).await?,
	)?;
	let place = Place {
		team: None,
		project: Some(project.to_owned()),
	};
	commands::env_set(
		&cli,
		&place,
		&app.app,
		"GREETING",
		Some("hello there".into()),
	)
	.await
	.map_err(fail)?;
	app.deploy(ctx).await?;

	let target = commands::target(&cli, &place, &app.app)
		.await
		.map_err(fail)?;
	let echo = ["echo", "ok"].map(String::from);
	let (code, printed) = exec(&cli.api, &target, &echo, "").await?;
	ensure!(
		code == 0 && printed == "ok\n",
		"echo ok: status {code}, {printed:?}"
	);

	let env = ["env".to_owned()];
	let out = commands::run_command(&cli, &place, &app.app, &env)
		.await
		.map_err(fail)?
		.output()
		.context("run env here")?;
	ensure!(
		String::from_utf8_lossy(&out.stdout)
			.lines()
			.any(|l| l == "GREETING=hello there"),
		"run did not give env the variable"
	);

	let id = create(ctx, project, "shell", server).await?;
	running(ctx, project, &id, None).await?;
	let database = commands::target(&cli, &place, "db:shell")
		.await
		.map_err(fail)?;
	let client = commands::client_command("postgres").map_err(fail)?;
	// "Running" is the container: Postgres still has to create the database in it.
	until("connect answers 42", 60, || async {
		let (code, printed) = exec(&cli.api, &database, &client, "SELECT 6 * 7;\n").await?;
		ensure!(
			code == 0 && printed.contains("42"),
			"connect: status {code}, {printed:?}"
		);
		Ok(Some(()))
	})
	.await?;

	let refused = token(ctx, &["read:sensitive", "write", "deploy"], tokens).await?;
	let refused = Api::new(cli::client(), &ctx.url, &refused)
		.socket(&target.path(true, (80, 24)))
		.await;
	let Err(refused) = refused else {
		anyhow::bail!("a token without the exec scope opened a terminal");
	};
	ensure!(
		refused.message.contains("lacks the exec scope"),
		"the refusal does not name the scope: {}",
		refused.message
	);
	Ok(())
}
