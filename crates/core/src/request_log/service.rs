//! The use cases, shared by the JSON API and the web UI: authorize, scope to the team and
//! project, then touch the database or the agent.

use proto::requests::{ClientIpMode, RequestSearchRequest, RequestSearchResult};
use serde::Deserialize;
use sqlx::PgPool;
use time::OffsetDateTime;

use super::{DEFAULT_LIMIT, DEFAULT_RETENTION_HOURS, MAX_LIMIT, MAX_RETENTION_HOURS};
use crate::applications::Application;
use crate::audit::{self, Diff, Target};
use crate::auth::permission::{Action, Resource, authorize};
use crate::auth::tokens;
use crate::error::{AppResult, ServerError};
use crate::ids::{ApplicationId, ProjectId, TeamId, UserId};
use crate::scope;
use crate::servers::{Server, ServerStatus};
use crate::state::AppState;

const MAX_TEXT: usize = 500;
const MAX_PATH: usize = 2048;

/// An application's settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
	pub enabled: bool,
	pub retention_hours: i32,
	pub keep_query: bool,
	pub client_ip: ClientIpMode,
}

impl Default for Settings {
	fn default() -> Self {
		Self {
			enabled: false,
			retention_hours: DEFAULT_RETENTION_HOURS,
			keep_query: false,
			client_ip: ClientIpMode::Masked,
		}
	}
}

/// The stored word for a client address mode.
#[must_use]
pub fn client_ip_word(mode: ClientIpMode) -> &'static str {
	match mode {
		ClientIpMode::Full => "full",
		ClientIpMode::Masked => "masked",
		ClientIpMode::None => "none",
	}
}

pub(super) fn parse_client_ip(word: &str) -> Option<ClientIpMode> {
	match word {
		"full" => Some(ClientIpMode::Full),
		"masked" => Some(ClientIpMode::Masked),
		"none" => Some(ClientIpMode::None),
		_ => None,
	}
}

/// The settings with what a person needs to read them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
	pub settings: Settings,
	/// Switched on and not deployed since: the proxy may not record the application yet.
	pub awaiting_deploy: bool,
	/// Why this application's server cannot record requests, when it cannot.
	pub unavailable: Option<String>,
}

#[derive(sqlx::FromRow)]
struct Row {
	enabled: bool,
	retention_hours: i32,
	keep_query: bool,
	client_ip: String,
}

async fn stored(db: &PgPool, app: ApplicationId) -> AppResult<Settings> {
	Ok(sqlx::query_as::<_, Row>(
		"SELECT enabled, retention_hours, keep_query, client_ip FROM request_logs
		WHERE application_id = $1",
	)
	.bind(app)
	.fetch_optional(db)
	.await?
	.map_or_else(Settings::default, |r| Settings {
		enabled: r.enabled,
		retention_hours: r.retention_hours,
		keep_query: r.keep_query,
		client_ip: parse_client_ip(&r.client_ip).unwrap_or_default(),
	}))
}

/// Whether a deploy of `app` asks the proxy to record its requests.
pub(crate) async fn enabled(db: &PgPool, app: ApplicationId) -> Result<bool, sqlx::Error> {
	sqlx::query_scalar(
		"SELECT EXISTS (SELECT 1 FROM request_logs WHERE application_id = $1 AND enabled)",
	)
	.bind(app)
	.fetch_one(db)
	.await
}

async fn find(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: ApplicationId,
	action: Action,
) -> AppResult<(Application, Server)> {
	authorize(db, user, team, action, Resource::Application).await?;
	let app = scope::application(db, team, project, id).await?;
	let server = scope::resource_server(db, team, app.server_id).await?;
	Ok((app, server))
}

/// Why `server`'s proxy cannot record requests, if it cannot.
fn proxy_refusal(state: &AppState, server: &Server) -> Option<String> {
	(state.config.ingress_for(server).proxy == proto::Proxy::Podgate).then(|| {
		format!(
			"server {} runs podgate, which cannot record only the applications that ask for it: \
			 the request log needs Traefik",
			server.name
		)
	})
}

