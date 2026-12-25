//! The resolver: what an application or stack really gets. Every `DeploySpec` builder goes
//! through [`app_env`] or [`stack_inputs`], so the precedence lives in one place:
//! team < project < environment < the resource's own variables.
//!
//! A value of the resource may hold references, `${{<scope>.<name>[.<field>]}}`:
//! `${{shared.KEY}}` is what the shared layers resolve for `KEY`, `${{db.<name>.url}}` (also
//! `host`, `port`, `user`, `password`, `name`) is read from the database of that name in the
//! resource's own environment, `${{ext.<name>.<KEY>}}` from an external resource of that
//! environment ([`crate::external_resources`]), `${{bucket.<name>.<FIELD>}}` from a storage bucket
//! of that environment ([`crate::buckets`]), `${{secret.<provider>.<ref>}}` from an
//! external secret manager ([`crate::secret_providers`]). Text of an unknown scope is left as it is. A reference that
//! names nothing is an error, never an empty string. What replaces a reference is never
//! scanned again. A shared value may hold secret references and no other: secrets are read
//! first, then `shared` takes the filled value.
//!
//! Secrets are read only inside a job ([`crate::secret_providers::session`]); anywhere else
//! their references stay as written.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;

use crypto::age::SecretBox;
use sqlx::PgPool;
use thiserror::Error;

use super::{Level, SharedVar, visible};
use crate::databases::{self, Database, engines};
use crate::external_resources::{self, Referenced, VarSource, Variable};
use crate::ids::{EnvironmentId, ProjectId, TeamId};
use crate::secret_providers::session::{self, Values};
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
		"{owner} refers to {reference}: a database reference ends in .url, .pooled_url, .host, .port, .user, .password or .name"
	)]
	DatabaseField { owner: String, reference: String },
	#[error(
		"{owner} refers to {reference}, but connection pooling is off for the database {database}: turn it on, or use .url"
	)]
	PoolingOff {
		owner: String,
		reference: String,
		database: String,
	},
	#[error("{owner} refers to {reference}: {reason}")]
	Secret {
		owner: String,
		reference: String,
		reason: String,
	},
	#[error(
		"{owner} refers to {reference}, but this environment has no external resource of that name"
	)]
	NoExternal { owner: String, reference: String },
	#[error("{owner} refers to {reference}: the external resource has no variable of that name")]
	ExternalKey { owner: String, reference: String },
	#[error(
		"{owner} refers to {reference}, but this environment has no storage bucket of that name"
	)]
	NoBucket { owner: String, reference: String },
	#[error(
		"{owner} refers to {reference}: a bucket has S3_ENDPOINT, S3_BUCKET, S3_REGION, S3_ACCESS_KEY_ID, S3_SECRET_ACCESS_KEY and S3_FORCE_PATH_STYLE"
	)]
	BucketField { owner: String, reference: String },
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
	/// `name` is the provider, `field` the reference it reads.
	Secret,
	/// `name` is the external resource, `field` its variable.
	Ext,
	/// `name` is the storage bucket, `field` its variable.
	Bucket,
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
			RefScope::Secret => "secret",
			RefScope::Ext => "ext",
			RefScope::Bucket => "bucket",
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
		// Like a database's, its name may hold dots.
		"ext" => match rest.rsplit_once('.') {
			Some((name, key)) => (RefScope::Ext, name, Some(key)),
			None => (RefScope::Ext, rest, None),
		},
		"bucket" => match rest.rsplit_once('.') {
			Some((name, field)) => (RefScope::Bucket, name, Some(field)),
			None => (RefScope::Bucket, rest, None),
		},
		// A provider's name holds no dot; the reference after it may hold anything a path
		// does, dots and slashes included.
		"secret" => {
			let (provider, path) = rest.split_once('.')?;
			let (provider, path) = (provider.trim(), path.trim());
			let plain = provider
				.chars()
				.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
			if !plain || path.is_empty() {
				return None;
			}
			(RefScope::Secret, provider, Some(path))
		}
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

/// Whether `text` reads from a secret provider.
#[must_use]
pub fn holds_secret(text: &str) -> bool {
	refs(text).iter().any(|r| r.scope == RefScope::Secret)
}

