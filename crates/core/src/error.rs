use axum::{
	Json,
	http::StatusCode,
	response::{IntoResponse, Response},
};
use serde::Serialize;
use thiserror::Error as ThisError;

#[derive(ThisError, Debug)]
pub enum ServerError {
	#[error("std io: {0}")]
	StdIo(#[from] std::io::Error),

	#[error("axum: {0}")]
	Axum(#[from] axum::Error),

	#[error("forgeconf: {0}")]
	Forgeconf(#[from] forgeconf::ConfigError),

	#[error("db: {0}")]
	Sqlx(sqlx::Error),

	#[error("You forgot the include the token buddy")]
	MissingToken,

	#[error("Wrong token buddy")]
	InvalidToken,

	#[error("Invalid credentials")]
	InvalidCredentials,

	/// Too many wrong guesses at a password, code or token; see `throttle`.
	#[error("Too many attempts, try again in {}.", crate::throttle::describe(*retry_after))]
	TooManyAttempts { retry_after: u64 },

	/// The account has two-step verification on and the request came without a code. A passkey
	/// counts as two-step verification but cannot answer a JSON request, so the message says
	/// what can.
	#[error(
		"two-step verification code required: send `code` with an authenticator app code or a recovery code (a passkey cannot answer here)"
	)]
	TwoFactorCodeRequired,

	/// The team requires two-step verification and the caller has none set up.
	#[error("this team requires two-step verification; set it up under Account, Security")]
	TwoFactorRequired,

	#[error("{0}")]
	Validation(String),

	#[error("an account with this email already exists")]
	EmailTaken,

	#[error("user is already a member of this team")]
	AlreadyMember,

	#[error("that role does not belong to this team")]
	RoleNotAllowed,

	/// A role would hold permissions its author does not hold.
	#[error("{0}")]
	CannotGrant(String),

	#[error("{0}")]
	Conflict(String),

	#[error("registration is closed")]
	RegistrationClosed,

	/// `TEAM_CREATION=admin` and the caller is not the instance administrator.
	#[error("Only the instance administrator can create teams. Ask them to invite you to a team.")]
	TeamCreationRestricted,

	/// The first account of an instance needs the setup token (`auth::setup`).
	#[error(
		"a setup token is required to create the first account; podkit printed it in its log when it started"
	)]
	SetupTokenRequired,

	#[error("wrong setup token; use the one podkit printed in its log when it last started")]
	InvalidSetupToken,

	/// An invite link that does not exist, was used, revoked or has expired: one answer for all.
	#[error("this invite is not valid any more; ask for a new one")]
	InviteNotFound,

	#[error("environment not found")]
	EnvironmentNotFound,

	#[error("project not found")]
	ProjectNotFound,

	/// A page or resource that is not there or not visible to the caller;
	/// used by the web UI for paths that name no specific resource.
	#[error("not found")]
	NotFound,

	#[error("server not found")]
	ServerNotFound,

	#[error("application not found")]
	ApplicationNotFound,

	#[error("deployment not found")]
	DeploymentNotFound,

	#[error("env var not found")]
	EnvVarNotFound,

	#[error("domain not found")]
	DomainNotFound,

	#[error("database not found")]
	DatabaseNotFound,

	#[error("volume not found")]
	VolumeNotFound,

	#[error("backup not found")]
	BackupNotFound,

	#[error("backup target not found")]
	BackupTargetNotFound,

	#[error("model file not found")]
	ModelFileNotFound,

	#[error("model not found")]
	ModelNotFound,

	#[error("stack not found")]
	StackNotFound,

	#[error("ssh key not found")]
	SshKeyNotFound,
	#[error("{0} not found")]
	NotificationNotFound(&'static str),

	/// A scheduled task or one of its runs.
	#[error("{0} not found")]
	CronNotFound(&'static str),
	#[error("uptime check not found")]
	UptimeCheckNotFound,

	#[error("registry not found")]
	RegistryNotFound,

	#[error("API token not found")]
	TokenNotFound,

	#[error("this API token has expired")]
	TokenExpired,

	#[error("this API token lacks the {0} scope")]
	MissingScope(&'static str),

	#[error("git provider not found")]
	GitProviderNotFound,

	/// A git provider refused or could not be reached. The message is written for the person
	/// who connected it and never carries a credential.
	#[error("{0}")]
	GitProvider(String),

	/// A platform being imported from (Coolify, Dokploy, CapRover) refused or could not be
	/// reached. The message never carries the credential.
	#[error("{0}")]
	Import(String),

	/// Cloudflare refused or could not be reached. The message is Cloudflare's, or ours when it
	/// said nothing, and never carries the token.
	#[error("{0}")]
	Cloudflare(String),

	/// The request is well-formed but names something podkit does not run,
	/// e.g. a compose key outside the supported subset. `issues` is shown to
	/// the caller next to the message.
	#[error("{message}")]
	Unprocessable {
		message: String,
		issues: serde_json::Value,
	},

	#[error("could not reach Hugging Face")]
	HuggingFaceUnavailable,

	#[error("that hostname and path are already routed to another application")]
	DomainTaken,

	#[error("that slug is already used by another application on this server")]
	ApplicationSlugTaken,

	#[error("the local server cannot be deleted")]
	CannotDeleteLocalServer,

	#[error("invalid AGE_SECRET_KEY: {0}")]
	InvalidSecretKey(String),

	#[error("{0}")]
	PayloadTooLarge(String),

	/// A team limit, or the billing provider, says no. The message is a sentence for the person
	/// who asked: which limit, how much is used, where to raise it.
	#[error("{0}")]
	QuotaExceeded(String),

	/// A guardrail forbids it; the text names the rule and what to change.
	#[error("{0}")]
	PolicyBlocked(String),

	#[error("you don't have permission to do that")]
	Forbidden,

	#[error("cross-origin request refused")]
	CrossOrigin,

	#[error("this account is suspended by the administrator of this podkit instance")]
	AccountSuspended,

	#[error(
		"this team is suspended by the administrator of this podkit instance: it can be read, but nothing can be deployed or changed"
	)]
	TeamSuspended,

	#[error("internal error")]
	Internal,

	#[error("server agent unavailable")]
	AgentUnavailable,

	/// The agent answered with an error of its own and said why. Only the calls whose caller
	/// shows the reason ask for it (see `AgentClient::send_reasoned`); the text is cut and
	/// stripped of control characters.
	#[error("{0}")]
	AgentFailed(String),

	#[error("server agent is not installed yet; bootstrap the server first")]
	ServerNotReady,
}

