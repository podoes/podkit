//! Ends what a person holds open (a terminal, a log stream, an answer being written) once
//! the access that opened it is gone. A request is checked when it arrives; these outlive
//! their request, so they ask again every [`AppState::access_recheck`].

use std::time::Duration;

use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

use super::permission::{Action, Resource, authorize};
use super::{SessionToken, session, tokens};
use crate::error::{AppResult, ServerError};
use crate::ids::{ServerId, TeamId, UserId};
use crate::servers::host;
use crate::state::AppState;
use crate::terminal::service::Caller;

/// How often an open terminal or stream asks whether its person may still have it.
pub const RECHECK: Duration = Duration::from_secs(15);

/// One thing that had to be allowed for a stream or terminal to open, and has to stay allowed
/// for as long as it is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
	/// What the person's role must hold in the team.
	Role(Action, Resource),
	/// [`host::access`] to this server: on `local` the role alone is not enough.
	Host(Action, ServerId),
}

impl Need {
	/// # Errors
	/// As [`authorize`] and [`host::access`].
	pub async fn check(self, db: &PgPool, user: UserId, team: TeamId) -> AppResult<()> {
		match self {
			Self::Role(action, resource) => authorize(db, user, team, action, resource).await,
			Self::Host(action, server) => {
				// A token has no say in this: the ones `local` refuses never got this far.
				let person = Caller { user, grant: None };
				host::access(db, &person, team, server, action)
					.await
					.map(drop)
			}
		}
	}
}

/// Completes once the credential stops working (the session is gone or expired, the token was
/// revoked or expired, or the person was suspended or deleted) or one of `needs` is no longer
/// allowed, which includes the person having left the team.
pub async fn ended(s: &AppState, token: &str, (user, team): (UserId, TeamId), needs: &[Need]) {
	let mut tick = tokio::time::interval(s.access_recheck);
	tick.tick().await;
	loop {
		tick.tick().await;
		for need in needs {
			if let Err(
				ServerError::NotFound
				| ServerError::ServerNotFound
				| ServerError::Forbidden
				| ServerError::TeamSuspended
				| ServerError::TwoFactorRequired,
			) = need.check(&s.db, user, team).await
			{
				return;
			}
		}
		let valid = if token.starts_with(tokens::PREFIX) {
			tokens::service::resolve(&s.db, token).await.map(|_| true)
		} else {
			session::resolve(&s.db, token)
				.await
				.map(|u| u.is_some())
				.map_err(Into::into)
		};
		match valid {
			Ok(false)
			| Err(
				ServerError::InvalidToken
				| ServerError::TokenExpired
				| ServerError::AccountSuspended,
			) => return,
			// A failed read or a throttled lookup says nothing about the person's access.
			Ok(true) | Err(_) => {}
		}
	}
}

/// How long one stream may last: until the server shuts down or [`ended`] says the access is
/// gone. The stream owns it, so a client that leaves drops it and the rechecking stops.
pub struct StreamAccess(CancellationToken);

impl StreamAccess {
	/// Rechecks in a task of its own: a stream that its client reads slowly is not polled, and
	/// a query left half done there would keep its database connection. `need` is what the
	/// opener checked before it handed out the stream.
	#[must_use]
	pub fn watch(
		s: &AppState,
		SessionToken(token): SessionToken,
		user: UserId,
		team: TeamId,
		need: Need,
	) -> Self {
		let over = s.shutdown.child_token();
		let (s, stop) = (s.clone(), over.clone());
		tokio::spawn(async move {
			let needs = [need];
			tokio::select! {
				() = stop.cancelled() => {}
				() = ended(&s, &token, (user, team), &needs) => stop.cancel(),
			}
		});
		Self(over)
	}

	/// A stream that only `over` ends, for tests of how a stream is drawn.
	#[cfg(any(test, feature = "testing"))]
	#[must_use]
	pub fn unchecked(over: CancellationToken) -> Self {
		Self(over)
	}

	/// Completes when the stream is to end.
	pub async fn over(&self) {
		self.0.cancelled().await;
	}
}

impl Drop for StreamAccess {
	fn drop(&mut self) {
		self.0.cancel();
	}
}

#[cfg(test)]
mod tests {
	use std::time::Duration;

	use sqlx::PgPool;

	use super::{Need, SessionToken, StreamAccess};
	use crate::auth::permission::{Action, Resource};
	use crate::ids::{TeamId, UserId};
	use crate::tests::{db_test, state};

	/// A client that leaves takes the rechecking with it: no task is left polling.
	#[db_test(migrator = "crate::db::MIGRATOR")]
	async fn a_dropped_stream_leaves_no_task_behind(db: PgPool) {
		let s = state(db);
		let tasks = || {
			tokio::runtime::Handle::current()
				.metrics()
				.num_alive_tasks()
		};
		let before = tasks();
		let access = StreamAccess::watch(
			&s,
			SessionToken("x".into()),
			UserId(1),
			TeamId(1),
			Need::Role(Action::Read, Resource::Logs),
		);
		assert_eq!(tasks(), before + 1);
		drop(access);
		tokio::time::timeout(Duration::from_secs(5), async {
			while tasks() > before {
				tokio::task::yield_now().await;
			}
		})
		.await
		.expect("the recheck task outlived its stream");
	}
}
