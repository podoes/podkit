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

	/// The account has two-step verification on and the sign-in came without a code.
	#[error("two-step verification code required")]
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

	#[error("server agent is not installed yet; bootstrap the server first")]
	ServerNotReady,
}

impl From<sqlx::Error> for ServerError {
	/// A row inserted for a team that was deleted meanwhile is the same as any other create
	/// under a deleted team: `NotFound`, not a 500. One check here covers every insert that
	/// points at a team, in or out of a transaction.
	fn from(e: sqlx::Error) -> Self {
		let team_gone = e.as_database_error().is_some_and(|d| {
			d.code().as_deref() == Some("23503")
				&& d.try_downcast_ref::<sqlx::postgres::PgDatabaseError>()
					.and_then(sqlx::postgres::PgDatabaseError::detail)
					.is_some_and(|detail| detail.ends_with("is not present in table \"teams\"."))
		});
		if team_gone {
			Self::NotFound
		} else {
			Self::Sqlx(e)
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

	#[crate::tests::db_test(migrator = "crate::db::MIGRATOR")]
	async fn a_row_for_a_team_that_is_gone_is_not_found_and_another_violation_is_not(
		db: crate::tests::PgPool,
	) {
		let gone =
			sqlx::query("INSERT INTO roles (id, team_id, name) VALUES (900001, 987654, 'x')")
				.execute(&db)
				.await
				.unwrap_err();
		assert!(matches!(ServerError::from(gone), ServerError::NotFound));

		let other = sqlx::query(
			"INSERT INTO roles (id, team_id, name) VALUES (900002, NULL, 'y'), (900002, NULL, 'z')",
		)
		.execute(&db)
		.await
		.unwrap_err();
		assert!(matches!(ServerError::from(other), ServerError::Sqlx(_)));
	}
}
