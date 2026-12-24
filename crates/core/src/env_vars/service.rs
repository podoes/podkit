//! Env var use cases shared by the JSON API and the web UI: authorize, then
//! scope, then validate, then touch the database.
//!
//! Values go in and never come out: callers get an [`EnvVarKey`], which has
//! no value, not even the encrypted one.

use std::collections::BTreeMap;

use sqlx::PgPool;

use crate::audit::{self, Diff, Target};
use crate::auth::permission::{Action, Resource, authorize};
use crate::error::{AppResult, ServerError};
use crate::ids::{ApplicationId, EnvVarId, ProjectId, TeamId, UserId};
use crate::shared_env::resolve;
use crate::state::AppState;
use crate::{databases, scope, shared_env, validate};

/// More pasted lines than this is almost certainly a mistake.
const MAX_BULK_LINES: usize = 500;

/// An env var as callers may see it: its name only.
#[derive(Debug, Clone)]
pub struct EnvVarKey {
	pub id: EnvVarId,
	pub application_id: ApplicationId,
	pub key: String,
}

impl From<&super::EnvVar> for EnvVarKey {
	fn from(e: &super::EnvVar) -> Self {
		Self {
			id: e.id,
			application_id: e.application_id,
			key: e.key.clone(),
		}
	}
}

fn check_key(key: &str) -> AppResult<()> {
	if validate::env_key(key) {
		Ok(())
	} else {
		Err(ServerError::Validation(
			"Name must be letters, digits and underscores, and not start with a digit.".to_owned(),
		))
	}
}

fn seal(s: &AppState, value: &str) -> AppResult<Vec<u8>> {
	s.secrets
		.encrypt(value)
		.map_err(|e| ServerError::Validation(format!("failed to encrypt value: {e}")))
}

/// Sets an env var, creating it or replacing its value; needs
/// `create env_var`. The value is not echoed back.
pub async fn upsert(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
	key: &str,
	value: &str,
) -> AppResult<EnvVarKey> {
	authorize(&s.db, user, team, Action::Create, Resource::EnvVar).await?;
	let app = scope::application(&s.db, team, project, app).await?;
	check_key(key)?;
	shared_env::service::authorize_refs(&s.db, user, team, [value]).await?;
	shared_env::service::validate_refs(&s.db, team, app.project_id, app.environment_id, key, value)
		.await?;
	let encrypted = seal(s, value)?;
	let env_var = super::upsert(&s.db, app.id, key, &encrypted).await?;
	audit::log(
		&s.db,
		user,
		team,
		"env_var.set",
		Target::new("env_var", env_var.id)
			.named(key)
			.in_project(project),
		Diff::new()
			.set("application_id", app.id.0)
			.set("key", key)
			.secret("value"),
	)
	.await;
	Ok(EnvVarKey::from(&env_var))
}

/// The keys of an application's env vars, ordered by key; needs
/// `read env_var`.
pub async fn list(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
) -> AppResult<Vec<EnvVarKey>> {
	authorize(db, user, team, Action::Read, Resource::EnvVar).await?;
	let app = scope::application(db, team, project, app).await?;
	let env_vars = super::list(db, app.id).await?;
	Ok(env_vars.iter().map(EnvVarKey::from).collect())
}

/// Deletes an env var of the application; needs `delete env_var`.
pub async fn remove(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
	id: EnvVarId,
) -> AppResult<EnvVarId> {
	authorize(db, user, team, Action::Delete, Resource::EnvVar).await?;
	let app = scope::application(db, team, project, app).await?;
	if !super::delete(db, app.id, id).await? {
		return Err(ServerError::EnvVarNotFound);
	}
	audit::log(
		db,
		user,
		team,
		"env_var.delete",
		Target::new("env_var", id).in_project(project),
		Diff::new().set("application_id", app.id.0),
	)
	.await;
	Ok(id)
}

/// What an application's variables resolve to, for a person to run something with.
#[derive(Default)]
pub struct Revealed {
	pub variables: BTreeMap<String, String>,
	/// The variables left out because they read a secret provider, which only a deploy does.
	pub unresolved: Vec<String>,
}

