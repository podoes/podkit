//! The resolver: what an application or stack really gets. Every `DeploySpec` builder goes
//! through [`app_env`] or [`stack_inputs`], so the precedence lives in one place:
//! team < project < environment < the resource's own variables.
//!
//! A value of the resource may hold references, `${{<scope>.<name>[.<field>]}}`:
//! `${{shared.KEY}}` is what the shared layers resolve for `KEY`, `${{db.<name>.url}}` (also
//! `host`, `port`, `user`, `password`, `name`) is read from the database of that name in the
//! resource's own environment. Text of an unknown scope is left as it is. A reference that
//! names nothing is an error, never an empty string. What replaces a reference is never
//! scanned again, and shared values themselves are literal.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crypto::age::SecretBox;
use sqlx::PgPool;
use thiserror::Error;

use super::{Level, SharedVar, visible};
use crate::databases::{self, Database, engines};
use crate::ids::{EnvironmentId, ProjectId, TeamId};
use crate::state::AppState;

#[derive(Debug, Error)]
pub enum ResolveError {
	#[error("failed to load shared variables: {0}")]
	Db(#[from] sqlx::Error),
	#[error("failed to decrypt shared variable {0}")]
	Decrypt(String),
	#[error("{}", describe_missing(.owner, .keys))]
	Missing { owner: String, keys: Vec<String> },
	#[error("{owner} refers to {reference}, but this environment has no database of that name")]
	NoDatabase { owner: String, reference: String },
	#[error(
		"{owner} refers to {reference}: a database reference ends in .url, .host, .port, .user, .password or .name"
	)]
	DatabaseField { owner: String, reference: String },
}

fn describe_missing(owner: &str, keys: &[String]) -> String {
	let list = keys
		.iter()
		.map(|k| format!("${{{{shared.{k}}}}}"))
		.collect::<Vec<_>>()
		.join(", ");
	format!(
		"{owner} refers to {list}, which no shared variable sets at the team, project or environment level"
	)
}

/// A shared variable after precedence: the value that wins and where it came from.
#[derive(Debug, Clone)]
pub struct Resolved {
	pub key: String,
	pub value: String,
	#[allow(
		dead_code,
		reason = "read by tests and by the cards that show where a value comes from"
	)]
	pub level: Level,
}

/// What a reference reads from. A new scope is an arm here, in `parse` and in the lookup of
/// [`app_env`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefScope {
	Shared,
	Db,
}

/// One `${{<scope>.<name>[.<field>]}}` of a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reference<'a> {
	pub scope: RefScope,
	pub name: &'a str,
	pub field: Option<&'a str>,
}

impl Reference<'_> {
	/// Whether what it reads holds a database's password.
	#[must_use]
	pub fn reads_password(&self) -> bool {
		self.scope == RefScope::Db && !matches!(self.field, Some("host" | "port" | "user" | "name"))
	}
}

impl fmt::Display for Reference<'_> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		let scope = match self.scope {
			RefScope::Shared => "shared",
			RefScope::Db => "db",
		};
		write!(f, "${{{{{scope}.{}", self.name)?;
		if let Some(field) = self.field {
			write!(f, ".{field}")?;
		}
		f.write_str("}}")
	}
}

/// What stands between the braces; `None` leaves the text as it is.
fn parse(body: &str) -> Option<Reference<'_>> {
	if body.contains(|c: char| c == '{' || c == '}' || c.is_control()) {
		return None;
	}
	let (scope, rest) = body.split_once('.')?;
	let (scope, name, field) = match scope {
		"shared" => {
			let plain = rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
			(RefScope::Shared, plain.then_some(rest)?, None)
		}
		// A database's name may hold dots, so the field is what follows the last one.
		"db" => match rest.rsplit_once('.') {
			Some((name, field)) => (RefScope::Db, name, Some(field)),
			None => (RefScope::Db, rest, None),
		},
		_ => return None,
	};
	(!name.is_empty()).then_some(Reference { scope, name, field })
}

