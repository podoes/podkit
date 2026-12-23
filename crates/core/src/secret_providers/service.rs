//! Provider use cases shared by the JSON API and the web UI: authorize, validate, then touch
//! the database, then the provider.

use std::collections::{BTreeMap, BTreeSet};

use sqlx::PgConnection;

use super::{Assignment, Client, Config, Failure, Kind, Provider, columns, open, segments};
use crate::audit::{self, Diff, Target};
use crate::auth::permission::{Action, Resource, authorize};
use crate::db::is_unique_violation;
use crate::error::{AppResult, ServerError};
use crate::ids::{EnvironmentId, ProjectId, SecretProviderId, TeamId, UserId};
use crate::shared_env::resolve::{self, RefScope};
use crate::state::AppState;

const NAME_CONSTRAINT: &str = "secret_providers_team_id_name_key";
const MAX_TEXT: usize = 500;
const MAX_CREDENTIAL: usize = 4096;
const INFISICAL_CLOUD: &str = "https://app.infisical.com";

/// What a provider is made from. `config.credential: None` on an update keeps the stored one,
/// unless the request moves the address or changes how it signs in.
pub struct Input {
	pub name: String,
	pub kind: Kind,
	pub config: Config,
	pub assignments: Vec<Assignment>,
}

/// A provider as it may be shown: everything but the credential.
pub struct View {
	pub provider: Provider,
	pub config: Config,
	pub has_credential: bool,
	pub assignments: Vec<Assignment>,
}

/// A saved provider and what the connection test found.
pub struct Saved {
	pub id: SecretProviderId,
	pub test: Result<(), Failure>,
}

fn invalid(message: &str) -> ServerError {
	ServerError::Validation(message.to_owned())
}

fn view(s: &AppState, provider: Provider, assignments: Vec<Assignment>) -> AppResult<View> {
	let mut config = open(&s.secrets, &provider)?;
	let has_credential = config.credential.take().is_some();
	Ok(View {
		provider,
		config,
		has_credential,
		assignments,
	})
}

async fn find(s: &AppState, team: TeamId, id: SecretProviderId) -> AppResult<Provider> {
	sqlx::query_as(concat!(
		"SELECT ",
		columns!(),
		" FROM secret_providers WHERE id = $1 AND team_id = $2"
	))
	.bind(id)
	.bind(team)
	.fetch_optional(&s.db)
	.await?
	.ok_or(ServerError::NotFound)
}

/// The team's providers by name; needs `read secret_provider`.
pub async fn list(s: &AppState, user: UserId, team: TeamId) -> AppResult<Vec<View>> {
	authorize(&s.db, user, team, Action::Read, Resource::SecretProvider).await?;
	let providers: Vec<Provider> = sqlx::query_as(concat!(
		"SELECT ",
		columns!(),
		" FROM secret_providers WHERE team_id = $1 ORDER BY name"
	))
	.bind(team)
	.fetch_all(&s.db)
	.await?;
	let rows: Vec<(SecretProviderId, Assignment)> = sqlx::query_as::<
		_,
		(SecretProviderId, i64, Option<i64>),
	>(
		"SELECT a.provider_id, a.project_id, a.environment_id FROM secret_provider_assignments a
		JOIN secret_providers p ON p.id = a.provider_id WHERE p.team_id = $1
		ORDER BY a.project_id, a.environment_id NULLS FIRST",
	)
	.bind(team)
	.fetch_all(&s.db)
	.await?
	.into_iter()
	.map(|(id, project, environment)| {
		(
			id,
			Assignment {
				project_id: ProjectId(project),
				environment_id: environment.map(EnvironmentId),
			},
		)
	})
	.collect();
	let mut by_provider: BTreeMap<i64, Vec<Assignment>> = BTreeMap::new();
	for (id, assignment) in rows {
		by_provider.entry(id.0).or_default().push(assignment);
	}
	providers
		.into_iter()
		.map(|p| {
			let assignments = by_provider.remove(&p.id.0).unwrap_or_default();
			view(s, p, assignments)
		})
		.collect()
}

fn plain(value: &str, what: &str, required: bool) -> AppResult<String> {
	let value = value.trim();
	if (required && value.is_empty())
		|| value.len() > MAX_TEXT
		|| !value.chars().all(|c| !c.is_control())
	{
		return Err(ServerError::Validation(format!("invalid {what}")));
	}
	Ok(value.to_owned())
}

fn path(value: &str, what: &str) -> AppResult<String> {
	let value = plain(value, what, false)?;
	let value = value.trim_matches('/');
	if !value.is_empty() && segments(value).is_err() {
		return Err(ServerError::Validation(format!("invalid {what}")));
	}
	Ok(value.to_owned())
}

