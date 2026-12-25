//! Access-rule use cases shared by the web UI: authorize, then scope, then validate, then
//! touch the database. Reading needs `read domain`, every change needs `update domain`: the
//! rules are part of how an application's hostnames are served.

use std::collections::BTreeMap;

use proto::RegexRedirect;
use sqlx::PgPool;
use sqlx::types::Json;

use super::{MAX_USERS, Rules};
use crate::audit::{self, Diff, Target};
use crate::auth::permission::{Action, Resource, authorize};
use crate::error::{AppResult, ServerError};
use crate::ids::{ApplicationId, ProjectId, TeamId, UserId};
use crate::policies::service::{Exposure, check_exposure, lock_application};
use crate::scope;

/// What an application's Access section shows. The users are names only.
#[derive(Debug, Clone)]
pub struct AccessView {
	pub rules: Rules,
	pub users: Vec<String>,
	/// The hand-written Traefik labels, `key=value`; `None` when the user may not see or
	/// change them (they need `update server`).
	pub raw_labels: Option<Vec<String>>,
	/// The application's server runs rootless Podman, where the proxy cannot see the caller's
	/// address.
	pub rootless: bool,
}

/// The form's text: lists as written (one per line, or separated by commas or spaces) and
/// numbers as the browser sends them.
#[allow(clippy::struct_excessive_bools, reason = "the form's switches")]
#[derive(Debug, Clone, Default)]
pub struct RulesInput {
	pub allow: String,
	pub deny: String,
	pub rate_average: String,
	pub rate_burst: String,
	pub max_body_mb: String,
	pub security_headers: bool,
	pub redirect_https: bool,
	pub redirect_www: bool,
	pub redirect_permanent: bool,
	/// One redirect per line: `expression => target`.
	pub redirect_rules: String,
	/// One header per line: `Name: value`; a name alone removes the header.
	pub request_headers: String,
	pub response_headers: String,
}

fn list(raw: &str) -> Vec<String> {
	raw.split(|c: char| c == ',' || c.is_whitespace())
		.filter(|s| !s.is_empty())
		.map(str::to_owned)
		.collect()
}

fn number(raw: &str, what: &str) -> Result<Option<i32>, ServerError> {
	let raw = raw.trim();
	if raw.is_empty() {
		return Ok(None);
	}
	raw.parse::<i32>()
		.map(Some)
		.map_err(|_| ServerError::Validation(format!("{what} must be a whole number")))
}

/// `Name: value` lines. A name with a colon and no value removes the header.
fn headers(raw: &str, what: &str) -> Result<BTreeMap<String, String>, ServerError> {
	let mut out = BTreeMap::new();
	for line in raw.lines().map(str::trim).filter(|l| !l.is_empty()) {
		let (name, value) = line.split_once(':').ok_or_else(|| {
			ServerError::Validation(format!("Write {what} headers as Name: value, not {line:?}"))
		})?;
		if out
			.insert(name.trim().to_owned(), value.trim().to_owned())
			.is_some()
		{
			return Err(ServerError::Validation(format!(
				"The {} {what} header is listed twice",
				name.trim()
			)));
		}
	}
	Ok(out)
}

/// `expression => target` lines.
fn redirects(raw: &str) -> Result<Vec<RegexRedirect>, ServerError> {
	raw.lines()
		.map(str::trim)
		.filter(|l| !l.is_empty())
		.map(|line| {
			let (regex, replacement) = line.split_once("=>").ok_or_else(|| {
				ServerError::Validation(format!(
					"Write a redirect as expression => target, not {line:?}"
				))
			})?;
			Ok(RegexRedirect {
				regex: regex.trim().to_owned(),
				replacement: replacement.trim().to_owned(),
			})
		})
		.collect()
}

impl RulesInput {
	/// The rules the form describes, checked.
	///
	/// # Errors
	/// [`ServerError::Validation`] naming the field.
	pub fn parse(&self, internal_only: bool) -> Result<Rules, ServerError> {
		let mut rules = Rules {
			allow_cidrs: list(&self.allow),
			deny_cidrs: list(&self.deny),
			rate_average: number(&self.rate_average, "The rate limit")?,
			rate_burst: number(&self.rate_burst, "The burst")?,
			max_body_mb: number(&self.max_body_mb, "The body size")?,
			security_headers: self.security_headers,
			internal_only,
			redirect_https: self.redirect_https,
			redirect_www: self.redirect_www,
			redirect_permanent: self.redirect_permanent,
			redirect_rules: Json(redirects(&self.redirect_rules)?),
			request_headers: Json(headers(&self.request_headers, "request")?),
			response_headers: Json(headers(&self.response_headers, "response")?),
		};
		rules.validate()?;
		Ok(rules)
	}
}