/// Calls `f` with each reference; when it returns `Some`, that text replaces the reference.
/// Returns the (possibly rewritten) text.
fn scan<'a>(text: &'a str, mut f: impl FnMut(Reference<'a>) -> Option<String>) -> String {
	const OPEN: &str = "${{";
	const CLOSE: &str = "}}";
	let mut out = String::with_capacity(text.len());
	let mut rest = text;
	while let Some(at) = rest.find(OPEN) {
		out.push_str(&rest[..at]);
		let after = &rest[at + OPEN.len()..];
		let parsed = after
			.find(CLOSE)
			.and_then(|end| Some((parse(after[..end].trim())?, end + CLOSE.len())));
		if let Some((reference, len)) = parsed {
			match f(reference) {
				Some(value) => out.push_str(&value),
				None => out.push_str(&rest[at..at + OPEN.len() + len]),
			}
			rest = &after[len..];
		} else {
			out.push_str(OPEN);
			rest = after;
		}
	}
	out.push_str(rest);
	out
}

/// The references in `text`, in order, each once.
#[must_use]
pub fn refs(text: &str) -> Vec<Reference<'_>> {
	let mut found = Vec::new();
	if text.contains("${{") {
		scan(text, |r| {
			if !found.contains(&r) {
				found.push(r);
			}
			None
		});
	}
	found
}

/// Whether `text` refers to the database called `name`.
#[must_use]
pub fn refers_to_database(text: &str, name: &str) -> bool {
	refs(text)
		.iter()
		.any(|r| r.scope == RefScope::Db && r.name == name)
}

/// `${{db.<name>.url}}` of a database called `name`; `None` for a name that no reference can
/// hold (only rows made before such names were refused).
#[must_use]
pub fn database_url_reference(name: &str) -> Option<String> {
	let text = Reference {
		scope: RefScope::Db,
		name,
		field: Some("url"),
	}
	.to_string();
	refers_to_database(&text, name).then_some(text)
}

/// `text` with the database references renamed by `renames` (old, new); `None` when none is.
#[must_use]
pub fn rename_databases(text: &str, moves: &[(&str, String)]) -> Option<String> {
	let mut renamed = false;
	let out = scan(text, |r| {
		let (_, new) = moves
			.iter()
			.find(|(old, _)| r.scope == RefScope::Db && *old == r.name)?;
		renamed = true;
		Some(Reference { name: new, ..r }.to_string())
	});
	renamed.then_some(out)
}

/// `text` with every reference replaced by what `lookup` gives for it.
///
/// # Errors
/// The references it gave nothing for, when there are any.
pub fn substitute<'a>(
	text: &'a str,
	mut lookup: impl FnMut(Reference<'a>) -> Option<String>,
) -> Result<String, Vec<Reference<'a>>> {
	let mut missing = Vec::new();
	let out = scan(text, |r| {
		let value = lookup(r);
		if value.is_none() && !missing.contains(&r) {
			missing.push(r);
		}
		value
	});
	if missing.is_empty() {
		Ok(out)
	} else {
		Err(missing)
	}
}