/// The settings of one application. Needs `read application`.
pub async fn view(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: ApplicationId,
) -> AppResult<View> {
	let (app, server) = find(&s.db, user, team, project, id, Action::Read).await?;
	let settings = stored(&s.db, app.id).await?;
	let awaiting_deploy: bool = settings.enabled
		&& sqlx::query_scalar(
			"SELECT NOT EXISTS (SELECT 1 FROM deployments d JOIN request_logs r
				ON r.application_id = d.application_id
				WHERE d.application_id = $1 AND d.status IN ('running', 'stopped', 'crashed')
					AND d.finished_at > r.enabled_at)",
		)
		.bind(app.id)
		.fetch_one(&s.db)
		.await?;
	Ok(View {
		settings,
		awaiting_deploy,
		unavailable: proxy_refusal(s, &server),
	})
}

/// What a save sets.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "RequestLogSettingsInput"))]
pub struct SettingsInput {
	pub enabled: bool,
	#[serde(default = "default_retention")]
	pub retention_hours: i32,
	#[serde(default)]
	pub keep_query: bool,
	/// `full`, `masked` or `none`.
	#[serde(default = "default_client_ip")]
	pub client_ip: String,
}

fn default_retention() -> i32 {
	DEFAULT_RETENTION_HOURS
}

fn default_client_ip() -> String {
	"masked".to_owned()
}

/// Refuses to switch the log on where it would record nothing.
async fn check_server(s: &AppState, server: &Server) -> AppResult<()> {
	if let Some(why) = proxy_refusal(s, server) {
		return Err(ServerError::Conflict(why));
	}
	let health = s.agents.client(s, server).await?.health().await?;
	if health
		.features
		.iter()
		.any(|f| f == proto::FEATURE_REQUEST_LOG)
	{
		return Ok(());
	}
	Err(ServerError::Conflict(format!(
		"the agent on server {} (version {}) is too old for the request log: update podkit-agent",
		server.name, health.version
	)))
}

/// Saves an application's settings and hands them to its server. Needs `update application`.
///
/// # Errors
/// `Validation` for a setting out of range; `Conflict` when switching on where the server
/// cannot record requests.
pub async fn update(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: ApplicationId,
	input: &SettingsInput,
) -> AppResult<Settings> {
	let (app, server) = find(&s.db, user, team, project, id, Action::Update).await?;
	if !(1..=MAX_RETENTION_HOURS).contains(&input.retention_hours) {
		return Err(ServerError::Validation(format!(
			"keep the requests for 1 to {MAX_RETENTION_HOURS} hours"
		)));
	}
	let Some(client_ip) = parse_client_ip(&input.client_ip) else {
		return Err(ServerError::Validation(
			"the client address is kept full, masked or none".to_owned(),
		));
	};
	let before = stored(&s.db, app.id).await?;
	if input.enabled && !before.enabled {
		check_server(s, &server).await?;
	}
	sqlx::query(
		"INSERT INTO request_logs
			(application_id, enabled, enabled_at, retention_hours, keep_query, client_ip)
		VALUES ($1, $2, CASE WHEN $2 THEN NOW() END, $3, $4, $5)
		ON CONFLICT (application_id) DO UPDATE SET
			enabled = EXCLUDED.enabled,
			enabled_at = CASE
				WHEN EXCLUDED.enabled AND NOT request_logs.enabled THEN NOW()
				ELSE request_logs.enabled_at END,
			retention_hours = EXCLUDED.retention_hours,
			keep_query = EXCLUDED.keep_query,
			client_ip = EXCLUDED.client_ip",
	)
	.bind(app.id)
	.bind(input.enabled)
	.bind(input.retention_hours)
	.bind(input.keep_query)
	.bind(client_ip_word(client_ip))
	.execute(&s.db)
	.await?;
	let after = stored(&s.db, app.id).await?;
	audit::log(
		&s.db,
		user,
		team,
		"application.request_log",
		Target::new("application", app.id).named(&app.name),
		Diff::new()
			.changed("enabled", before.enabled, after.enabled)
			.changed(
				"retention_hours",
				i64::from(before.retention_hours),
				i64::from(after.retention_hours),
			)
			.changed("keep_query", before.keep_query, after.keep_query)
			.changed(
				"client_ip",
				client_ip_word(before.client_ip),
				client_ip_word(after.client_ip),
			),
	)
	.await;
	super::sync::push_server(s, &server).await;
	Ok(after)
}