/// The foreign key violation (SQLSTATE `23503`) that says the row a child points at is gone,
/// as the answer a request under that row gets: a team, a project, a server, an environment
/// (which goes with its project), an application, a database, a stack, a model, a backup
/// target, a notification channel or a scheduled task deleted while the insert waited for its
/// lock.
///
/// The parent is read from the constraint's name, `<table>_<column>_fkey`, which Postgres
/// reports whatever `lc_messages` is set to: the message and the detail are translated, the
/// SQLSTATE and the constraint are not. The test `every_foreign_key_to_a_parent_is_recognised`
/// checks every constraint in the schema against the catalog, so a foreign key that breaks the
/// naming fails there instead of answering 500.
///
/// A `RESTRICT` key raises the same code when it is the *delete* of the parent that is refused;
/// the constraint cannot tell the two apart, so a delete that can meet one (a server that
/// still runs applications) asks [`crate::db::is_reference_violation`] first, before this
/// conversion runs.
#[must_use]
pub fn vanished_parent(code: Option<&str>, constraint: Option<&str>) -> Option<ServerError> {
	if code != Some("23503") {
		return None;
	}
	let constraint = constraint?;
	[
		("_team_id_fkey", ServerError::NotFound),
		("_project_id_fkey", ServerError::ProjectNotFound),
		("_server_id_fkey", ServerError::ServerNotFound),
		("_environment_fk", ServerError::EnvironmentNotFound),
		("_environment_id_fkey", ServerError::EnvironmentNotFound),
		("_application_id_fkey", ServerError::ApplicationNotFound),
		("_database_id_fkey", ServerError::DatabaseNotFound),
		("_stack_id_fkey", ServerError::StackNotFound),
		("_model_id_fkey", ServerError::ModelNotFound),
		("_target_id_fkey", ServerError::BackupTargetNotFound),
		(
			"_channel_id_fkey",
			ServerError::NotificationNotFound("channel"),
		),
		("_task_id_fkey", ServerError::CronNotFound("task")),
	]
	.into_iter()
	.find_map(|(suffix, error)| constraint.ends_with(suffix).then_some(error))
}

