//! The allow list, injected credentials and the ceilings of `sandbox` tokens.

use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{Fx, alpine};
use crate::secret_providers::tests::{VALUE, fake_vault};
use crate::tests::{call, db_test};

fn listed() -> Value {
	json!({ "template": "alpine", "network": "allowlist", "allow": ["API.github.com.", "*.npmjs.org"] })
}

impl Fx {
	/// An environment with a secret provider holding [`VALUE`] at `team/app:key`.
	async fn secrets(&self, url: &str) -> i64 {
		let base = format!("/api/v1/teams/{}", self.team);
		let (_, project) = call(
			&self.app,
			"POST",
			&format!("{base}/projects"),
			Some(&self.token),
			Some(json!({ "name": "shop", "slug": "shop" })),
		)
		.await;
		let project = project["id"].as_i64().unwrap();
		let environment: i64 =
			sqlx::query_scalar("SELECT id FROM environments WHERE project_id = $1")
				.bind(project)
				.fetch_one(&self.db)
				.await
				.unwrap();
		let (_, provider) = call(
			&self.app,
			"POST",
			&format!("{base}/secret-providers"),
			Some(&self.token),
			Some(
				json!({ "name": "vault", "kind": "vault", "url": url, "credential": "root",
				"assignments": [{ "project_id": project }] }),
			),
		)
		.await;
		assert_eq!(provider["ok"], true, "{provider}");
		environment
	}