/// What a search asks. Every set filter must hold.
#[derive(Debug, Clone, Default, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Filter {
	/// `5xx` or `5`.
	#[serde(default)]
	pub status: Option<String>,
	#[serde(default)]
	pub method: Option<String>,
	/// What the path starts with.
	#[serde(default)]
	pub path: Option<String>,
	#[serde(default)]
	pub min_ms: Option<f64>,
	#[serde(default)]
	pub q: Option<String>,
	/// Unix milliseconds, inclusive. Default: the last hour.
	#[serde(default)]
	pub since: Option<i64>,
	/// Unix milliseconds, exclusive.
	#[serde(default)]
	pub until: Option<i64>,
	#[serde(default)]
	pub limit: Option<u32>,
}

fn now_ms() -> i64 {
	i64::try_from(OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000).unwrap_or(i64::MAX)
}

impl Filter {
	fn request(&self, application: ApplicationId) -> AppResult<RequestSearchRequest> {
		let set = |v: &Option<String>| v.clone().filter(|v| !v.is_empty());
		let status_class = match set(&self.status) {
			None => None,
			Some(word) => Some(
				word.strip_suffix("xx")
					.unwrap_or(&word)
					.parse::<u8>()
					.ok()
					.filter(|class| (1..=5).contains(class))
					.ok_or_else(|| {
						ServerError::Validation(
							"the status is one of 1xx, 2xx, 3xx, 4xx and 5xx".to_owned(),
						)
					})?,
			),
		};
		let (method, path_prefix, text) = (set(&self.method), set(&self.path), set(&self.q));
		if text.as_ref().is_some_and(|t| t.chars().count() > MAX_TEXT)
			|| method.as_ref().is_some_and(|m| m.len() > 32)
			|| path_prefix.as_ref().is_some_and(|p| p.len() > MAX_PATH)
		{
			return Err(ServerError::Validation("the filter is too long".to_owned()));
		}
		if self.min_ms.is_some_and(|m| !(m >= 0.0 && m.is_finite())) {
			return Err(ServerError::Validation(
				"the minimum duration is a number of milliseconds".to_owned(),
			));
		}
		let since = self.since.unwrap_or_else(|| now_ms() - 3_600_000);
		if self.until.is_some_and(|u| u <= since) {
			return Err(ServerError::Validation(
				"the end of the time range is before its start".to_owned(),
			));
		}
		Ok(RequestSearchRequest {
			application_id: application.0,
			since,
			until: self.until,
			status_class,
			method,
			path_prefix,
			min_duration_ms: self.min_ms,
			text,
			limit: self.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT),
			redact_query: false,
		})
	}
}

/// Searches one application's request log on its server. Needs `read application`; a token
/// without `read:sensitive` gets no query strings, which carry credentials more often than not.
pub async fn search(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: ApplicationId,
	filter: &Filter,
) -> AppResult<RequestSearchResult> {
	let (app, server) = find(&s.db, user, team, project, id, Action::Read).await?;
	let mut request = filter.request(app.id)?;
	// Nothing was ever recorded: no need to reach the server.
	let ever: bool =
		sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM request_logs WHERE application_id = $1)")
			.bind(app.id)
			.fetch_one(&s.db)
			.await?;
	if !ever {
		return Ok(RequestSearchResult::default());
	}
	if server.status != ServerStatus::Active && !server.is_local {
		return Err(ServerError::AgentUnavailable);
	}
	request.redact_query = tokens::require_reveal().is_err();
	let found = s
		.agents
		.client(s, &server)
		.await?
		.request_search(&request)
		.await?;
	Ok(found)
}
