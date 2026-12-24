//! Shared variables: precedence, references, the resolver in every spec builder, secrecy,
//! affected resources and tenancy. Names start with `shared_env` so
//! `cargo test -p podkit-core -p podkit-ui -- shared_env` runs them all.

#[test]
fn followups_shared_env_every_builder_of_a_spec_calls_the_resolver() {
	// The ones that make a `DeploySpec` for a user's workload. The Tailscale sidecar's is
	// podkit's own (its auth key and state path), so it has nothing to inherit. Previews and
	// clones deploy through the application builder, which is listed.
	for (name, source) in [
		("deployments/run.rs", include_str!("../deployments/run.rs")),
		("stacks/run.rs", include_str!("../stacks/run.rs")),
		("databases/run.rs", include_str!("../databases/run.rs")),
		("models/run.rs", include_str!("../models/run.rs")),
		("cron/run.rs", include_str!("../cron/run.rs")),
	] {
		assert!(
			source.contains("shared_env::resolve::"),
			"{name} does not use the shared variable resolver"
		);
	}
	// A builder of a `DeploySpec` that is not listed above is a new one: add it, or say why.
	let mut builders = Vec::new();
	for (name, source) in [
		("deployments/run.rs", include_str!("../deployments/run.rs")),
		(
			"stacks/translate.rs",
			include_str!("../stacks/translate.rs"),
		),
		("databases/run.rs", include_str!("../databases/run.rs")),
		("models/run.rs", include_str!("../models/run.rs")),
		("tailscale/spec.rs", include_str!("../tailscale/spec.rs")),
	] {
		if source.contains("DeploySpec {") {
			builders.push(name);
		}
	}
	assert_eq!(
		builders,
		[
			"deployments/run.rs",
			"stacks/translate.rs",
			"databases/run.rs",
			"models/run.rs",
			"tailscale/spec.rs"
		]
	);
}

mod databases {
	use axum::Router;
	use serde_json::{Value, json};

	use crate::error::ServerError;
	use crate::ids::{ApplicationId, EnvironmentId, ProjectId, TeamId, UserId};
	use crate::shared_env::{self, Scope, resolve};
	use crate::state::AppState;
	use crate::tests::{
		PgPool, call, db_test, member_role, revoke_permission, server_id, state, user_id,
		user_with_team,
	};

	async fn post(app: &Router, token: &str, uri: &str, body: Value) -> Value {
		let (status, v) = call(app, "POST", uri, Some(token), Some(body)).await;
		assert!(status.is_success(), "{uri}: {status} {v}");
		v
	}

	/// A project with a `main` postgres database, for a team of `user`.
	struct F {
		state: AppState,
		app: Router,
		token: String,
		team: i64,
		project: i64,
		server: i64,
		/// The default environment.
		environment: i64,
		database: i64,
	}

	async fn fixture(db: &PgPool, state: AppState, app: Router, user: &str) -> F {
		let (token, team) = user_with_team(&app, user).await;
		let server = server_id(db, team).await;
		let base = format!("/api/v1/teams/{team}/projects");
		let body = json!({ "name": "shop", "slug": "shop" });
		let project = post(&app, &token, &base, body).await["id"]
			.as_i64()
			.unwrap();
		let body = json!({ "name": "main", "engine": "postgres", "server_id": server });
		let database = post(&app, &token, &format!("{base}/{project}/databases"), body).await["id"]
			.as_i64()
			.unwrap();
		let environment = sqlx::query_scalar("SELECT environment_id FROM databases WHERE id = $1")
			.bind(database)
			.fetch_one(db)
			.await
			.unwrap();
		F {
			state,
			app,
			token,
			team,
			project,
			server,
			environment,
			database,
		}
	}

	async fn alice(db: &PgPool) -> F {
		let state = state(db.clone());
		let app = crate::routes::routes(state.clone()).await.unwrap();
		fixture(db, state, app, "alice").await
	}