/// What a refused delete says: Postgres words it `... violates foreign key constraint "x" on table
/// "children"`. The constraint's name is no use to the reader, the table is.
fn still_referenced(message: &str) -> String {
	let child = message
		.rsplit_once("on table \"")
		.and_then(|(_, rest)| rest.strip_suffix('"'));
	match child {
		Some(table) => format!("it is still in use: rows in `{table}` refer to it"),
		None => "it is still in use".to_owned(),
	}
}

impl From<sqlx::Error> for ServerError {
	/// A row inserted for a parent that was deleted meanwhile is the same as any other request
	/// under a deleted one: a 404, not a 500. One check here covers every insert that points at
	/// one, in or out of a transaction (see [`vanished_parent`]).
	///
	/// The violation is logged with its table and constraint: a bug that inserts a stale id
	/// answers the same 404, and this line is how it shows.
	fn from(e: sqlx::Error) -> Self {
		let Some(d) = e.as_database_error() else {
			return Self::Sqlx(e);
		};
		if d.code().as_deref() == Some("23503")
			&& d.message().starts_with("update or delete on table")
		{
			return Self::Conflict(still_referenced(d.message()));
		}
		match vanished_parent(d.code().as_deref(), d.constraint()) {
			Some(gone) => {
				tracing::warn!(
					table = d.table(),
					constraint = d.constraint(),
					"a row points at a parent that is gone: answered as not found"
				);
				gone
			}
			None => Self::Sqlx(e),
		}
	}
}

impl ServerError {
	pub fn status(&self) -> StatusCode {
		match self {
			Self::StdIo(_)
			| Self::Axum(_)
			| Self::Forgeconf(_)
			| Self::Sqlx(_)
			| Self::InvalidSecretKey(_)
			| Self::Internal => StatusCode::INTERNAL_SERVER_ERROR,
			Self::MissingToken
			| Self::Validation(_)
			| Self::RoleNotAllowed
			| Self::CannotDeleteLocalServer => StatusCode::BAD_REQUEST,
			Self::InvalidToken
			| Self::InvalidCredentials
			| Self::TwoFactorCodeRequired
			| Self::TokenExpired => StatusCode::UNAUTHORIZED,
			Self::TooManyAttempts { .. } => StatusCode::TOO_MANY_REQUESTS,
			Self::EmailTaken
			| Self::AlreadyMember
			| Self::DomainTaken
			| Self::ApplicationSlugTaken
			| Self::Conflict(_)
			| Self::ServerNotReady => StatusCode::CONFLICT,
			Self::ProjectNotFound
			| Self::EnvironmentNotFound
			| Self::NotFound
			| Self::ServerNotFound
			| Self::ApplicationNotFound
			| Self::DeploymentNotFound
			| Self::EnvVarNotFound
			| Self::DomainNotFound
			| Self::DatabaseNotFound
			| Self::VolumeNotFound
			| Self::BackupNotFound
			| Self::BackupTargetNotFound
			| Self::ModelFileNotFound
			| Self::StackNotFound
			| Self::SshKeyNotFound
			| Self::RegistryNotFound
			| Self::NotificationNotFound(_)
			| Self::CronNotFound(_)
			| Self::UptimeCheckNotFound
			| Self::TokenNotFound
			| Self::GitProviderNotFound
			| Self::InviteNotFound
			| Self::ModelNotFound => StatusCode::NOT_FOUND,
			Self::PayloadTooLarge(_) => StatusCode::PAYLOAD_TOO_LARGE,
			Self::QuotaExceeded(_) => StatusCode::PAYMENT_REQUIRED,
			Self::Unprocessable { .. } => StatusCode::UNPROCESSABLE_ENTITY,
			Self::Forbidden
			| Self::PolicyBlocked(_)
			| Self::TwoFactorRequired
			| Self::MissingScope(_)
			| Self::SetupTokenRequired
			| Self::InvalidSetupToken
			| Self::RegistrationClosed
			| Self::CannotGrant(_)
			| Self::CrossOrigin
			| Self::AccountSuspended
			| Self::TeamSuspended
			| Self::TeamCreationRestricted => StatusCode::FORBIDDEN,
			Self::AgentUnavailable
			| Self::AgentFailed(_)
			| Self::HuggingFaceUnavailable
			| Self::GitProvider(_)
			| Self::Cloudflare(_)
			| Self::Import(_) => StatusCode::BAD_GATEWAY,
		}
	}
}