/// Whether `name` can be a basic-auth username: it travels in a container label as `name:hash`.
#[must_use]
pub fn valid_username(name: &str) -> bool {
	(1..=64).contains(&name.len())
		&& name
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b'@'))
}

/// The application's access rules and the usernames of its basic auth; needs `read domain`.
pub async fn get(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
) -> AppResult<AccessView> {
	authorize(db, user, team, Action::Read, Resource::Domain).await?;
	let app = scope::application(db, team, project, app).await?;
	let raw_labels = if authorize(db, user, team, Action::Update, Resource::Server)
		.await
		.is_ok()
	{
		Some(super::raw_labels(db, app.id).await?)
	} else {
		None
	};
	let rootless =
		sqlx::query_scalar::<_, Option<bool>>("SELECT podman_rootless FROM servers WHERE id = $1")
			.bind(app.server_id)
			.fetch_one(db)
			.await?
			.unwrap_or(false);
	Ok(AccessView {
		rules: super::rules(db, app.id).await?.unwrap_or_default(),
		users: super::usernames(db, app.id).await?,
		raw_labels,
		rootless,
	})
}

/// Stores the rules (the switch for internal-only is kept as it is); needs `update domain`.
/// They apply from the next deploy.
pub async fn save(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
	input: &RulesInput,
) -> AppResult<()> {
	authorize(db, user, team, Action::Update, Resource::Domain).await?;
	let app = scope::application(db, team, project, app).await?;
	let current = super::rules(db, app.id).await?.unwrap_or_default();
	let new = input.parse(current.internal_only)?;
	if new.keyed_on_address()
		&& !crate::cloudflare::application_tunnel_hosts(db, app.id)
			.await?
			.is_empty()
	{
		return Err(ServerError::Validation(
			crate::cloudflare::ADDRESS_RULES_REFUSED.to_owned(),
		));
	}
	let mut tx = db.begin().await?;
	lock_application(&mut tx, app.id).await?;
	let exposure = Exposure {
		allow: Some(&new.allow_cidrs),
		..Exposure::default()
	};
	check_exposure(&mut tx, team, app.id, exposure).await?;
	super::save_rules(&mut *tx, app.id, &new).await?;
	tx.commit().await?;
	let count = |l: &[String]| i64::try_from(l.len()).unwrap_or(i64::MAX);
	audit::log(
		db,
		user,
		team,
		"app.access",
		Target::new("application", app.id.0)
			.named(&app.slug)
			.in_project(project),
		Diff::new()
			.changed(
				"allow",
				count(&current.allow_cidrs),
				count(&new.allow_cidrs),
			)
			.changed("deny", count(&current.deny_cidrs), count(&new.deny_cidrs))
			.changed("rate_average", current.rate_average, new.rate_average)
			.changed("rate_burst", current.rate_burst, new.rate_burst)
			.changed("max_body_mb", current.max_body_mb, new.max_body_mb)
			.changed(
				"security_headers",
				current.security_headers,
				new.security_headers,
			)
			.changed("redirect_https", current.redirect_https, new.redirect_https)
			.changed("redirect_www", current.redirect_www, new.redirect_www)
			.changed(
				"redirect_permanent",
				current.redirect_permanent,
				new.redirect_permanent,
			)
			.changed(
				"redirect_rules",
				i64::try_from(current.redirect_rules.len()).unwrap_or(i64::MAX),
				i64::try_from(new.redirect_rules.len()).unwrap_or(i64::MAX),
			)
			.changed(
				"request_headers",
				i64::try_from(current.request_headers.len()).unwrap_or(i64::MAX),
				i64::try_from(new.request_headers.len()).unwrap_or(i64::MAX),
			)
			.changed(
				"response_headers",
				i64::try_from(current.response_headers.len()).unwrap_or(i64::MAX),
				i64::try_from(new.response_headers.len()).unwrap_or(i64::MAX),
			),
	)
	.await;
	Ok(())
}

/// Replaces the hand-written Traefik labels (one `key=value` per line; none turns them off);
/// needs `update server`, because a label can reach what the proxy does for every application.
/// Each label may only touch the application's own middlewares, the middlewares of its routers
/// and the options of its load balancer ([`proto::access::check_raw_label`]); anything else is
/// refused. The audit entry names the keys and never the values, which can hold secrets.
/// Applies from the next deploy, and not on a podgate server, which has its own labels.
pub async fn set_raw_labels(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
	text: &str,
) -> AppResult<()> {
	authorize(db, user, team, Action::Update, Resource::Server).await?;
	let app = scope::application(db, team, project, app).await?;
	let lines: Vec<String> = text
		.lines()
		.map(str::trim)
		.filter(|l| !l.is_empty())
		.map(str::to_owned)
		.collect();
	let labels = super::check_raw_labels(&format!("app-{}", app.id.0), &lines)?;
	let before = super::raw_labels(db, app.id).await?;
	super::set_raw_labels(db, app.id, &labels).await?;
	let keys = |l: &[String]| {
		l.iter()
			.filter_map(|s| s.split_once('=').map(|(k, _)| k.to_owned()))
			.collect::<Vec<_>>()
			.join(", ")
	};
	audit::log(
		db,
		user,
		team,
		"app.raw_labels",
		Target::new("application", app.id.0)
			.named(&app.slug)
			.in_project(project),
		Diff::new().changed("keys", keys(&before), keys(&labels)),
	)
	.await;
	Ok(())
}

