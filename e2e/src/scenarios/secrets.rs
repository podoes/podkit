//! A variable that reads from a real secret manager: `OpenBao` in dev mode, run by Podman on
//! the server's node and reached at the node's address.

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use super::common::{Deployed, SHELL_IMAGE, add_image_app, create_app, local_server};
use super::containers::{exec, podman, sole_running};
use crate::ctx::{Ctx, fail, until};

const NODE: &str = "server";
const IMAGE: &str = "docker.io/openbao/openbao:2.4.1";
const ROOT: &str = "e2e-root-token";
const FIRST: &str = "e2e-secret-first-8d1f4a";
const SECOND: &str = "e2e-secret-second-c27b90";
const LITERAL: &str = "e2e-external-literal-5a0e";

/// An application that reads a field gets its value; after the secret is rotated the
/// application says it changed since the deploy, and a redeploy runs the new value and clears
/// that. No log holds either value. It then reads an external resource's literal variable and
/// its secret-backed one.
pub async fn openbao(ctx: &Ctx) -> Result<()> {
	let server = local_server(ctx, 180).await?;
	let bao = format!("e2e-{}-openbao", ctx.run_id);
	podman(
		ctx,
		NODE,
		&format!(
			"run -d --name {bao} -p 8200:8200 -e BAO_DEV_ROOT_TOKEN_ID={ROOT} \
			 -e BAO_DEV_LISTEN_ADDRESS=0.0.0.0:8200 {IMAGE} server -dev"
		),
	)
	.await
	.context("start OpenBao")?;
	let proven = prove(ctx, &server["id"], &bao).await;
	let stopped = podman(ctx, NODE, &format!("rm -f {bao}")).await.map(drop);
	proven.and(stopped)
}

async fn put_secret(ctx: &Ctx, bao: &str, value: &str) -> Result<()> {
	until("OpenBao takes the secret", 120, || async {
		let put = exec(
			ctx,
			NODE,
			bao,
			&format!(
				"BAO_ADDR=http://127.0.0.1:8200 BAO_TOKEN={ROOT} bao kv put secret/e2e key={value}"
			),
		)
		.await;
		Ok(put.ok().map(drop))
	})
	.await
}

async fn prove(ctx: &Ctx, server: &Value, bao: &str) -> Result<()> {
	put_secret(ctx, bao, FIRST).await?;
	// The project is made with the helper's first application, which is not deployed.
	let holder = create_app(ctx, "secrets", server).await?;
	let app = add_image_app(
		ctx,
		&holder.project,
		"secrets-env",
		server,
		SHELL_IMAGE,
		json!({}),
	)
	.await?;
	let name = format!("bao-{}", ctx.run_id);
	let project: i64 = holder.project.parse().context("the project id")?;
	let provider = ctx
		.post(
			&ctx.team_path("/secret-providers"),
			&json!({
				"name": name, "kind": "openbao", "credential": ROOT,
				"url": format!("http://{}:8200", ctx.nodes.ip(NODE)?),
				"assignments": [{"project_id": project}],
			}),
		)
		.await?;
	ensure!(
		provider["ok"] == true,
		"the provider did not pass its test: {provider}"
	);
	let proven = match rotate(ctx, &app, &name, bao).await {
		Ok(()) => external(ctx, &app, &holder.project, &name).await,
		e => e,
	};
	let removed = app.remove(ctx).await;
	// Once nothing refers to it: a project is not deleted over it.
	let outside = delete_external(ctx, &holder.project).await;
	let deleted = holder.delete(ctx).await;
	let gone = ctx
		.delete(&ctx.team_path(&format!("/secret-providers/{}", provider["id"])))
		.await
		.map(drop);
	proven.and(removed).and(outside).and(deleted).and(gone)
}

async fn delete_external(ctx: &Ctx, project: &str) -> Result<()> {
	let resources = ctx.team_path(&format!("/projects/{project}/external-resources"));
	let list = ctx.get(&resources).await?;
	for resource in list.as_array().context("the list of external resources")? {
		ctx.delete(&format!("{resources}/{}", resource["id"]))
			.await?;
	}
	Ok(())
}

