//! What one job reads from the providers. The job worker runs every job inside a [`scope`];
//! the resolver fetches secret references only there, so a spec built for a page (the deploy
//! diff, a Quadlet view, a validation) keeps the references as they are written and asks no
//! provider for anything.
//!
//! A job reads each reference once. Logins last for one [`Session::fetch`].

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use super::redact::Redactor;
use super::{Client, assigned, find_by_name, open};
use crate::audit::{self, ActorKind, Ctx, Diff, Target};
use crate::ids::{DeploymentId, EnvironmentId, ProjectId, SecretProviderId, TeamId, UserId};
use crate::shared_env::resolve::{Reference, ResolveError};
use crate::state::AppState;

tokio::task_local! {
	static CURRENT: Arc<Session>;
}

/// Runs `work` as a job that may read secrets into `session`.
pub async fn scope<F: Future>(session: Arc<Session>, work: F) -> F::Output {
	CURRENT.scope(session, work).await
}

/// The session of the running job; `None` outside one.
#[must_use]
pub fn current() -> Option<Arc<Session>> {
	CURRENT.try_with(Arc::clone).ok()
}

struct Read {
	/// `<provider>.<ref>`, for the audit entry.
	name: String,
	value: String,
	version: Option<i64>,
}

#[derive(Default)]
struct State {
	read: HashMap<(SecretProviderId, String), Read>,
	/// Variable, what it resolved to, and the same with the references left in.
	templates: Vec<(String, String, String)>,
}

#[derive(Default)]
pub struct Session {
	state: Mutex<State>,
	/// Every value read, for the job's log.
	redactor: Redactor,
}

/// Fetched values by provider name and reference.
pub type Values = HashMap<(String, String), String>;

impl Session {
	#[must_use]
	pub fn redactor(&self) -> Redactor {
		self.redactor.clone()
	}

	fn state(&self) -> std::sync::MutexGuard<'_, State> {
		self.state.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// The values of `wanted` (who refers, and the reference) for a resource of
	/// `environment`. Each provider must be assigned there; that is checked before anything
	/// is sent to it.
	///
	/// # Errors
	/// The first reference that cannot be read, and why; never with what the provider said.
	pub async fn fetch(
		&self,
		s: &AppState,
		project: ProjectId,
		environment: EnvironmentId,
		wanted: &[(String, Reference<'_>)],
	) -> Result<Values, ResolveError> {
		let mut values = Values::new();
		if wanted.is_empty() {
			return Ok(values);
		}
		let team: TeamId = sqlx::query_scalar("SELECT team_id FROM projects WHERE id = $1")
			.bind(project)
			.fetch_one(&s.db)
			.await?;
		let mut clients: HashMap<SecretProviderId, Client> = HashMap::new();
		for (owner, reference) in wanted {
			let Some(path) = reference.field else {
				continue;
			};
			let key = (reference.name.to_owned(), path.to_owned());
			if values.contains_key(&key) {
				continue;
			}
			let refused = |reason: String| ResolveError::Secret {
				owner: owner.clone(),
				reference: reference.to_string(),
				reason,
			};
			let provider = find_by_name(&s.db, team, reference.name)
				.await?
				.ok_or_else(|| refused("the team has no secret provider of that name".into()))?;
			if !assigned(&s.db, provider.id, project, environment).await? {
				let name: String =
					sqlx::query_scalar("SELECT name FROM environments WHERE id = $1")
						.bind(environment)
						.fetch_one(&s.db)
						.await?;
				return Err(refused(format!(
					"the provider {} is not enabled for the environment {name} of this project",
					provider.name
				)));
			}
			let cached = self
				.state()
				.read
				.get(&(provider.id, path.to_owned()))
				.map(|read| read.value.clone());
			let value = if let Some(value) = cached {
				value
			} else {
				let client = match clients.entry(provider.id) {
					std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
					std::collections::hash_map::Entry::Vacant(e) => {
						let config = open(&s.secrets, &provider)
							.map_err(|_| refused("the provider cannot be opened".into()))?;
						e.insert(Client::new(&s.outbound, provider.kind, config))
					}
				};
				let secret = client.get(path).await.map_err(|f| refused(f.to_string()))?;
				self.redactor.add(&secret.value);
				self.state().read.insert(
					(provider.id, path.to_owned()),
					Read {
						name: format!("{}.{path}", provider.name),
						value: secret.value.clone(),
						version: secret.version,
					},
				);
				secret.value
			};
			values.insert(key, value);
		}
		Ok(values)
	}

	/// Remembers that the variable `key` resolved to `resolved` and reads `template`.
	pub fn note(&self, key: &str, resolved: String, template: String) {
		self.state()
			.templates
			.push((key.to_owned(), resolved, template));
	}

	/// The variables that hold a secret: name, value and the text with the references in.
	/// What a deployment keeps of them tags the text, so that the deploy diff, which
	/// fetches nothing, compares like with like; [`super::drift`] watches the values.
	#[must_use]
	pub fn templates(&self) -> Vec<(String, String, String)> {
		self.state().templates.clone()
	}

	/// Keeps what `deployment` read: a keyed tag per reference, and an audit entry naming them.
	///
	/// # Errors
	/// The database fails.
	pub async fn record(
		&self,
		s: &AppState,
		team: TeamId,
		project: ProjectId,
		deployment: DeploymentId,
		application: crate::ids::ApplicationId,
	) -> Result<(), sqlx::Error> {
		let rows: Vec<(SecretProviderId, String, String, Option<i64>, String)> = self
			.state()
			.read
			.iter()
			.map(|((provider, path), read)| {
				(
					*provider,
					path.clone(),
					value_mac(&s.secrets, &read.value),
					read.version,
					read.name.clone(),
				)
			})
			.collect();
		if rows.is_empty() {
			return Ok(());
		}
		for (provider, path, mac, version, _) in &rows {
			sqlx::query(
				"INSERT INTO deployment_secret_refs (deployment_id, provider_id, ref, mac, version)
				VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING",
			)
			.bind(deployment)
			.bind(provider)
			.bind(path)
			.bind(mac)
			.bind(version)
			.execute(&s.db)
			.await?;
		}
		let user: Option<UserId> =
			sqlx::query_scalar("SELECT triggered_by FROM deployments WHERE id = $1")
				.bind(deployment)
				.fetch_one(&s.db)
				.await?;
		let mut names: Vec<&str> = rows.iter().map(|r| r.4.as_str()).collect();
		names.sort_unstable();
		audit::record(
			&s.db,
			&Ctx {
				team,
				user,
				token: None,
				kind: ActorKind::System,
				ip: None,
				user_agent: None,
			},
			"app.deploy.secrets",
			Target::new("application", application).in_project(project),
			Diff::new()
				.set("deployment_id", deployment.0)
				.set("references", names.join(", ")),
		)
		.await;
		Ok(())
	}
}

/// How a value read from a provider is kept: a tag keyed with the instance's secret.
#[must_use]
pub(crate) fn value_mac(secrets: &crypto::age::SecretBox, value: &str) -> String {
	secrets.tag("secret-ref", value)
}