	impl F {
		async fn resolve(
			&self,
			environment: i64,
			value: &str,
		) -> Result<String, resolve::ResolveError> {
			let env = resolve::app_env(
				&self.state,
				ProjectId(self.project),
				EnvironmentId(environment),
				vec![("URL".to_owned(), value.to_owned())],
			)
			.await?;
			Ok(env.into_iter().find(|(k, _)| k == "URL").unwrap().1)
		}

		/// A second environment with a database `other` in it.
		async fn staging(&self) -> i64 {
			let base = format!("/api/v1/teams/{}/projects/{}", self.team, self.project);
			let body = json!({ "name": "Staging", "slug": "staging" });
			let environment = post(
				&self.app,
				&self.token,
				&format!("{base}/environments"),
				body,
			)
			.await["id"]
				.as_i64()
				.unwrap();
			let body = json!({
				"name": "other", "engine": "postgres", "server_id": self.server,
				"environment_id": environment,
			});
			post(&self.app, &self.token, &format!("{base}/databases"), body).await;
			environment
		}
	}

	#[db_test(migrator = "crate::db::MIGRATOR")]
	async fn shared_env_a_database_reference_resolves_to_what_reveal_gives(db: PgPool) {
		let f = alice(&db).await;
		let user = UserId(user_id(&db, "alice").await);
		let revealed = crate::databases::service::reveal(
			&f.state,
			user,
			TeamId(f.team),
			ProjectId(f.project),
			crate::ids::DatabaseId(f.database),
		)
		.await
		.unwrap();
		let env = f.environment;
		assert_eq!(
			f.resolve(env, "${{db.main.url}}").await.unwrap(),
			revealed.internal_url
		);
		let host = format!("podkit-db-{}", f.database);
		assert_eq!(
			f.resolve(
				env,
				"${{db.main.user}}:${{db.main.password}}@${{db.main.host}}:${{db.main.port}}/${{db.main.name}}"
			)
			.await
			.unwrap(),
			format!("podkit:{}@{host}:5432/podkit", revealed.password)
		);
		let err = f.resolve(env, "${{db.main.hots}}").await.unwrap_err();
		assert!(err.to_string().contains("${{db.main.hots}}"), "{err}");
	}

	#[db_test(migrator = "crate::db::MIGRATOR")]
	async fn shared_env_a_job_masks_the_password_of_a_database_it_refers_to(db: PgPool) {
		let f = alice(&db).await;
		let session = std::sync::Arc::<crate::secret_providers::session::Session>::default();
		let url = crate::secret_providers::session::scope(
			session.clone(),
			f.resolve(f.environment, "${{db.main.url}}"),
		)
		.await
		.unwrap();
		let password = f
			.resolve(f.environment, "${{db.main.password}}")
			.await
			.unwrap();
		assert!(url.contains(&password), "{url}");

		let printed = format!("cannot connect to {url}");
		let logged = session.redactor().apply(&printed).into_owned();
		assert!(!logged.contains(&password), "{logged}");
		assert!(logged.starts_with("cannot connect to postgres"), "{logged}");
	}

	#[db_test(migrator = "crate::db::MIGRATOR")]
	async fn shared_env_a_database_outside_the_environment_fails_naming_it(db: PgPool) {
		let f = alice(&db).await;
		let staging = f.staging().await;
		for name in ["nope", "other"] {
			let reference = format!("${{{{db.{name}.url}}}}");
			let err = f.resolve(f.environment, &reference).await.unwrap_err();
			assert_eq!(
				err.to_string(),
				format!(
					"env var URL refers to {reference}, but this environment has no database of that name"
				)
			);
		}
		assert!(f.resolve(staging, "${{db.other.url}}").await.is_ok());

		// Another team's environment resolves its own `main`, and none of Alice's.
		let bob = fixture(&db, f.state.clone(), f.app.clone(), "bob").await;
		let url = bob
			.resolve(bob.environment, "${{db.main.host}}")
			.await
			.unwrap();
		assert_eq!(url, format!("podkit-db-{}", bob.database));
		assert!(
			bob.resolve(bob.environment, "${{db.other.url}}")
				.await
				.is_err()
		);
	}