/// The input's configuration, cleaned and holding only what its kind uses.
async fn checked(s: &AppState, kind: Kind, c: &Config) -> AppResult<Config> {
	let mut url = c.url.trim().trim_end_matches('/');
	if url.is_empty() && kind == Kind::Infisical {
		url = INFISICAL_CLOUD;
	}
	let parsed = s
		.outbound
		.vet_url(url)
		.await
		.map_err(|e| ServerError::Validation(format!("address: {e}")))?;
	if !parsed.username().is_empty()
		|| parsed.password().is_some()
		|| parsed.query().is_some()
		|| parsed.fragment().is_some()
	{
		return Err(invalid(
			"address: give the server only, without a user, a query or a fragment",
		));
	}
	let credential = c
		.credential
		.as_deref()
		.map(str::trim)
		.filter(|c| !c.is_empty());
	if credential.is_some_and(|c| c.len() > MAX_CREDENTIAL || c.chars().any(char::is_control)) {
		return Err(invalid("invalid credential"));
	}
	let mut out = Config {
		url: url.to_owned(),
		credential: credential.map(str::to_owned),
		..Config::default()
	};
	match kind {
		Kind::Vault | Kind::Openbao => {
			out.mount = path(&c.mount, "mount")?;
			if out.mount.is_empty() {
				"secret".clone_into(&mut out.mount);
			}
			out.prefix = path(&c.prefix, "prefix")?;
			out.namespace = path(&c.namespace, "namespace")?;
			if !out.namespace.is_ascii() {
				return Err(invalid("invalid namespace"));
			}
			out.role_id = plain(&c.role_id, "role id", false)?;
		}
		Kind::Infisical => {
			out.client_id = plain(&c.client_id, "client id", true)?;
			out.project_id = plain(&c.project_id, "project id", true)?;
			out.environment = plain(&c.environment, "environment", true)?;
			out.path = path(&c.path, "folder")?;
		}
	}
	Ok(out)
}

fn name(raw: &str) -> AppResult<String> {
	let name = raw.trim();
	let ok = (1..=60).contains(&name.len())
		&& name
			.chars()
			.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
	if ok {
		Ok(name.to_owned())
	} else {
		Err(invalid(
			"The name is 1 to 60 letters, digits, '_' or '-': references are written with it.",
		))
	}
}

async fn assign(
	conn: &mut PgConnection,
	team: TeamId,
	id: SecretProviderId,
	assignments: &[Assignment],
) -> AppResult<()> {
	sqlx::query("DELETE FROM secret_provider_assignments WHERE provider_id = $1")
		.bind(id)
		.execute(&mut *conn)
		.await?;
	for (i, a) in assignments.iter().enumerate() {
		if assignments[..i].contains(a) {
			continue;
		}
		let done = sqlx::query(
			"INSERT INTO secret_provider_assignments (provider_id, project_id, environment_id)
			SELECT $1, p.id, $4 FROM projects p WHERE p.id = $2 AND p.team_id = $3
				AND ($4::bigint IS NULL OR EXISTS
					(SELECT 1 FROM environments e WHERE e.id = $4 AND e.project_id = p.id))",
		)
		.bind(id)
		.bind(a.project_id)
		.bind(team)
		.bind(a.environment_id)
		.execute(&mut *conn)
		.await?;
		if done.rows_affected() == 0 {
			return Err(invalid("That project or environment is not this team's."));
		}
	}
	Ok(())
}

fn seal(s: &AppState, config: &Config) -> AppResult<Vec<u8>> {
	let text = serde_json::to_string(config).map_err(|_| ServerError::Internal)?;
	s.secrets.encrypt(&text).map_err(|e| {
		tracing::error!("cannot encrypt a secret provider: {e}");
		ServerError::Internal
	})
}

fn diff(name: &str, kind: Kind, config: &Config, new_credential: bool) -> Diff {
	let diff = Diff::new()
		.set("name", name.to_owned())
		.set("kind", kind.as_str())
		.set("url", config.url.clone());
	if new_credential {
		diff.secret("credential")
	} else {
		diff
	}
}

async fn record(
	s: &AppState,
	user: UserId,
	team: TeamId,
	action: &str,
	id: SecretProviderId,
	name: &str,
	diff: Diff,
) {
	let target = Target::new("secret_provider", id).named(name);
	audit::log(&s.db, user, team, action, target, diff).await;
}

fn conflict(e: sqlx::Error) -> ServerError {
	if is_unique_violation(&e, NAME_CONSTRAINT) {
		ServerError::Conflict("a secret provider with that name exists".to_owned())
	} else {
		e.into()
	}
}

/// Connects with the stored configuration and keeps what came of it.
async fn run_test(s: &AppState, provider: &Provider) -> AppResult<Result<(), Failure>> {
	let config = open(&s.secrets, provider)?;
	let found = Client::new(&s.outbound, provider.kind, config).test().await;
	sqlx::query("UPDATE secret_providers SET checked_at = NOW(), check_failure = $2 WHERE id = $1")
		.bind(provider.id)
		.bind(found.err().map(|f| f.to_string()))
		.execute(&s.db)
		.await?;
	Ok(found)
}