/// Takes the application off the public ingress, or puts it back; needs `update domain`.
/// Applies from the next deploy.
pub async fn set_internal(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
	internal: bool,
) -> AppResult<()> {
	authorize(db, user, team, Action::Update, Resource::Domain).await?;
	let app = scope::application(db, team, project, app).await?;
	let mut tx = db.begin().await?;
	lock_application(&mut tx, app.id).await?;
	let exposure = Exposure {
		internal_only: Some(internal),
		..Exposure::default()
	};
	check_exposure(&mut tx, team, app.id, exposure).await?;
	super::set_internal(&mut *tx, app.id, internal).await?;
	tx.commit().await?;
	audit::log(
		db,
		user,
		team,
		"app.internal_only",
		Target::new("application", app.id.0)
			.named(&app.slug)
			.in_project(project),
		Diff::new().set("internal_only", internal),
	)
	.await;
	Ok(())
}

/// Adds a basic-auth user, or sets a new password for the one of that name; needs
/// `update domain`. Only the bcrypt hash is kept. Applies from the next deploy.
pub async fn set_password(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
	username: &str,
	password: &str,
) -> AppResult<()> {
	authorize(db, user, team, Action::Update, Resource::Domain).await?;
	let app = scope::application(db, team, project, app).await?;
	let username = username.trim();
	if !valid_username(username) {
		return Err(ServerError::Validation(
			"The username can use letters, digits and _ . - @, up to 64 characters".to_owned(),
		));
	}
	// bcrypt reads at most 72 bytes; refusing more beats silently ignoring the rest.
	if password.len() < 8 || password.len() > 72 || password.chars().any(char::is_control) {
		return Err(ServerError::Validation(
			"The password must be 8 to 72 characters".to_owned(),
		));
	}
	let existing = super::usernames(db, app.id).await?;
	if !existing.iter().any(|u| u == username) && super::user_count(db, app.id).await? >= MAX_USERS
	{
		return Err(ServerError::Validation(format!(
			"An application can have {MAX_USERS} basic-auth users"
		)));
	}
	let hash = hash_password(password).await?;
	super::upsert_user(db, app.id, username, &hash).await?;
	audit::log(
		db,
		user,
		team,
		"app.access_user.set",
		Target::new("application", app.id.0)
			.named(&app.slug)
			.in_project(project),
		Diff::new().set("username", username.to_owned()),
	)
	.await;
	Ok(())
}

/// Removes a basic-auth user; needs `update domain`. Applies from the next deploy.
pub async fn remove_user(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
	username: &str,
) -> AppResult<()> {
	authorize(db, user, team, Action::Update, Resource::Domain).await?;
	let app = scope::application(db, team, project, app).await?;
	let mut tx = db.begin().await?;
	lock_application(&mut tx, app.id).await?;
	if super::usernames(&mut *tx, app.id)
		.await?
		.iter()
		.any(|u| u == username)
	{
		let exposure = Exposure {
			users: -1,
			..Exposure::default()
		};
		check_exposure(&mut tx, team, app.id, exposure).await?;
	}
	if !super::delete_user(&mut *tx, app.id, username).await? {
		return Err(ServerError::Validation("There is no such user".to_owned()));
	}
	tx.commit().await?;
	audit::log(
		db,
		user,
		team,
		"app.access_user.remove",
		Target::new("application", app.id.0)
			.named(&app.slug)
			.in_project(project),
		Diff::new().set("username", username.to_owned()),
	)
	.await;
	Ok(())
}

/// bcrypt in the `$2y$` form Traefik's htpasswd reader accepts
/// (<https://doc.traefik.io/traefik/middlewares/http/basicauth/>: "MD5, SHA1 and bcrypt").
/// Cost 10: Traefik checks the hash on every request that carries a login.
pub(crate) async fn hash_password(password: &str) -> AppResult<String> {
	let password = password.to_owned();
	tokio::task::spawn_blocking(move || {
		bcrypt::hash_with_result(password, 10)
			.map(|parts| parts.format_for_version(bcrypt::Version::TwoY))
	})
	.await
	.map_err(|e| {
		tracing::error!("password hashing stopped: {e}");
		ServerError::Internal
	})?
	.map_err(|e| {
		tracing::error!("password hashing failed: {e}");
		ServerError::Internal
	})
}