	#[db_test(migrator = "crate::db::MIGRATOR")]
	async fn shared_env_a_reference_inside_a_secret_is_not_expanded(db: PgPool) {
		let f = alice(&db).await;
		let user = UserId(user_id(&db, "alice").await);
		let secret = f.state.secrets.encrypt("${{db.main.url}}").unwrap();
		let scope = Scope::Team(TeamId(f.team));
		shared_env::upsert(&db, scope, "SNEAKY", &secret, true, user)
			.await
			.unwrap();
		assert_eq!(
			f.resolve(f.environment, "${{shared.SNEAKY}}")
				.await
				.unwrap(),
			"${{db.main.url}}"
		);
	}

	#[db_test(migrator = "crate::db::MIGRATOR")]
	async fn shared_env_writing_a_password_reference_takes_the_right_to_reveal(db: PgPool) {
		let f = alice(&db).await;
		let user = UserId(user_id(&db, "alice").await);
		let body = json!({
			"name": "web", "slug": "web", "server_id": f.server,
			"image": "nginx:1.27", "container_port": 80,
		});
		let base = format!("/api/v1/teams/{}/projects/{}", f.team, f.project);
		let app = post(&f.app, &f.token, &format!("{base}/applications"), body).await["id"]
			.as_i64()
			.unwrap();
		let role = member_role(&db, f.team, "alice").await;
		revoke_permission(&db, role, "update", "database").await;
		let set = |value: &'static str| {
			crate::env_vars::service::upsert(
				&f.state,
				user,
				TeamId(f.team),
				ProjectId(f.project),
				ApplicationId(app),
				"URL",
				value,
			)
		};
		for value in ["${{db.main.url}}", "p=${{db.main.password}}"] {
			let err = set(value).await.unwrap_err();
			assert!(matches!(err, ServerError::Forbidden), "{value}: {err:?}");
		}
		set("${{db.main.host}}").await.unwrap();
	}

	#[db_test(migrator = "crate::db::MIGRATOR")]
	async fn shared_env_a_token_writes_a_password_reference_only_with_read_sensitive(db: PgPool) {
		let f = alice(&db).await;
		let base = format!("/api/v1/teams/{}/projects/{}", f.team, f.project);
		let body = json!({
			"name": "web", "slug": "web", "server_id": f.server,
			"image": "nginx:1.27", "container_port": 80,
		});
		let app = post(&f.app, &f.token, &format!("{base}/applications"), body).await["id"]
			.as_i64()
			.unwrap();
		let vars = format!("{base}/applications/{app}/env-vars");
		let stack = |value: &str| {
			json!({
				"name": "jobs", "server_id": f.server, "env": { "URL": value },
				"compose_yaml": "services:\n  web:\n    image: nginx:1.27\n",
			})
		};
		let reference = "${{db.main.url}}";
		for (scopes, allowed) in [
			(json!(["read", "write"]), false),
			(json!(["read:sensitive", "write"]), true),
		] {
			let made = post(
				&f.app,
				&f.token,
				&format!("/api/v1/teams/{}/api-tokens", f.team),
				json!({ "name": format!("ci {allowed}"), "scopes": scopes }),
			)
			.await;
			let token = made["secret"].as_str().unwrap();
			for (uri, body) in [
				(vars.clone(), json!({ "key": "URL", "value": reference })),
				(
					format!("{vars}/bulk"),
					json!({ "text": format!("URL={reference}") }),
				),
				(format!("{base}/stacks"), stack(reference)),
			] {
				let (status, answer) = call(&f.app, "POST", &uri, Some(token), Some(body)).await;
				assert_eq!(status.is_success(), allowed, "{uri}: {status} {answer}");
				if !allowed {
					assert!(answer.to_string().contains("read:sensitive"), "{answer}");
				}
			}
			let host = json!({ "key": "HOST", "value": "${{db.main.host}}" });
			post(&f.app, token, &vars, host).await;
		}
	}
}