#[derive(Serialize)]
struct ErrorBody<'a> {
	error: &'a str,
}

#[derive(Serialize)]
struct IssuesBody<'a> {
	error: &'a str,
	issues: &'a serde_json::Value,
}

impl IntoResponse for ServerError {
	fn into_response(self) -> Response {
		let status = self.status();
		if status == StatusCode::INTERNAL_SERVER_ERROR {
			tracing::error!(error = %self, "request failed");
			return (
				status,
				Json(ErrorBody {
					error: "internal server error",
				}),
			)
				.into_response();
		}
		let message = self.to_string();
		if let Self::TooManyAttempts { retry_after } = &self {
			return (
				status,
				[(axum::http::header::RETRY_AFTER, retry_after.to_string())],
				Json(ErrorBody { error: &message }),
			)
				.into_response();
		}
		if let Self::Unprocessable { issues, .. } = &self {
			return (
				status,
				Json(IssuesBody {
					error: &message,
					issues,
				}),
			)
				.into_response();
		}
		(status, Json(ErrorBody { error: &message })).into_response()
	}
}

pub type AppResult<T> = Result<T, ServerError>;

#[cfg(test)]
mod tests {
	use super::*;
	use crate::agents::FleetError;

	#[test]
	fn an_agent_error_reads_the_same_and_keeps_its_status() {
		let m = || "why".to_owned();
		for (fleet, status) in [
			(FleetError::Unavailable, 502),
			(FleetError::Failed(m()), 502),
			(FleetError::Conflict(m()), 409),
			(FleetError::Invalid(m()), 400),
			(FleetError::TooLarge(m()), 413),
			(FleetError::Unenforced(m()), 402),
			(FleetError::Internal, 500),
		] {
			let said = fleet.to_string();
			let server = ServerError::from(fleet);
			assert_eq!(server.to_string(), said);
			assert_eq!(server.status().as_u16(), status, "{said}");
		}
	}

	/// The same constraint answers a 404 when an insert points at a parent that is gone and a 409
	/// when a delete is refused because rows still point at the parent. Before, the refused
	/// delete said "server not found" for a server that was there.
	#[sqlx::test(migrator = "crate::db::MIGRATOR")]
	async fn a_foreign_key_says_gone_on_insert_and_in_use_on_delete(pool: sqlx::PgPool) {
		sqlx::raw_sql(
			"CREATE TABLE fk_parent (id int PRIMARY KEY);
			CREATE TABLE fk_child (
				parent int,
				CONSTRAINT fk_child_server_id_fkey FOREIGN KEY (parent) REFERENCES fk_parent (id)
			);
			INSERT INTO fk_parent VALUES (1);
			INSERT INTO fk_child VALUES (1);",
		)
		.execute(&pool)
		.await
		.unwrap();
		let refused = sqlx::query("DELETE FROM fk_parent")
			.execute(&pool)
			.await
			.unwrap_err();
		assert!(matches!(
			ServerError::from(refused),
			ServerError::Conflict(m) if m == "it is still in use: rows in `fk_child` refer to it"
		));
		let dangling = sqlx::query("INSERT INTO fk_child VALUES (2)")
			.execute(&pool)
			.await
			.unwrap_err();
		assert!(matches!(
			ServerError::from(dangling),
			ServerError::ServerNotFound
		));
	}