async fn rotate(ctx: &Ctx, app: &Deployed, provider: &str, bao: &str) -> Result<()> {
	ctx.post(
		&app.app_path(ctx, "/env-vars"),
		&json!({"key": "E2E_SECRET", "value": format!("${{{{secret.{provider}.e2e:key}}}}")}),
	)
	.await?;
	app.deploy(ctx).await?;
	ensure!(
		given(ctx, app, "E2E_SECRET").await? == FIRST,
		"the container does not hold the secret"
	);
	ensure!(changed(ctx, app).await?.is_empty(), "a change before any");

	put_secret(ctx, bao, SECOND).await?;
	until("the rotation is noticed", 60, || async {
		Ok((!changed(ctx, app).await?.is_empty()).then_some(()))
	})
	.await?;
	app.deploy(ctx).await?;
	ensure!(
		given(ctx, app, "E2E_SECRET").await? == SECOND,
		"the redeploy did not take the new secret"
	);
	ensure!(
		changed(ctx, app).await?.is_empty(),
		"the change did not clear after the redeploy"
	);

	for deployment in app.deployments(ctx).await? {
		let log = ctx
			.api
			.events(&app.app_path(
				ctx,
				&format!("/deployments/{}/build-logs", deployment["id"]),
			))
			.await
			.map_err(fail)?
			.text()
			.await?;
		ensure!(
			!log.contains(FIRST) && !log.contains(SECOND),
			"a deploy log holds a secret"
		);
	}
	let journal = ctx
		.nodes
		.ssh(
			NODE,
			"journalctl --no-pager _SYSTEMD_USER_UNIT=podkit-server.service + _SYSTEMD_USER_UNIT=podkit-agent.service",
		)
		.await?;
	ensure!(
		!journal.contains(FIRST) && !journal.contains(SECOND),
		"podkit's journal holds a secret"
	);
	Ok(())
}

/// The application reads one variable from an external resource's literal and one from its
/// secret reference, which holds what the rotation left.
async fn external(ctx: &Ctx, app: &Deployed, project: &str, provider: &str) -> Result<()> {
	let resources = ctx.team_path(&format!("/projects/{project}/external-resources"));
	ctx.post(
		&resources,
		&json!({"name": "outside", "preset": "custom", "variables": [
			{"key": "HOST", "value": LITERAL},
			{"key": "PASSWORD", "source": "secret",
				"value": format!("${{{{secret.{provider}.e2e:key}}}}")},
		]}),
	)
	.await?;
	for (key, var) in [("E2E_EXT_HOST", "HOST"), ("E2E_EXT_PASSWORD", "PASSWORD")] {
		ctx.post(
			&app.app_path(ctx, "/env-vars"),
			&json!({"key": key, "value": format!("${{{{ext.outside.{var}}}}}")}),
		)
		.await?;
	}
	app.deploy(ctx).await?;
	ensure!(
		given(ctx, app, "E2E_EXT_HOST").await? == LITERAL,
		"the container does not hold the external literal"
	);
	ensure!(
		given(ctx, app, "E2E_EXT_PASSWORD").await? == SECOND,
		"the container does not hold the external secret"
	);
	Ok(())
}

/// The variable `name` as the running container has it.
async fn given(ctx: &Ctx, app: &Deployed, name: &str) -> Result<String> {
	let container = sole_running(ctx, NODE, &app.app, 120).await?;
	exec(ctx, NODE, &container, &format!("printf %s \"${name}\"")).await
}

/// What a check says changed since the deploy.
async fn changed(ctx: &Ctx, app: &Deployed) -> Result<Vec<Value>> {
	let status = ctx
		.post(&app.app_path(ctx, "/secrets/check"), &json!({}))
		.await?;
	status["changed"]
		.as_array()
		.cloned()
		.context("the check lists no changes")
}
