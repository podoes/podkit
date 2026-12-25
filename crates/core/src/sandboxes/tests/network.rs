//! The allow list, injected credentials and the ceilings of `sandbox` tokens.

use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{Fx, alpine};
use crate::secret_providers::tests::{VALUE, fake_vault};
use crate::tests::{call, db_test, join_by_invite, revoke_permission, signup};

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
		(
			json!({ "host": "example.org" }),
			secret,
			"not on the allow list",
		),
		(json!({ "host": "*.github.com" }), secret, "one host name"),
		(
			json!({ "host": "api.github.com", "header": "Host" }),
			secret,
			"a request header",
		),
		(
			json!({ "host": "api.github.com" }),
			"literal-value",
			"only a secret",
		),
	] {
		let (s, refused) = f.send("POST", "", Some(body(inject.clone(), value))).await;
		assert_eq!(s, StatusCode::BAD_REQUEST, "{inject}: {refused}");
		assert!(
			refused["error"].as_str().unwrap().contains(why),
			"{refused}"
		);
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
			"placeholder": placeholder, "value": VALUE, "masks": [VALUE] }])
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
async fn a_secret_the_code_cannot_read_asks_nothing_more_of_a_token(db: PgPool) {
	let f = Fx::new(db).await;
	let (url, _vault) = fake_vault().await;
	let environment = f.secrets(&url).await;
	let secret = "${{ secret.vault.team/app:key }}";
	let injected = json!({ "key": "TOKEN", "value": format!("Bearer {secret}"),
		"inject": { "host": "api.github.com" } });
	let body = |env: Value| {
		json!({ "template": "alpine", "network": "allowlist", "allow": ["api.github.com"],
			"secrets_environment_id": environment, "env": env })
	};
	let only_injected = f.create(body(json!([injected]))).await;
	let spec = f.agent.asked("create").remove(0);
	assert_eq!(
		spec["proxy"]["inject"][0]["value"],
		format!("Bearer {VALUE}")
	);
	assert_eq!(spec["proxy"]["inject"][0]["masks"], json!([VALUE]));
	// The same secret in a variable the code can read.
	let also_plain = f
		.create(body(json!([injected, { "key": "PLAIN", "value": secret }])))
		.await;

	let narrow = f.api_token(&["sandbox"]).await;
	for (id, allowed) in [(only_injected, true), (also_plain, false)] {
		let exec = f
			.call(
				&narrow,
				"POST",
				&format!("/{id}/exec"),
				Some(json!({ "cmd": "true" })),
			)
			.await;
		let widen = f
			.call(
				&narrow,
				"PUT",
				&format!("/{id}/network"),
				Some(json!({ "allow": ["api.github.com", "example.com"] })),
			)
			.await;
		for (status, body) in [exec, widen] {
			assert_eq!(status != StatusCode::FORBIDDEN, allowed, "{status} {body}");
		}
	}
	assert_eq!(f.agent.asked("allow").len(), 1);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_streamed_command_ends_when_the_callers_role_stops_allowing_it(db: PgPool) {
	let mut f = Fx::new(db).await;
	f.state.access_recheck = std::time::Duration::from_millis(50);
	f.app = crate::routes::routes(f.state.clone()).await.unwrap();
	let id = f.create(alpine()).await;
	let developer = signup(&f.app, "dev").await;
	join_by_invite(&f.app, &f.token, f.team, &developer, "dev@example.com", 3).await;
	*f.agent.exec.lock().unwrap() = json!({ "runs": true });

	let revoke = async {
		while f.agent.asked("stream").is_empty() {
			tokio::time::sleep(std::time::Duration::from_millis(20)).await;
		}
		revoke_permission(&f.db, 3, "create", "sandbox").await;
	};
	let limit = std::time::Duration::from_secs(10);
	let (streamed, ()) = tokio::time::timeout(limit, async {
		tokio::join!(stream(&f, &developer, id, None), revoke)
	})
	.await
	.expect("the stream ends");
	assert_eq!(streamed.unwrap().1["error"], "your access ended");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_token_ceiling_holds_for_the_api_and_mcp_alike(db: PgPool) {
	let f = Fx::new(db).await;
	let open = f
		.create(json!({ "template": "alpine", "network": "open" }))
		.await;
	let token = f
		.limited_token(
			"agent",
			json!({ "network": "allowlist", "runtimes": ["crun"], "max_sandboxes": 1,
				"cpu": 0.25, "memory_mb": 256, "lifetime_s": 600 }),
		)
		.await;
	for (body, why) in [
		(
			json!({ "template": "alpine", "network": "open" }),
			"the open network",
		),
		(
			json!({ "template": "alpine", "runtime": "runc" }),
			"the runc runtime class",
		),
		(json!({ "template": "alpine", "cpu": 0.5 }), "more CPU"),
		(
			json!({ "template": "alpine", "memory_mb": 512 }),
			"more memory",
		),
		(
			json!({ "template": "alpine", "lifetime_s": 601 }),
			"more lifetime",
		),
		(
			json!({ "template": "alpine", "network": "allowlist", "allow": ["example.com"] }),
			"may not choose the hosts",
		),
	] {
		let (s, refused) = f.call(&token, "POST", "", Some(body.clone())).await;
		assert_eq!(s, StatusCode::CONFLICT, "{body}: {refused}");
		assert!(
			refused["error"].as_str().unwrap().contains(why),
			"{refused}"
		);
	}
	// Using a sandbox that reaches further than the token may is refused too.
	let (s, refused) = f
		.call(
			&token,
			"POST",
			&format!("/{open}/exec"),
			Some(json!({ "cmd": "true" })),
		)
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

/// What a client of the streaming route reads: the output by stream, and the end.
async fn stream(
	f: &Fx,
	token: &str,
	id: i64,
	origin: Option<&str>,
) -> Result<(String, Value), u16> {
	use futures_util::{SinkExt as _, StreamExt as _};
	use tokio_tungstenite::tungstenite::Message;
	use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let address = listener.local_addr().unwrap();
	let app = f.app.clone();
	tokio::spawn(async move {
		let service = app.into_make_service_with_connect_info::<std::net::SocketAddr>();
		axum::serve(listener, service).await.unwrap();
	});
	let url = format!(
		"ws://{address}/api/v1/teams/{}/sandboxes/{id}/exec/stream",
		f.team
	);
	let mut request = url.into_client_request().unwrap();
	if let Some(origin) = origin {
		request
			.headers_mut()
			.insert("origin", origin.parse().unwrap());
	}
	request
		.headers_mut()
		.insert("authorization", format!("Bearer {token}").parse().unwrap());
	let tcp = tokio::net::TcpStream::connect(address).await.unwrap();
	let mut socket = match tokio_tungstenite::client_async(request, tcp).await {
		Ok((socket, _)) => socket,
		Err(tokio_tungstenite::tungstenite::Error::Http(answer)) => {
			return Err(answer.status().as_u16());
		}
		Err(e) => panic!("{e}"),
	};
	let command = json!({ "cmd": "make" }).to_string();
	socket.send(Message::Text(command.into())).await.unwrap();
	let mut output = String::new();
	while let Some(Ok(message)) = socket.next().await {
		match message {
			Message::Binary(bytes) => output.push_str(&String::from_utf8_lossy(&bytes[1..])),
			Message::Text(text) => {
				return Ok((output, serde_json::from_str(text.as_str()).unwrap()));
			}
			_ => {}
		}
	}
	panic!("the stream ended without its last message: {output:?}");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_streamed_command_is_masked_audited_and_needs_to_run_one(db: PgPool) {
	let f = Fx::new(db).await;
	let (url, _vault) = fake_vault().await;
	let environment = f.secrets(&url).await;
	let id = f
		.create(json!({
			"template": "alpine", "secrets_environment_id": environment,
			"env": [{ "key": "KEY", "value": "${{ secret.vault.team/app:key }}" }],
		}))
		.await;
	// The value arrives in two pieces.
	let (head, tail) = VALUE.split_at(VALUE.len() / 2);
	*f.agent.exec.lock().unwrap() =
		json!({ "chunks": [format!("key={head}"), format!("{tail} done")] });

	let reader = f.api_token(&["read"]).await;
	assert_eq!(stream(&f, &reader, id, None).await, Err(403));
	// The sandbox holds a secret its code can read, so streaming from it takes reading it.
	let narrow = f.api_token(&["sandbox"]).await;
	assert_eq!(stream(&f, &narrow, id, None).await, Err(403));
	let runner = f.api_token(&["sandbox", "read:sensitive"]).await;
	assert_eq!(
		stream(&f, &runner, id, Some("https://evil.example")).await,
		Err(403)
	);
	assert!(f.agent.asked("stream").is_empty());

	let (output, end) = stream(&f, &runner, id, None).await.unwrap();
	assert_eq!(output, "key=[redacted] done");
	assert_eq!(end["exit_code"], 3);
	assert_eq!(f.agent.asked("stream")[0]["timeout_s"], 60);
	let audited = tokio::time::timeout(std::time::Duration::from_secs(5), async {
		loop {
			if let Some(entry) = f.audited("sandbox.exec").await.pop() {
				return entry;
			}
			tokio::time::sleep(std::time::Duration::from_millis(20)).await;
		}
	})
	.await
	.unwrap();
	assert_eq!(audited, json!({ "cmd": "make", "exit_code": 3 }));
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn the_hours_a_sandbox_ran_are_metered_after_its_record_is_gone(db: PgPool) {
	let f = Fx::new(db).await;
	let id = f.create(alpine()).await;
	// It ran for 90 minutes, ending an hour ago, across an hour boundary.
	sqlx::query(
		"UPDATE sandboxes SET
			ran_at = date_trunc('hour', NOW()) - INTERVAL '2 hours 30 minutes',
			ended_at = date_trunc('hour', NOW()) - INTERVAL '1 hour',
			expires_at = NOW(), status = 'killed', removed = TRUE
		WHERE id = $1",
	)
	.bind(id)
	.execute(&f.db)
	.await
	.unwrap();
	let (s, body) = f.send("DELETE", &format!("/{id}"), None).await;
	assert_eq!(s, StatusCode::NO_CONTENT, "{body}");
	let records = crate::quotas::metering::compute(&f.db, time::OffsetDateTime::now_utc())
		.await
		.unwrap();
	let mut hours: Vec<f64> = records.iter().map(|r| r.sandbox_hours).collect();
	hours.sort_by(f64::total_cmp);
	assert_eq!(hours, [0.5, 1.0]);
}