/// The values of the application's variables, its own and the shared ones it inherits, with
/// database and external references replaced. Each call is one `env.reveal` audit row.
///
/// Needs `read env_var` and `update env_var`, and for what the variables refer to, what
/// writing such a reference takes ([`shared_env::service::authorize_refs`]). The caller
/// checks that a token may reveal.
pub async fn reveal(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
) -> AppResult<Revealed> {
	authorize(&s.db, user, team, Action::Read, Resource::EnvVar).await?;
	authorize(&s.db, user, team, Action::Update, Resource::EnvVar).await?;
	let app = scope::application(&s.db, team, project, app).await?;
	let mut own = Vec::new();
	for row in super::list(&s.db, app.id).await? {
		let value = s.secrets.decrypt(&row.value).map_err(|e| {
			tracing::error!(
				application = app.id.0,
				"env var {} decrypt failed: {e}",
				row.key
			);
			ServerError::Internal
		})?;
		own.push((row.key, value));
	}
	shared_env::service::authorize_refs(&s.db, user, team, own.iter().map(|(_, v)| v.as_str()))
		.await?;
	let env = resolve::app_env(s, app.project_id, app.environment_id, own)
		.await
		.map_err(|e| ServerError::Validation(e.to_string()))?;
	let mut revealed = Revealed::default();
	for (key, value) in env {
		if resolve::holds_secret(&value) {
			revealed.unresolved.push(key);
		} else {
			revealed.variables.insert(key, value);
		}
	}
	audit::log(
		&s.db,
		user,
		team,
		"env.reveal",
		Target::new("application", app.id)
			.named(&app.slug)
			.in_project(project),
		Diff::new()
			.set(
				"keys",
				revealed.variables.keys().cloned().collect::<Vec<_>>(),
			)
			.secret("values"),
	)
	.await;
	Ok(revealed)
}

/// The variables of the application that hold a literal copy of a connection string of a
/// database in its environment: variable to database name. Needs `read env_var` and
/// `read database`. The values are read here and never leave the function.
pub async fn copies(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
) -> AppResult<BTreeMap<String, String>> {
	authorize(&s.db, user, team, Action::Read, Resource::EnvVar).await?;
	authorize(&s.db, user, team, Action::Read, Resource::Database).await?;
	let app = scope::application(&s.db, team, project, app).await?;
	let mut urls = Vec::new();
	for database in databases::list_by_environment(&s.db, app.environment_id).await? {
		if resolve::database_url_reference(&database.name).is_none() {
			continue;
		}
		let url = databases::internal_url(&s.secrets, &database).map_err(|e| {
			tracing::error!(database = database.id.0, "{e}");
			ServerError::Internal
		})?;
		urls.push((url, database.name));
	}
	if urls.is_empty() {
		return Ok(BTreeMap::new());
	}
	Ok(super::list(&s.db, app.id)
		.await?
		.into_iter()
		.filter_map(|var| {
			let value = s.secrets.decrypt(&var.value).ok()?;
			let (_, name) = urls.iter().find(|(url, _)| *url == value)?;
			Some((var.key, name.clone()))
		})
		.collect())
}

/// Swaps a variable's literal copy of a connection string for the reference to the database;
/// needs what [`copies`] and writing the reference with [`upsert`] need.
pub async fn convert(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
	id: EnvVarId,
) -> AppResult<EnvVarKey> {
	let copies = copies(s, user, team, project, app).await?;
	let var = list(&s.db, user, team, project, app)
		.await?
		.into_iter()
		.find(|v| v.id == id)
		.ok_or(ServerError::EnvVarNotFound)?;
	let reference = copies
		.get(&var.key)
		.and_then(|name| resolve::database_url_reference(name))
		.ok_or_else(|| {
			ServerError::Validation(format!(
				"{} no longer holds a database's connection string.",
				var.key
			))
		})?;
	upsert(s, user, team, project, app, &var.key, &reference).await
}

// --- bulk paste --------------------------------------------------------------

/// One line of a pasted `.env` that did not parse. It says what is wrong and
/// where, never what the line contained: it may be a secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineError {
	/// 1-based.
	pub line: usize,
	pub message: &'static str,
}

/// What a bulk paste did: how many variables it set, and the lines it skipped.
#[derive(Debug, Clone, Default)]
pub struct BulkReport {
	pub saved: usize,
	pub errors: Vec<LineError>,
}

fn unquote(value: &str) -> Option<&str> {
	let b = value.as_bytes();
	if b.len() >= 2 && matches!(b[0], b'"' | b'\'') && b[b.len() - 1] == b[0] {
		Some(&value[1..value.len() - 1])
	} else {
		None
	}
}