/// `text` with the secret references `values` holds replaced; everything else as written.
pub(crate) fn fill(text: &str, values: &Values) -> String {
	if values.is_empty() || !text.contains("${{") {
		return text.to_owned();
	}
	scan(text, |r| {
		(r.scope == RefScope::Secret)
			.then(|| secret_value(values, r))
			.flatten()
	})
}

fn secret_value(values: &Values, r: Reference<'_>) -> Option<String> {
	values
		.get(&(r.name.to_owned(), r.field?.to_owned()))
		.cloned()
}

/// `${{db.<name>.url}}` of a database called `name`; `None` for a name that no reference can
/// hold (only rows made before such names were refused).
#[must_use]
pub fn database_url_reference(name: &str) -> Option<String> {
	database_reference(name, "url")
}

/// `${{db.<name>.<field>}}`, as [`database_url_reference`].
#[must_use]
pub fn database_reference(name: &str, field: &str) -> Option<String> {
	let text = Reference {
		scope: RefScope::Db,
		name,
		field: Some(field),
	}
	.to_string();
	refers_to_database(&text, name).then_some(text)
}

/// Whether `text` reads a variable of an external resource.
#[must_use]
pub fn holds_external(text: &str) -> bool {
	refs(text).iter().any(|r| r.scope == RefScope::Ext)
}

/// `${{ext.<name>.<key>}}`; `None` for a name or key that no reference can hold.
#[must_use]
pub fn external_reference(name: &str, key: &str) -> Option<String> {
	let wanted = Reference {
		scope: RefScope::Ext,
		name,
		field: Some(key),
	};
	let text = wanted.to_string();
	(refs(&text) == [wanted]).then_some(text)
}