	#[tokio::test]
	async fn internal_errors_do_not_leak_details() {
		let resp = ServerError::StdIo(std::io::Error::other("secret path /x")).into_response();
		assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
		let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
			.await
			.unwrap();
		assert_eq!(&body[..], br#"{"error":"internal server error"}"#);
	}

	#[tokio::test]
	async fn client_errors_keep_their_message() {
		let resp = ServerError::Forbidden.into_response();
		assert_eq!(resp.status(), StatusCode::FORBIDDEN);
		let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
			.await
			.unwrap();
		assert_eq!(
			&body[..],
			br#"{"error":"you don't have permission to do that"}"#
		);
	}

	fn kind(e: &ServerError) -> &'static str {
		match e {
			ServerError::NotFound => "team",
			ServerError::ProjectNotFound => "project",
			ServerError::ServerNotFound => "server",
			ServerError::EnvironmentNotFound => "environment",
			ServerError::ApplicationNotFound => "application",
			ServerError::DatabaseNotFound => "database",
			ServerError::StackNotFound => "stack",
			ServerError::ModelNotFound => "model",
			ServerError::BackupTargetNotFound => "backup target",
			ServerError::NotificationNotFound("channel") => "channel",
			ServerError::CronNotFound("task") => "task",
			ServerError::Sqlx(_) => "sqlx",
			other => panic!("unexpected {other:?}"),
		}
	}

	#[test]
	fn a_vanished_parent_is_read_from_the_sqlstate_and_the_constraint_alone() {
		for (code, constraint, expected) in [
			("23503", "roles_team_id_fkey", Some("team")),
			("23503", "environments_project_id_fkey", Some("project")),
			("23503", "applications_server_id_fkey", Some("server")),
			("23503", "applications_environment_fk", Some("environment")),
			("23503", "env_vars_application_id_fkey", Some("application")),
			(
				"23503",
				"custom_domains_application_id_fkey",
				Some("application"),
			),
			("23503", "volumes_application_id_fkey", Some("application")),
			(
				"23503",
				"deployments_application_id_fkey",
				Some("application"),
			),
			("23503", "previews_application_id_fkey", Some("application")),
			("23503", "backups_database_id_fkey", Some("database")),
			("23503", "stack_services_stack_id_fkey", Some("stack")),
			("23503", "application_models_model_id_fkey", Some("model")),
			("23503", "backups_target_id_fkey", Some("backup target")),
			(
				"23503",
				"notification_rule_channels_channel_id_fkey",
				Some("channel"),
			),
			("23503", "cron_runs_task_id_fkey", Some("task")),
			(
				"23503",
				"cron_tasks_environment_id_fkey",
				Some("environment"),
			),
			(
				"23503",
				"app_build_settings_build_server_id_fkey",
				Some("server"),
			),
			// Another parent, another kind of violation, another SQLSTATE.
			("23503", "scan_findings_scan_id_fkey", None),
			("23505", "environments_project_id_fkey", None),
			("23502", "roles_team_id_fkey", None),
			("42P01", "roles_team_id_fkey", None),
		] {
			let got = vanished_parent(Some(code), Some(constraint));
			assert_eq!(got.as_ref().map(kind), expected, "{code} {constraint}");
		}
		assert!(vanished_parent(Some("23503"), None).is_none());
		assert!(vanished_parent(None, Some("roles_team_id_fkey")).is_none());
	}

	/// What a Postgres with `lc_messages = 'de_DE'` sends for a vanished team: the message and the
	/// detail are German, the SQLSTATE and the constraint are not. The temp Postgres of the test
	/// run has no translated locale installed (`locale -a` lists C, POSIX and `en_US`), so the
	/// session cannot be switched; this is the error as the German server builds it.
	#[derive(Debug)]
	struct Translated {
		constraint: &'static str,
	}