	async fn limited_token(&self, name: &str, ceiling: Value) -> String {
		let (s, body) = call(
			&self.app,
			"POST",
			&format!("/api/v1/teams/{}/api-tokens", self.team),
			Some(&self.token),
			Some(json!({ "name": name, "scopes": ["sandbox"], "sandbox_ceiling": ceiling })),
		)
		.await;
		assert!(s.is_success(), "{body}");
		assert_eq!(body["sandbox_ceiling"]["network"], ceiling["network"]);
		body["secret"].as_str().unwrap().to_owned()
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn an_allow_list_is_sent_normalised_and_edited_while_it_runs(db: PgPool) {
	let f = Fx::new(db).await;
	let id = f.create(listed()).await;
	let spec = f.agent.asked("create").remove(0);
	assert_eq!(spec["network"], "allowlist");
	assert_eq!(
		spec["proxy"]["allow"],
		json!(["api.github.com", "*.npmjs.org"])
	);

	let (s, seen) = f.send("GET", &format!("/{id}/network"), None).await;
	assert_eq!(s, StatusCode::OK, "{seen}");
	assert_eq!(seen["blocked"], 3);
	assert_eq!(seen["recent"][0]["host"], "registry.npmjs.org");

	let (s, made) = f
		.send(
			"PUT",
			&format!("/{id}/network"),
			Some(json!({ "allow": ["api.github.com", "*.npmjs.org", "pypi.org:443"] })),
		)
		.await;
	assert_eq!(s, StatusCode::OK, "{made}");
	assert_eq!(
		f.agent.asked("allow"),
		[json!({ "allow": ["api.github.com", "*.npmjs.org", "pypi.org:443"] })]
	);
	assert_eq!(
		made["allow"],
		json!(["api.github.com", "*.npmjs.org", "pypi.org:443"])
	);
	assert_eq!(
		f.audited("sandbox.network.allow").await,
		[json!({ "allow": {
			"from": "api.github.com, *.npmjs.org",
			"to": "api.github.com, *.npmjs.org, pypi.org:443"
		} })]
	);

	for entry in ["10.0.0.1", "*.com", "http://example.com"] {
		let (s, body) = f
			.send(
				"PUT",
				&format!("/{id}/network"),
				Some(json!({ "allow": [entry] })),
			)
			.await;
		assert_eq!(s, StatusCode::BAD_REQUEST, "{entry}: {body}");
	}
	let (s, body) = f
		.send(
			"POST",
			"",
			Some(json!({ "template": "alpine", "allow": ["example.com"] })),
		)
		.await;
	assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn an_agent_without_the_proxy_is_refused_by_name(db: PgPool) {
	let f = Fx::new(db).await;
	f.agent
		.features
		.lock()
		.unwrap()
		.retain(|feature| feature != proto::FEATURE_SANDBOX_ALLOWLIST);
	let (s, body) = f.send("POST", "", Some(listed())).await;
	assert_eq!(s, StatusCode::CONFLICT, "{body}");
	assert_eq!(
		body["error"],
		"the agent on server local (version 0.1.9) is too old for allow lists: update podkit-agent"
	);
	assert!(f.agent.asked("create").is_empty());
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn an_injected_secret_goes_to_the_proxy_and_the_sandbox_gets_a_placeholder(db: PgPool) {
	let f = Fx::new(db).await;
	let (url, _vault) = fake_vault().await;
	let environment = f.secrets(&url).await;
	let body = |inject: Value, value: &str| {
		json!({
			"template": "alpine", "network": "allowlist", "allow": ["api.github.com"],
			"secrets_environment_id": environment,
			"env": [{ "key": "TOKEN", "value": value, "inject": inject }],
		})
	};
	let secret = "${{ secret.vault.team/app:key }}";
	for (inject, value, why) in [
		(json!({ "host": "example.org" }), secret, "not on the allow list"),
		(json!({ "host": "*.github.com" }), secret, "one host name"),
		(json!({ "host": "api.github.com", "header": "Host" }), secret, "a request header"),
		(json!({ "host": "api.github.com" }), "literal-value", "only a secret"),
	] {
		let (s, refused) = f.send("POST", "", Some(body(inject.clone(), value))).await;
		assert_eq!(s, StatusCode::BAD_REQUEST, "{inject}: {refused}");
		assert!(refused["error"].as_str().unwrap().contains(why), "{refused}");
	}

	let id = f
		.create(body(
			json!({ "host": "api.github.com", "header": "Authorization" }),
			secret,
		))
		.await;
	let spec = f.agent.asked("create").remove(0);
	let placeholder = spec["env"][0][1].as_str().unwrap().to_owned();
	assert!(placeholder.starts_with("podkit-secret-"), "{spec}");
	assert!(!spec["env"].to_string().contains(VALUE), "{spec}");
	assert_eq!(
		spec["proxy"]["inject"],
		json!([{ "host": "api.github.com", "port": 443, "header": "Authorization",
			"placeholder": placeholder, "value": VALUE }])
	);
	let (_, record) = f.send("GET", &format!("/{id}"), None).await;
	assert_eq!(
		record["injections"],
		json!([{ "variable": "TOKEN", "host": "api.github.com", "header": "Authorization" }])
	);
	assert!(!record.to_string().contains(VALUE), "{record}");
	let audited = f.audited("sandbox.create").await.remove(0);
	assert_eq!(audited["injected"], "TOKEN to api.github.com Authorization");
	assert!(!audited.to_string().contains(VALUE), "{audited}");

	// Without `read:sensitive`, a token cannot make a secret usable either.
	let writer = f.api_token(&["read", "write"]).await;
	let (s, refused) = f
		.call(
			&writer,
			"POST",
			"",
			Some(body(json!({ "host": "api.github.com" }), secret)),
		)
		.await;
	assert_eq!(s, StatusCode::FORBIDDEN, "{refused}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_token_ceiling_holds_for_the_api_and_mcp_alike(db: PgPool) {
	let f = Fx::new(db).await;
	let open = f.create(json!({ "template": "alpine", "network": "open" })).await;
	let token = f
		.limited_token(
			"agent",
			json!({ "network": "allowlist", "runtimes": ["crun"], "max_sandboxes": 1,
				"cpu": 0.25, "memory_mb": 256, "lifetime_s": 600 }),
		)
		.await;
	for (body, why) in [
		(json!({ "template": "alpine", "network": "open" }), "the open network"),
		(json!({ "template": "alpine", "runtime": "runc" }), "the runc runtime class"),
		(json!({ "template": "alpine", "cpu": 0.5 }), "more CPU"),
		(json!({ "template": "alpine", "memory_mb": 512 }), "more memory"),
		(json!({ "template": "alpine", "lifetime_s": 601 }), "more lifetime"),
		(
			json!({ "template": "alpine", "network": "allowlist", "allow": ["example.com"] }),
			"may not choose the hosts",
		),
	] {
		let (s, refused) = f.call(&token, "POST", "", Some(body.clone())).await;
		assert_eq!(s, StatusCode::CONFLICT, "{body}: {refused}");
		assert!(refused["error"].as_str().unwrap().contains(why), "{refused}");
	}
	// Using a sandbox that reaches further than the token may is refused too.
	let (s, refused) = f
		.call(&token, "POST", &format!("/{open}/exec"), Some(json!({ "cmd": "true" })))
		.await;
	assert_eq!(s, StatusCode::CONFLICT, "{refused}");
	assert!(f.agent.asked("exec").is_empty());

	// The defaults are lowered to the ceiling.
	let (s, made) = f.call(&token, "POST", "", Some(alpine())).await;
	assert_eq!(s, StatusCode::CREATED, "{made}");
	assert_eq!(made["cpu_millis"], 250);
	assert_eq!(made["memory_mb"], 256);
	assert_eq!(made["lifetime_s"], 600);
	let (s, refused) = f.call(&token, "POST", "", Some(alpine())).await;
	assert_eq!(s, StatusCode::CONFLICT, "{refused}");
	assert_eq!(refused["error"], "this token may have 1 sandboxes at once");

	let rpc = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
		"params": { "name": "sandbox_create", "arguments": { "template": "alpine", "network": "open" } } });
	let (_, answer) = call(&f.app, "POST", "/mcp", Some(&token), Some(rpc)).await;
	assert_eq!(answer["result"]["isError"], true, "{answer}");
	assert!(answer.to_string().contains("the open network"), "{answer}");

	// Only a `sandbox` token takes one, and never with `root`.
	for scopes in [json!(["write"]), json!(["sandbox", "root"])] {
		let (s, body) = call(
			&f.app,
			"POST",
			&format!("/api/v1/teams/{}/api-tokens", f.team),
			Some(&f.token),
			Some(json!({ "name": "x", "scopes": scopes, "sandbox_ceiling": {} })),
		)
		.await;
		assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
	}
}