/// `${{bucket.<name>.<field>}}`; `None` for a name or field that no reference can hold.
#[must_use]
pub fn bucket_reference(name: &str, field: &str) -> Option<String> {
	let wanted = Reference {
		scope: RefScope::Bucket,
		name,
		field: Some(field),
	};
	let text = wanted.to_string();
	(refs(&text) == [wanted]).then_some(text)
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
) -> Result<Vec<(String, Vec<(&'static str, String)>)>, ResolveError> {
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
	let ids: Vec<i64> = rows.iter().map(|d| d.id.0).collect();
	let pooled = databases::pooler::pooled(&s.db, &ids).await?;
	rows.into_iter()
		.map(|database| {
			let c = databases::decrypt_credentials(&s.secrets, &database).map_err(|e| {
				tracing::error!(database = database.id.0, "{e}");
				ResolveError::Decrypt(format!("credentials of database {}", database.name))
			})?;
			let spec = engines::spec(database.engine());
			let host = databases::internal_host(database.id);
			// `None` while pooling is off: the reference is then refused.
			let pooled_url = pooled.contains(&database.id.0).then(|| {
				let host = databases::pooler::internal_host(database.id);
				databases::pooler::url(&host, databases::pooler::PORT, &c)
			});
			let mut fields = vec![
				("url", spec.url(&host, spec.port, &c)),
				("host", host),
				("port", spec.port.to_string()),
				("user", c.username),
				("password", c.password),
				("name", c.database),
			];
			fields.extend(pooled_url.map(|url| ("pooled_url", url)));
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
			secrets,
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
/// both is the application's. Databases are looked up in `environment` only, and only the
/// secrets this resource really gets are asked for.
pub async fn app_env(
	s: &AppState,
	project: ProjectId,
	environment: EnvironmentId,
	own: Vec<(String, String)>,
) -> Result<Vec<(String, String)>, ResolveError> {
	let team = team_of(&s.db, project).await?;
	let shared = shared(&s.db, &s.secrets, team, project, environment).await?;
	let lookup: BTreeMap<&str, &str> = shared
		.iter()
		.map(|r| (r.key.as_str(), r.value.as_str()))
		.collect();
	let inherited: Vec<&Resolved> = shared
		.iter()
		.filter(|r| !own.iter().any(|(k, _)| *k == r.key))
		.collect();

	let databases = referenced_databases(s, environment, &own).await?;
	let externals = external_resources::referenced(s, environment, &own).await?;
	let buckets = referenced_buckets(s, environment, &own).await?;

	let session = session::current();
	let secrets = match &session {
		Some(session) => {
			mask_given(session, &buckets, &databases);
			let mut wanted = Vec::new();
			for r in &inherited {
				wanted.extend(secret_refs(&format!("shared variable {}", r.key), &r.value));
			}
			for (key, value) in &own {
				for r in refs(value) {
					match r.scope {
						RefScope::Shared => {
							if let Some(value) = lookup.get(r.name) {
								wanted.extend(secret_refs(&format!("env var {key}"), value));
							}
						}
						RefScope::Secret => wanted.push((format!("env var {key}"), r)),
						// A secret-backed variable of an external resource is a secret
						// reference like any other, with the same assignment rules.
						RefScope::Ext => {
							if let Some(v) = external_of(&externals, r)
								&& v.source == VarSource::Secret
							{
								wanted.extend(secret_refs(&format!("env var {key}"), &v.value));
							}
						}
						RefScope::Db | RefScope::Bucket => {}
					}
				}
			}
			session.fetch(s, project, environment, &wanted).await?
		}
		None => Values::new(),
	};

	let mut out = Vec::with_capacity(inherited.len() + own.len());
	for r in inherited {
		let value = fill(&r.value, &secrets);
		if let Some(session) = &session
			&& value != r.value
		{
			session.note(&r.key, value.clone(), r.value.clone());
		}
		out.push((r.key.clone(), value));
	}
	for (key, value) in &own {
		let expand = |secrets: &Values| {
			substitute(value, |r| match r.scope {
				RefScope::Shared => lookup.get(r.name).map(|v| fill(v, secrets)),
				RefScope::Db => {
					let (_, fields) = databases.iter().find(|(name, _)| name == r.name)?;
					let (_, value) = fields.iter().find(|(f, _)| Some(*f) == r.field)?;
					Some(value.clone())
				}
				// Nothing fetched outside a job: the reference stays.
				RefScope::Secret => {
					secret_value(secrets, r).or_else(|| session.is_none().then(|| r.to_string()))
				}
				// A literal is taken as it is, never scanned again.
				RefScope::Bucket => bucket_of(&buckets, r),
				RefScope::Ext => external_of(&externals, r).map(|v| match v.source {
					VarSource::Literal => v.value.clone(),
					VarSource::Secret => fill(&v.value, secrets),
				}),
			})
		};
		let resolved = expand(&secrets)
			.map_err(|missing| unresolved(key, &missing, &databases, &externals, &buckets))?;
		if let Some(session) = &session
			&& !secrets.is_empty()
			// What a run outside a job gives, which is what a deployment keeps a tag of.
			&& let Ok(template) = substitute(value, |r| match r.scope {
				RefScope::Shared => lookup.get(r.name).map(|v| (*v).to_owned()),
				RefScope::Db => {
					let (_, fields) = databases.iter().find(|(name, _)| name == r.name)?;
					let (_, value) = fields.iter().find(|(f, _)| Some(*f) == r.field)?;
					Some(value.clone())
				}
				RefScope::Secret => Some(r.to_string()),
				RefScope::Ext => external_of(&externals, r).map(|v| v.value.clone()),
				RefScope::Bucket => bucket_of(&buckets, r),
			})
			&& template != resolved
		{
			session.note(key, resolved.clone(), template);
		}
		out.push((key.clone(), resolved));
	}
	Ok(out)
}

async fn referenced_buckets(
	s: &AppState,
	environment: EnvironmentId,
	own: &[(String, String)],
) -> Result<HashMap<String, Vec<(&'static str, String)>>, ResolveError> {
	let names: BTreeSet<&str> = own
		.iter()
		.flat_map(|(_, value)| refs(value))
		.filter(|r| r.scope == RefScope::Bucket)
		.map(|r| r.name)
		.collect();
	crate::buckets::referenced(s, environment, names.into_iter().collect()).await
}

/// What a job runs may print the keys and the connection string it was given.
fn mask_given(
	session: &session::Session,
	buckets: &HashMap<String, Vec<(&'static str, String)>>,
	databases: &[(String, Vec<(&'static str, String)>)],
) {
	for (field, value) in buckets.values().flatten() {
		if crate::buckets::is_secret(field) {
			session.redactor().add(value);
		}
	}
	for (_, fields) in databases {
		for (_, password) in fields.iter().filter(|(field, _)| *field == "password") {
			session.redactor().add(password);
		}
	}
}

fn bucket_of(
	buckets: &HashMap<String, Vec<(&'static str, String)>>,
	r: Reference<'_>,
) -> Option<String> {
	let (_, value) = buckets
		.get(r.name)?
		.iter()
		.find(|(f, _)| Some(*f) == r.field)?;
	Some(value.clone())
}

fn external_of<'a>(externals: &'a Referenced, r: Reference<'_>) -> Option<&'a Variable> {
	externals.get(r.name)?.get(r.field?)
}

/// Why the variable `key` could not be resolved.
fn unresolved(
	key: &str,
	missing: &[Reference<'_>],
	databases: &[(String, Vec<(&'static str, String)>)],
	externals: &Referenced,
	buckets: &HashMap<String, Vec<(&'static str, String)>>,
) -> ResolveError {
	let owner = format!("env var {key}");
	if let Some(r) = missing.iter().find(|r| r.scope == RefScope::Bucket) {
		let (owner, reference) = (owner, r.to_string());
		return if buckets.contains_key(r.name) {
			ResolveError::BucketField { owner, reference }
		} else {
			ResolveError::NoBucket { owner, reference }
		};
	}
	if let Some(r) = missing.iter().find(|r| r.scope == RefScope::Ext) {
		let reference = r.to_string();
		return if externals.contains_key(r.name) {
			ResolveError::ExternalKey { owner, reference }
		} else {
			ResolveError::NoExternal { owner, reference }
		};
	}
	match missing.iter().find(|r| r.scope == RefScope::Db) {
		Some(r)
			if r.field == Some("pooled_url")
				&& databases.iter().any(|(name, _)| name == r.name) =>
		{
			ResolveError::PoolingOff {
				owner,
				reference: r.to_string(),
				database: r.name.to_owned(),
			}
		}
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
}

/// The secret references of `value`, each with who refers to it.
fn secret_refs<'a>(owner: &str, value: &'a str) -> Vec<(String, Reference<'a>)> {
	refs(value)
		.into_iter()
		.filter(|r| r.scope == RefScope::Secret)
		.map(|r| (owner.to_owned(), r))
		.collect()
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
	if let Some(session) = session::current() {
		let wanted: Vec<_> = out
			.iter()
			.flat_map(|(key, value)| secret_refs(&format!("shared variable {key}"), value))
			.collect();
		let secrets = session.fetch(s, project, environment, &wanted).await?;
		for (_, value) in &mut out {
			*value = fill(value, &secrets);
		}
	}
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

/// Whether what `references` (variables of `app` that hold references) resolve to now differs
/// from what its last successful deploy got. One never deployed is not.
pub(crate) async fn outdated(
	s: &AppState,
	project: ProjectId,
	environment: EnvironmentId,
	app: crate::ids::ApplicationId,
	references: Vec<(String, String)>,
) -> Result<bool, sqlx::Error> {
	let deployed: Option<sqlx::types::Json<crate::deployments::diff::Fingerprint>> =
		sqlx::query_scalar(
			"SELECT deployed_config FROM deployments
			WHERE application_id = $1 AND deployed_config IS NOT NULL ORDER BY id DESC LIMIT 1",
		)
		.bind(app)
		.fetch_optional(&s.db)
		.await?;
	let Some(deployed) = deployed else {
		return Ok(false);
	};
	let keys: Vec<String> = references.iter().map(|(k, _)| k.clone()).collect();
	// A reference that no longer resolves is out of date too: the deploy says why.
	Ok(app_env(s, project, environment, references)
		.await
		.map_or(true, |env| {
			env.iter().filter(|(k, _)| keys.contains(k)).any(|(k, v)| {
				deployed.0.env.get(k) != Some(&crate::deployments::diff::env_tag(&s.secrets, v))
			})
		}))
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
			"${{secret.vault}}",
			"${{secret.vault. }}",
			"${{secret.va ult.x}}",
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
	fn a_secret_reference_holds_a_path_and_spaces_are_trimmed() {
		let read: Vec<_> = refs("${{ secret.my-vault. team/app.v2:key@1 }}")
			.iter()
			.map(|r| (r.scope, r.name, r.field))
			.collect();
		assert_eq!(
			read,
			[(RefScope::Secret, "my-vault", Some("team/app.v2:key@1"))]
		);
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