/// `(line number, key, value)` of each good line of a pasted `.env`.
type Entry = (usize, String, String);

/// Parses `.env` text. Blank lines and `#` comments are skipped; an optional
/// `export ` prefix is accepted. A value is either wrapped in matching quotes
/// (taken as is) or unquoted, where surrounding whitespace and a trailing
/// ` # comment` are dropped.
pub fn parse_dotenv(text: &str) -> (Vec<Entry>, Vec<LineError>) {
	let (mut entries, mut errors) = (Vec::new(), Vec::new());
	for (i, raw) in text.lines().enumerate() {
		let line = i + 1;
		let trimmed = raw.trim();
		if trimmed.is_empty() || trimmed.starts_with('#') {
			continue;
		}
		let trimmed = trimmed
			.strip_prefix("export ")
			.map_or(trimmed, str::trim_start);
		let Some((key, value)) = trimmed.split_once('=') else {
			errors.push(LineError {
				line,
				message: "expected KEY=VALUE",
			});
			continue;
		};
		let key = key.trim();
		if !validate::env_key(key) {
			errors.push(LineError {
				line,
				message: "the name may only use letters, digits and underscores, and not start with a digit",
			});
			continue;
		}
		let value = value.trim();
		let value = match unquote(value) {
			Some(inner) => inner,
			None => value.split(" #").next().unwrap_or(value).trim_end(),
		};
		entries.push((line, key.to_owned(), value.to_owned()));
	}
	(entries, errors)
}

/// Sets every valid line of a pasted `.env` and reports the others by line
/// number; needs `create env_var`. The valid lines are saved together, so a
/// database failure saves none of them.
pub async fn bulk_set(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
	text: &str,
) -> AppResult<BulkReport> {
	authorize(&s.db, user, team, Action::Create, Resource::EnvVar).await?;
	let app = scope::application(&s.db, team, project, app).await?;

	if text.lines().count() > MAX_BULK_LINES {
		return Err(ServerError::Validation(format!(
			"Paste at most {MAX_BULK_LINES} lines at a time."
		)));
	}
	let (entries, errors) = parse_dotenv(text);
	let values = entries.iter().map(|(_, _, value)| value.as_str());
	shared_env::service::authorize_refs(&s.db, user, team, values).await?;
	for (_, key, value) in &entries {
		shared_env::service::validate_refs(
			&s.db,
			team,
			app.project_id,
			app.environment_id,
			key,
			value,
		)
		.await?;
	}
	let mut tx = s.db.begin().await?;
	for (_, key, value) in &entries {
		let encrypted = seal(s, value)?;
		super::upsert(&mut *tx, app.id, key, &encrypted).await?;
	}
	tx.commit().await?;
	audit::log(
		&s.db,
		user,
		team,
		"env_var.bulk_set",
		Target::new("application", app.id)
			.named(&app.slug)
			.in_project(project),
		Diff::new()
			.set(
				"keys",
				entries
					.iter()
					.map(|(_, key, _)| key.clone())
					.collect::<Vec<_>>(),
			)
			.secret("values"),
	)
	.await;
	Ok(BulkReport {
		saved: entries.len(),
		errors,
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn parses_comments_quotes_and_export() {
		let text = "# comment\n\nA=1\nexport B = two words \nC=\"q # not comment\"\nD='x'\nE=v # trailing\nF=\n";
		let (entries, errors) = parse_dotenv(text);
		assert!(errors.is_empty(), "{errors:?}");
		let got: Vec<_> = entries
			.iter()
			.map(|(l, k, v)| (*l, k.as_str(), v.as_str()))
			.collect();
		assert_eq!(
			got,
			[
				(3, "A", "1"),
				(4, "B", "two words"),
				(5, "C", "q # not comment"),
				(6, "D", "x"),
				(7, "E", "v"),
				(8, "F", ""),
			]
		);
	}

	#[test]
	fn bad_lines_are_reported_by_number_without_their_content() {
		let (entries, errors) = parse_dotenv("OK=1\nnot a pair S3CR3T\n1BAD=2\n=3\nGOOD=4");
		assert_eq!(entries.len(), 2);
		assert_eq!(errors.iter().map(|e| e.line).collect::<Vec<_>>(), [2, 3, 4]);
		assert!(errors.iter().all(|e| !e.message.contains("S3CR3T")));
	}
}