	impl std::fmt::Display for Translated {
		fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
			write!(
				f,
				"Einfügen oder Aktualisieren in Tabelle \"roles\" verletzt Fremdschlüssel-Constraint \"{}\"",
				self.constraint
			)
		}
	}

	impl std::error::Error for Translated {}

	impl sqlx::error::DatabaseError for Translated {
		fn message(&self) -> &'static str {
			"Schlüssel (team_id)=(987654) ist nicht in Tabelle »teams« vorhanden."
		}
		fn code(&self) -> Option<std::borrow::Cow<'_, str>> {
			Some("23503".into())
		}
		fn constraint(&self) -> Option<&str> {
			Some(self.constraint)
		}
		fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
			self
		}
		fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
			self
		}
		fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
			self
		}
		fn kind(&self) -> sqlx::error::ErrorKind {
			sqlx::error::ErrorKind::ForeignKeyViolation
		}
	}

	#[test]
	fn a_translated_error_is_recognised_all_the_same() {
		for (constraint, expected) in [
			("roles_team_id_fkey", "team"),
			("environments_project_id_fkey", "project"),
			("applications_server_id_fkey", "server"),
			("scan_findings_scan_id_fkey", "sqlx"),
		] {
			let e = sqlx::Error::Database(Box::new(Translated { constraint }));
			assert_eq!(kind(&ServerError::from(e)), expected, "{constraint}");
		}
	}

	/// Every foreign key to a team, a project, a server, an environment, an application, a
	/// database, a stack, a model, a backup target, a notification channel or a scheduled task is
	/// recognised by its name as that parent, and no other key is: a constraint named off the
	/// pattern would answer 500 when its parent vanishes.
	#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
	async fn every_foreign_key_to_a_parent_is_recognised(db: crate::tests::PgPool) {
		let keys: Vec<(String, String)> = sqlx::query_as(
			"SELECT c.conname::text, p.relname::text FROM pg_constraint c
			JOIN pg_class p ON p.oid = c.confrelid
			WHERE c.contype = 'f' ORDER BY 1, 2",
		)
		.fetch_all(&db)
		.await
		.unwrap();
		assert!(keys.len() > 100, "{} foreign keys", keys.len());
		let mut wrong = Vec::new();
		for (name, parent) in &keys {
			let expected = match parent.as_str() {
				"teams" => Some("team"),
				"projects" => Some("project"),
				"servers" => Some("server"),
				"environments" => Some("environment"),
				// An MCP server is an application's row, keyed by its id.
				"applications" | "mcp_servers" => Some("application"),
				"databases" => Some("database"),
				"stacks" => Some("stack"),
				"models" => Some("model"),
				"backup_targets" => Some("backup target"),
				"notification_channels" => Some("channel"),
				"cron_tasks" => Some("task"),
				_ => None,
			};
			let got = vanished_parent(Some("23503"), Some(name));
			if got.as_ref().map(kind) != expected {
				wrong.push(format!("{name} -> {parent}"));
			}
		}
		assert_eq!(wrong, Vec::<String>::new());
	}

	#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
	async fn a_row_for_a_parent_that_is_gone_is_not_found_and_another_violation_is_not(
		db: crate::tests::PgPool,
	) {
		let gone =
			sqlx::query("INSERT INTO roles (id, team_id, name) VALUES (900001, 987654, 'x')")
				.execute(&db)
				.await
				.unwrap_err();
		assert_eq!(kind(&ServerError::from(gone)), "team");

		let gone = sqlx::query(
			"INSERT INTO environments (id, project_id, name, slug, position)
			VALUES (900003, 987654, 'x', 'x', 0)",
		)
		.execute(&db)
		.await
		.unwrap_err();
		assert_eq!(kind(&ServerError::from(gone)), "project");

		let gone =
			sqlx::query("INSERT INTO server_egress (server_id, status) VALUES (987654, '{}')")
				.execute(&db)
				.await
				.unwrap_err();
		assert_eq!(kind(&ServerError::from(gone)), "server");

		let other = sqlx::query(
			"INSERT INTO roles (id, team_id, name) VALUES (900002, NULL, 'y'), (900002, NULL, 'z')",
		)
		.execute(&db)
		.await
		.unwrap_err();
		assert_eq!(kind(&ServerError::from(other)), "sqlx");
	}
}