/// Saves a provider and tests it; needs `create secret_provider`.
///
/// # Errors
/// `Forbidden`, `Validation`, `Conflict` for a name the team already uses.
pub async fn create(s: &AppState, user: UserId, team: TeamId, input: Input) -> AppResult<Saved> {
	authorize(&s.db, user, team, Action::Create, Resource::SecretProvider).await?;
	let name = name(&input.name)?;
	let config = checked(s, input.kind, &input.config).await?;
	if config.credential.is_none() {
		return Err(invalid("Give the token or secret to sign in with."));
	}
	let mut tx = s.db.begin().await?;
	let provider: Provider = sqlx::query_as(concat!(
		"INSERT INTO secret_providers (id, team_id, name, kind, config)
		VALUES ($1, $2, $3, $4, $5) RETURNING ",
		columns!()
	))
	.bind(SecretProviderId::generate())
	.bind(team)
	.bind(&name)
	.bind(input.kind)
	.bind(seal(s, &config)?)
	.fetch_one(&mut *tx)
	.await
	.map_err(conflict)?;
	assign(&mut tx, team, provider.id, &input.assignments).await?;
	tx.commit().await?;
	let diff = diff(&name, input.kind, &config, true);
	record(
		s,
		user,
		team,
		"secret_provider.create",
		provider.id,
		&name,
		diff,
	)
	.await;
	Ok(Saved {
		id: provider.id,
		test: run_test(s, &provider).await?,
	})
}

/// Changes a provider and tests it; needs `update secret_provider`.
///
/// # Errors
/// As [`create`], and `NotFound`.
pub async fn update(
	s: &AppState,
	user: UserId,
	team: TeamId,
	id: SecretProviderId,
	input: Input,
) -> AppResult<Saved> {
	authorize(&s.db, user, team, Action::Update, Resource::SecretProvider).await?;
	let current = find(s, team, id).await?;
	let before = open(&s.secrets, &current)?;
	let name = name(&input.name)?;
	let mut config = checked(s, input.kind, &input.config).await?;
	let new_credential = config.credential.is_some();
	// A stored credential goes only where it was saved for, and only the way it was.
	if !new_credential
		&& !crate::net::destination::moved(Some(&before.url), Some(&config.url))
		&& current.kind == input.kind
		&& before.role_id.is_empty() == config.role_id.is_empty()
		&& before.client_id == config.client_id
	{
		config.credential = before.credential;
	}
	let mut tx = s.db.begin().await?;
	let provider: Provider = sqlx::query_as(concat!(
		"UPDATE secret_providers SET name = $3, kind = $4, config = $5, updated_at = NOW()
		WHERE id = $1 AND team_id = $2 RETURNING ",
		columns!()
	))
	.bind(id)
	.bind(team)
	.bind(&name)
	.bind(input.kind)
	.bind(seal(s, &config)?)
	.fetch_one(&mut *tx)
	.await
	.map_err(conflict)?;
	assign(&mut tx, team, id, &input.assignments).await?;
	tx.commit().await?;
	let diff = diff(&name, input.kind, &config, new_credential);
	record(s, user, team, "secret_provider.update", id, &name, diff).await;
	Ok(Saved {
		id,
		test: run_test(s, &provider).await?,
	})
}

/// Removes a provider; references to it fail from the next deploy on. Needs
/// `delete secret_provider`.
///
/// # Errors
/// `Forbidden`, `NotFound`.
pub async fn remove(
	s: &AppState,
	user: UserId,
	team: TeamId,
	id: SecretProviderId,
) -> AppResult<String> {
	authorize(&s.db, user, team, Action::Delete, Resource::SecretProvider).await?;
	let provider = find(s, team, id).await?;
	sqlx::query("DELETE FROM secret_providers WHERE id = $1")
		.bind(id)
		.execute(&s.db)
		.await?;
	let diff = Diff::new().set("name", provider.name.clone());
	record(
		s,
		user,
		team,
		"secret_provider.delete",
		id,
		&provider.name,
		diff,
	)
	.await;
	Ok(provider.name)
}