/// The databases of `environment` that `own` refers to, with what each reference field reads.
/// No query when nothing refers to one.
async fn referenced_databases(
	s: &AppState,
	environment: EnvironmentId,
	own: &[(String, String)],
) -> Result<Vec<(String, [(&'static str, String); 6])>, ResolveError> {
	let names: BTreeSet<&str> = own
		.iter()
		.flat_map(|(_, value)| refs(value))
		.filter(|r| r.scope == RefScope::Db)
		.map(|r| r.name)
		.collect();
	if names.is_empty() {
		return Ok(Vec::new());
	}
	let names: Vec<&str> = names.into_iter().collect();
	let rows: Vec<Database> = sqlx::query_as(
		"SELECT * FROM databases
		 WHERE environment_id = $1 AND name = ANY($2) AND status <> 'deleting'",
	)
	.bind(environment)
	.bind(names)
	.fetch_all(&s.db)
	.await?;
	rows.into_iter()
		.map(|database| {
			let c = databases::decrypt_credentials(&s.secrets, &database).map_err(|e| {
				tracing::error!(database = database.id.0, "{e}");
				ResolveError::Decrypt(format!("credentials of database {}", database.name))
			})?;
			let spec = engines::spec(database.engine());
			let host = databases::internal_host(database.id);
			let fields = [
				("url", spec.url(&host, spec.port, &c)),
				("host", host),
				("port", spec.port.to_string()),
				("user", c.username),
				("password", c.password),
				("name", c.database),
			];
			Ok((database.name, fields))
		})
		.collect()
}

/// The winning row per key of `rows` (lowest precedence first), with values decrypted.
fn merge(secrets: &SecretBox, rows: Vec<SharedVar>) -> Result<Vec<Resolved>, ResolveError> {
	let mut by_key: BTreeMap<String, Resolved> = BTreeMap::new();
	for row in rows {
		let value = secrets.decrypt(&row.value).map_err(|e| {
			tracing::error!(shared_var = row.id.0, "shared variable decrypt failed: {e}");
			ResolveError::Decrypt(row.key.clone())
		})?;
		by_key.insert(
			row.key.clone(),
			Resolved {
				level: row.level(),
				key: row.key,
				value,
			},
		);
	}
	Ok(by_key.into_values().collect())
}

/// The shared variables that apply to a resource of `environment`, after precedence,
/// ordered by key.
pub async fn shared(
	db: &PgPool,
	secrets: &SecretBox,
	team: TeamId,
	project: ProjectId,
	environment: EnvironmentId,
) -> Result<Vec<Resolved>, ResolveError> {
	merge(
		secrets,
		crate::previews::policy::restrict_shared(
			db,
			environment,
			visible(db, team, project, environment).await?,
		)
		.await?,
	)
}

/// The names of the shared variables that apply to a resource (no decryption).
pub async fn shared_keys(
	db: &PgPool,
	team: TeamId,
	project: ProjectId,
	environment: EnvironmentId,
) -> Result<BTreeSet<String>, sqlx::Error> {
	Ok(visible(db, team, project, environment)
		.await?
		.into_iter()
		.map(|r| r.key)
		.collect())
}

async fn team_of(db: &PgPool, project: ProjectId) -> Result<TeamId, sqlx::Error> {
	sqlx::query_scalar("SELECT team_id FROM projects WHERE id = $1")
		.bind(project)
		.fetch_one(db)
		.await
}

/// The environment of an application: the shared variables it inherits, then its own
/// (decrypted, in `own`) on top. A reference in an own value is replaced; a key set in
/// both is the application's. Databases are looked up in `environment` only.
pub async fn app_env(
	s: &AppState,
	project: ProjectId,
	environment: EnvironmentId,
	own: Vec<(String, String)>,
) -> Result<Vec<(String, String)>, ResolveError> {
	let team = team_of(&s.db, project).await?;
	let shared = shared(&s.db, &s.secrets, team, project, environment).await?;
	let lookup: BTreeMap<String, String> = shared
		.iter()
		.map(|r| (r.key.clone(), r.value.clone()))
		.collect();

	let databases = referenced_databases(s, environment, &own).await?;

	let mut out: Vec<(String, String)> = shared
		.into_iter()
		.filter(|r| !own.iter().any(|(k, _)| *k == r.key))
		.map(|r| (r.key, r.value))
		.collect();
	for (key, value) in own {
		let value = substitute(&value, |r| match r.scope {
			RefScope::Shared => lookup.get(r.name).cloned(),
			RefScope::Db => {
				let (_, fields) = databases.iter().find(|(name, _)| name == r.name)?;
				let (_, value) = fields.iter().find(|(f, _)| Some(*f) == r.field)?;
				Some(value.clone())
			}
		})
		.map_err(|missing| {
			let owner = format!("env var {key}");
			match missing.iter().find(|r| r.scope == RefScope::Db) {
				Some(r) if databases.iter().any(|(name, _)| name == r.name) => {
					ResolveError::DatabaseField {
						owner,
						reference: r.to_string(),
					}
				}
				Some(r) => ResolveError::NoDatabase {
					owner,
					reference: r.to_string(),
				},
				None => ResolveError::Missing {
					owner,
					keys: missing.iter().map(|r| r.name.to_owned()).collect(),
				},
			}
		})?;
		out.push((key, value));
	}
	Ok(out)
}

/// The variables a resource gets that has no variables of its own to resolve: the shared ones
/// below `fixed`, which are podkit's to set (an engine's credentials, a launch flag) and win
/// as they are. Nothing in `fixed` is scanned for references.
pub async fn inherited_env(
	s: &AppState,
	project: ProjectId,
	environment: EnvironmentId,
	fixed: Vec<(String, String)>,
) -> Result<Vec<(String, String)>, ResolveError> {
	let team = team_of(&s.db, project).await?;
	let mut out: Vec<(String, String)> = shared(&s.db, &s.secrets, team, project, environment)
		.await?
		.into_iter()
		.filter(|r| !fixed.iter().any(|(k, _)| *k == r.key))
		.map(|r| (r.key, r.value))
		.collect();
	out.extend(fixed);
	Ok(out)
}

/// The variables a stack's compose file is interpolated with: the shared ones below the
/// stack's own, which win. References in the stack's values are replaced.
pub async fn stack_inputs(
	s: &AppState,
	project: ProjectId,
	environment: EnvironmentId,
	own: BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, ResolveError> {
	let out = app_env(s, project, environment, own.into_iter().collect()).await?;
	Ok(out.into_iter().collect())
}

#[cfg(test)]
mod tests {
	use super::*;

	fn shared<'a>(pairs: &'a [(&str, &str)]) -> impl Fn(Reference<'_>) -> Option<String> + 'a {
		|r| {
			(r.scope == RefScope::Shared)
				.then(|| pairs.iter().find(|(k, _)| *k == r.name))
				.flatten()
				.map(|(_, v)| (*v).to_owned())
		}
	}

	#[test]
	fn references_are_replaced_with_or_without_spaces() {
		let pairs = [("KEY", "abc"), ("OTHER_1", "x")];
		assert_eq!(
			substitute("a-${{shared.KEY}}-${{ shared.OTHER_1 }}!", shared(&pairs)).unwrap(),
			"a-abc-x!"
		);
	}

	#[test]
	fn missing_references_are_listed_once() {
		let err = substitute("${{shared.A}} ${{shared.B}} ${{shared.A}}", |_| None).unwrap_err();
		assert_eq!(err.iter().map(|r| r.name).collect::<Vec<_>>(), ["A", "B"]);
	}

	#[test]
	fn other_text_is_left_alone() {
		for text in [
			"${KEY}",
			"${{secrets.KEY}}",
			"${{secret.vault.team/app:key@1}}",
			"${{shared.}}",
			"${{shared.KEY.url}}",
			"${{shared.KEY",
			"${{db.}}",
			"${{",
			"$${{",
			"plain",
		] {
			assert_eq!(
				substitute(text, |_| Some("!".to_owned())).unwrap(),
				text,
				"{text}"
			);
		}
	}

	#[test]
	fn a_database_name_may_hold_dots_and_spaces() {
		let text = "x${{db.shop v1.2 (main).url}} ${{ db.pg.host }}";
		let read: Vec<_> = refs(text).iter().map(|r| (r.name, r.field)).collect();
		assert_eq!(
			read,
			[("shop v1.2 (main)", Some("url")), ("pg", Some("host"))]
		);
		assert_eq!(
			database_url_reference("shop v1.2").as_deref(),
			Some("${{db.shop v1.2.url}}")
		);
		assert_eq!(database_url_reference("a}}b"), None);
	}

	#[test]
	fn only_the_named_database_is_renamed() {
		let renames = [("pg", "pg-pr-1".to_owned())];
		assert_eq!(
			rename_databases("${{db.pg.url}} ${{db.other.url}} ${{shared.pg}}", &renames)
				.as_deref(),
			Some("${{db.pg-pr-1.url}} ${{db.other.url}} ${{shared.pg}}")
		);
		assert_eq!(rename_databases("${{db.other.url}}", &renames), None);
	}

	#[test]
	fn a_replaced_value_is_not_scanned_again() {
		let pairs = [("A", "${{shared.B}}${{db.y.url}}")];
		assert_eq!(
			substitute("${{shared.A}}", shared(&pairs)).unwrap(),
			"${{shared.B}}${{db.y.url}}"
		);
	}
}
