//! Against the fake Vault and agent of [`crate::secret_providers::tests`].

use serde_json::{Value, json};

use crate::secret_providers::tests::{Rig, VALUE};
use crate::tests::{PgPool, call, db_test, member_role, revoke_permission};

const LITERAL: &str = "lit-9c1f55-${{secret.vault.team/app:other}}";

fn url(rig: &Rig) -> String {
	format!("{}/projects/{}/external-resources", rig.base(), rig.project)
}

async fn create(rig: &Rig, body: Value) -> Value {
	let (status, made) = call(&rig.app, "POST", &url(rig), Some(&rig.token), Some(body)).await;
	assert!(status.is_success(), "{status} {made}");
	made
}

async fn billing(rig: &Rig) -> i64 {
	create(
		rig,
		json!({ "name": "billing db.eu", "preset": "postgres", "detail": "db.example.com",
			"variables": [
				{ "key": "PGHOST", "value": LITERAL },
				{ "key": "PGPASSWORD", "source": "secret", "value": "${{secret.vault.team/app:key}}" },
			] }),
	)
	.await["id"]
		.as_i64()
		.unwrap()
}

async fn get(rig: &Rig, uri: &str) -> String {
	let (status, v) = call(&rig.app, "GET", uri, Some(&rig.token), None).await;
	assert!(status.is_success(), "{uri}: {status} {v}");
	v.to_string()
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn external_literal_is_in_no_read_and_both_sources_reach_the_app(db: PgPool) {
	let rig = Rig::new(db).await;
	let id = billing(&rig).await;
	rig.set("HOST", "${{ext.billing db.eu.PGHOST}}").await;
	rig.set("PASSWORD", "${{ ext.billing db.eu.PGPASSWORD }}")
		.await;

	let (deployment, _, error) = rig.deploy().await;
	assert_eq!(error, None);
	let env = rig.sent();
	// The literal is taken as written; the secret reference is read from the provider.
	assert_eq!(env["HOST"], LITERAL);
	assert_eq!(env["PASSWORD"], VALUE);
	assert_eq!(rig.vault.asked().len(), 1, "{:?}", rig.vault.asked());
	let refs: Vec<String> =
		sqlx::query_scalar("SELECT ref FROM deployment_secret_refs WHERE deployment_id = $1")
			.bind(deployment)
			.fetch_all(&rig.db)
			.await
			.unwrap();
	assert_eq!(refs, ["team/app:key"]);

	let app = format!(
		"{}/projects/{}/applications/{}",
		rig.base(),
		rig.project,
		rig.application
	);
	let audit: String = sqlx::query_scalar("SELECT string_agg(diff::text, ' ') FROM audit_events")
		.fetch_one(&rig.db)
		.await
		.unwrap();
	assert!(audit.contains("PGHOST"), "{audit}");
	let one = get(&rig, &format!("{}/{id}", url(&rig))).await;
	assert!(one.contains("${{secret.vault.team/app:key}}"), "{one}");
	assert!(one.contains("\"used_by\""), "{one}");
	for body in [
		audit,
		one,
		get(&rig, &url(&rig)).await,
		get(&rig, &rig.env_vars()).await,
		get(&rig, &format!("{app}/deploy-diff")).await,
		get(&rig, &format!("{app}/quadlet")).await,
	] {
		assert!(
			!body.contains("lit-9c1f55") && !body.contains(VALUE),
			"{body}"
		);
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn external_unknown_name_or_key_fails_the_deploy_naming_the_reference(db: PgPool) {
	let rig = Rig::new(db).await;
	billing(&rig).await;
	for (value, expected) in [
		(
			"${{ext.billing db.eu.NOPE}}",
			"has no variable of that name",
		),
		("${{ext.gone.PGHOST}}", "no external resource of that name"),
	] {
		rig.set("A", value).await;
		let (_, _, error) = rig.deploy().await;
		let error = error.unwrap();
		assert!(error.contains(value) && error.contains(expected), "{error}");
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn external_delete_is_refused_while_an_app_refers_to_it(db: PgPool) {
	let rig = Rig::new(db).await;
	let id = billing(&rig).await;
	rig.set("HOST", "${{ext.billing db.eu.PGHOST}}").await;
	let one = format!("{}/{id}", url(&rig));
	let delete = || call(&rig.app, "DELETE", &one, Some(&rig.token), None);
	let (status, body) = delete().await;
	assert_eq!(status, 409);
	assert!(body["error"].as_str().unwrap().contains("web"), "{body}");
	// Nor can the variable it reads be taken away.
	let change = json!({ "unset": ["PGHOST"] });
	let (status, _) = call(&rig.app, "PATCH", &one, Some(&rig.token), Some(change)).await;
	assert_eq!(status, 409);
	// The environment keeps it too.
	let (status, body) = call(
		&rig.app,
		"DELETE",
		&format!(
			"{}/projects/{}/environments/{}",
			rig.base(),
			rig.project,
			rig.environment
		),
		Some(&rig.token),
		None,
	)
	.await;
	assert_eq!(status, 409, "{body}");

	rig.set("HOST", "plain").await;
	let (status, body) = delete().await;
	assert!(status.is_success(), "{status} {body}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn external_reference_takes_read_on_external_resources(db: PgPool) {
	let rig = Rig::new(db).await;
	billing(&rig).await;
	let role = member_role(&rig.db, rig.team, "alice").await;
	revoke_permission(&rig.db, role, "read", "external_resource").await;
	let body = json!({ "key": "A", "value": "${{ext.billing db.eu.PGHOST}}" });
	let (status, _) = call(
		&rig.app,
		"POST",
		&rig.env_vars(),
		Some(&rig.token),
		Some(body),
	)
	.await;
	assert_eq!(status, 403);
}