/// Tests the stored provider, or with `reference` whether that secret is there (its value is
/// never returned); needs `update secret_provider`.
///
/// # Errors
/// `Forbidden`, `NotFound`.
pub async fn test(
	s: &AppState,
	user: UserId,
	team: TeamId,
	id: SecretProviderId,
	reference: Option<&str>,
) -> AppResult<Result<(), Failure>> {
	authorize(&s.db, user, team, Action::Update, Resource::SecretProvider).await?;
	let provider = find(s, team, id).await?;
	let found = match reference {
		None => run_test(s, &provider).await?,
		Some(reference) => {
			let config = open(&s.secrets, &provider)?;
			Client::new(&s.outbound, provider.kind, config)
				.get(reference.trim())
				.await
				.map(|_| ())
		}
	};
	let mut diff = Diff::new().set("found", found.is_ok());
	if let Some(reference) = reference {
		diff = diff.set("reference", reference.trim().to_owned());
	}
	record(
		s,
		user,
		team,
		"secret_provider.test",
		id,
		&provider.name,
		diff,
	)
	.await;
	Ok(found)
}

/// The names the provider lists under `dir`, for the editor's suggestions; needs
/// `read secret_provider`. Empty when the provider is assigned nowhere or will not list
/// (a token without the permission, a provider that is down).
///
/// # Errors
/// `Forbidden`.
pub async fn names(
	s: &AppState,
	user: UserId,
	team: TeamId,
	name: &str,
	dir: &str,
) -> AppResult<Vec<String>> {
	authorize(&s.db, user, team, Action::Read, Resource::SecretProvider).await?;
	let Some(provider) = super::find_by_name(&s.db, team, name).await? else {
		return Ok(Vec::new());
	};
	let assigned: bool = sqlx::query_scalar(
		"SELECT EXISTS (SELECT 1 FROM secret_provider_assignments WHERE provider_id = $1)",
	)
	.bind(provider.id)
	.fetch_one(&s.db)
	.await?;
	if !assigned {
		return Ok(Vec::new());
	}
	let config = open(&s.secrets, &provider)?;
	Ok(Client::new(&s.outbound, provider.kind, config)
		.list(dir)
		.await
		.unwrap_or_default())
}

/// Tests settings that are not saved; needs `create secret_provider`. The credential must be
/// in them: a stored one is sent nowhere but where it was saved for.
///
/// # Errors
/// `Forbidden`, `Validation`.
pub async fn test_draft(
	s: &AppState,
	user: UserId,
	team: TeamId,
	input: &Input,
) -> AppResult<Result<(), Failure>> {
	authorize(&s.db, user, team, Action::Create, Resource::SecretProvider).await?;
	let config = checked(s, input.kind, &input.config).await?;
	Ok(Client::new(&s.outbound, input.kind, config).test().await)
}

/// How many variables of the team (application and shared ones) read from each provider,
/// by its name; needs `read secret_provider`.
///
/// # Errors
/// `Forbidden`.
pub async fn usage(s: &AppState, user: UserId, team: TeamId) -> AppResult<BTreeMap<String, usize>> {
	authorize(&s.db, user, team, Action::Read, Resource::SecretProvider).await?;
	let sealed: Vec<Vec<u8>> = sqlx::query_scalar(
		"SELECT e.value FROM env_vars e JOIN applications a ON a.id = e.application_id
			JOIN projects p ON p.id = a.project_id WHERE p.team_id = $1
		UNION ALL SELECT value FROM shared_env_vars WHERE team_id = $1
		UNION ALL SELECT v.value FROM external_vars v
			JOIN external_resources r ON r.id = v.resource_id
			JOIN environments e ON e.id = r.environment_id
			JOIN projects p ON p.id = e.project_id
			WHERE p.team_id = $1 AND v.source = 'secret'",
	)
	.bind(team)
	.fetch_all(&s.db)
	.await?;
	let mut counts = BTreeMap::new();
	for value in sealed {
		let Ok(value) = s.secrets.decrypt(&value) else {
			continue;
		};
		let providers: BTreeSet<&str> = resolve::refs(&value)
			.into_iter()
			.filter(|r| r.scope == RefScope::Secret)
			.map(|r| r.name)
			.collect();
		for name in providers {
			*counts.entry(name.to_owned()).or_insert(0) += 1;
		}
	}
	Ok(counts)
}

/// The names of the providers a resource of `environment` may use (any assigned one without
/// a place), for suggestions; needs `read secret_provider`.
///
/// # Errors
/// `Forbidden`.
pub async fn usable(
	s: &AppState,
	user: UserId,
	team: TeamId,
	place: Option<(ProjectId, EnvironmentId)>,
) -> AppResult<Vec<String>> {
	authorize(&s.db, user, team, Action::Read, Resource::SecretProvider).await?;
	Ok(sqlx::query_scalar(
		"SELECT DISTINCT p.name FROM secret_providers p
		JOIN secret_provider_assignments a ON a.provider_id = p.id
		WHERE p.team_id = $1 AND ($2::bigint IS NULL
			OR (a.project_id = $2 AND (a.environment_id IS NULL OR a.environment_id = $3)))
		ORDER BY p.name",
	)
	.bind(team)
	.bind(place.map(|p| p.0))
	.bind(place.map(|p| p.1))
	.fetch_all(&s.db)
	.await?)
}
