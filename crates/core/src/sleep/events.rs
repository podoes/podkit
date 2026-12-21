//! The control plane's half of podgate's event feed.
//!
//! The agent follows podgate's feed, starts and stops the containers, and keeps what a control
//! plane should hear of in a log (`GET /v1/podgate/events`). Every 30 s sweep reads that log from
//! the position stored on the server's row ([`pull`]) and hands each event to [`dispatch`]:
//! `app_idle` and `wake_requested` flip the application's `sleeping` flag. The canary events go
//! to [`canary`], which only records them: the agent that holds a canary deploy's stream reads
//! them from its own log the moment they arrive and ends the deploy, so the control plane has
//! nothing to wake (`docs/canary.md`).
//!
//! An entry of the log that cannot be read (a kind this build knows, with other fields) is logged
//! with the server and the position and skipped: it would be as unreadable at the next sweep, and
//! the events behind it would wait for it for good. An event that could not be applied for want of
//! the database is different, and is read again: [`dispatch`] has one statement and no way to
//! fail for good.
//!
//! A server seen for the first time, an agent that restarted (another `boot_id`) and a position
//! older than the agent's log all start from the newest event instead of replaying what is left.
//! The sleeping flags are then read back from the containers, so a missed event is repaired.

use proto::PodgateEvent;

use crate::agents::{AgentClient, PodgateEventsAnswer};
use crate::error::AppResult;
use crate::ids::{ApplicationId, ServerId};
use crate::servers::Server;
use crate::state::AppState;

/// podgate's app id of an application: the provider's source name and the container service.
const APP_PREFIX: &str = "podkit-app-";

/// Where the control plane is in one agent's log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cursor {
	pub boot_id: String,
	pub seq: u64,
}

/// What a batch from the agent asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
	/// Start from the newest event: nothing here is replayed.
	Resync(Cursor),
	/// Handle these, oldest first, then continue from the cursor.
	Handle(Vec<PodgateEvent>, Cursor),
}

/// What to do with `batch` read from `cursor`, or from nowhere on a server not seen before.
#[must_use]
pub fn plan(cursor: Option<&Cursor>, batch: proto::PodgateEvents) -> Plan {
	let Some(cursor) = cursor.filter(|c| c.boot_id == batch.boot_id) else {
		return Plan::Resync(Cursor {
			boot_id: batch.boot_id,
			seq: batch.latest,
		});
	};
	let seq = batch
		.events
		.last()
		.map_or(cursor.seq, |e| e.seq.max(cursor.seq));
	let events = batch
		.events
		.into_iter()
		.filter(|e| e.seq > cursor.seq)
		.map(|e| e.event)
		.collect();
	Plan::Handle(
		events,
		Cursor {
			boot_id: batch.boot_id,
			seq,
		},
	)
}

/// The application of podgate's app id: `podkit-app-7` is application 7.
#[must_use]
pub fn application_of(app: &str) -> Option<ApplicationId> {
	app.strip_prefix(APP_PREFIX)?
		.parse::<i64>()
		.ok()
		.map(ApplicationId)
}

/// What an event changes in the control plane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
	/// The application went to sleep, or woke.
	Sleeping {
		app: ApplicationId,
		asleep: bool,
	},
	/// A canary event, for [`canary`].
	Canary,
	Nothing,
}

#[must_use]
pub fn effect(event: &PodgateEvent) -> Effect {
	match event {
		PodgateEvent::AppIdle { app } => application_of(app).map_or(Effect::Nothing, |app| {
			Effect::Sleeping { app, asleep: true }
		}),
		PodgateEvent::WakeRequested { app } => application_of(app).map_or(Effect::Nothing, |app| {
			Effect::Sleeping { app, asleep: false }
		}),
		PodgateEvent::CanaryRegressed { .. } | PodgateEvent::RevisionDrained { .. } => {
			Effect::Canary
		}
		PodgateEvent::Other => Effect::Nothing,
	}
}

/// Acts on one event of `server`'s agent. Idempotent, because a batch that failed is read again
/// from the same position: [`pull`] moves the position only past events that were applied.
///
/// # Errors
/// The event could not be applied.
pub async fn dispatch(state: &AppState, server: &Server, event: &PodgateEvent) -> AppResult<()> {
	match effect(event) {
		Effect::Sleeping { app, asleep } => {
			sqlx::query(
				"UPDATE applications SET sleeping = $3
				WHERE id = $1 AND server_id = $2 AND sleep_after_s IS NOT NULL",
			)
			.bind(app)
			.bind(server.id)
			.bind(asleep)
			.execute(&state.db)
			.await?;
			Ok(())
		}
		Effect::Canary => canary(state, server, event).await,
		Effect::Nothing => Ok(()),
	}
}

/// Where `canary_regressed` and `revision_drained` arrive. Logged and done, so a repeated or late
/// event, or one for a deployment that is long over, is harmless.
#[allow(
	clippy::unused_async,
	reason = "dispatch awaits every handler; this one has nothing to wait for"
)]
async fn canary(_state: &AppState, server: &Server, event: &PodgateEvent) -> AppResult<()> {
	if let PodgateEvent::CanaryRegressed {
		app,
		revision,
		error_permille,
	} = event
	{
		tracing::warn!(
			server = %server.id,
			app,
			revision,
			error_permille,
			"podgate pulled a canary back"
		);
	} else {
		tracing::debug!(server = %server.id, ?event, "podgate revision event");
	}
	Ok(())
}

async fn load(state: &AppState, server: ServerId) -> AppResult<Option<Cursor>> {
	let row: (Option<String>, Option<i64>) = sqlx::query_as(
		"SELECT podgate_events_boot_id, podgate_events_seq FROM servers WHERE id = $1",
	)
	.bind(server)
	.fetch_one(&state.db)
	.await?;
	Ok(match row {
		(Some(boot_id), Some(seq)) => Some(Cursor {
			boot_id,
			seq: u64::try_from(seq).unwrap_or(0),
		}),
		_ => None,
	})
}

async fn store(state: &AppState, server: ServerId, cursor: &Cursor) -> AppResult<()> {
	sqlx::query(
		"UPDATE servers SET podgate_events_boot_id = $2, podgate_events_seq = $3 WHERE id = $1",
	)
	.bind(server)
	.bind(&cursor.boot_id)
	.bind(i64::try_from(cursor.seq).unwrap_or(i64::MAX))
	.execute(&state.db)
	.await?;
	Ok(())
}

/// The application the container `podkit-app-<application>-<deployment>` belongs to.
fn application_of_container(name: &str) -> Option<i64> {
	name.strip_prefix(APP_PREFIX)?
		.split('-')
		.next()?
		.parse()
		.ok()
}

/// Sets every application's `sleeping` from what its containers say.
async fn reconcile(state: &AppState, server: ServerId, client: &AgentClient) -> AppResult<()> {
	let containers: Vec<proto::ContainerInfo> = client
		.json(
			axum::http::Method::GET,
			&format!("/v1/containers?prefix={APP_PREFIX}"),
			None::<&()>,
		)
		.await?;
	let asleep: Vec<i64> = containers
		.iter()
		.filter(|c| c.sleeping)
		.filter_map(|c| application_of_container(&c.name))
		.collect();
	sqlx::query(
		"UPDATE applications SET sleeping = (id = ANY($2))
		WHERE server_id = $1 AND sleeping <> (id = ANY($2))",
	)
	.bind(server)
	.bind(&asleep)
	.execute(&state.db)
	.await?;
	Ok(())
}

/// Reads the agent's log from where the last sweep stopped and dispatches it. Best effort: a
/// failure, including an event that could not be applied, is tried again next sweep from the
/// same position. A server that does not run podgate,
/// or an agent that does not follow its feed, has nothing to read.
pub async fn pull(state: &AppState, server: &Server, client: &AgentClient, health: &proto::Health) {
	let podgate =
		server.proxy_choice().unwrap_or(state.config.ingress_proxy) == proto::Proxy::Podgate;
	if !podgate
		|| !health
			.features
			.iter()
			.any(|f| f == proto::FEATURE_PODGATE_EVENTS)
	{
		return;
	}
	if let Err(e) = follow(state, server, client).await {
		tracing::warn!(server = %server.id, error = %e, "reading the podgate events failed");
	}
}

async fn follow(state: &AppState, server: &Server, client: &AgentClient) -> AppResult<()> {
	let cursor = load(state, server.id).await?;
	let after = cursor.as_ref().map_or(u64::MAX, |c| c.seq);
	let (batch, malformed) = match client.podgate_events(after).await? {
		PodgateEventsAnswer::Events(batch, malformed) => (batch, malformed),
		// Older than the agent keeps: ask from the future for the newest position alone.
		PodgateEventsAnswer::Gone(_) => match client.podgate_events(u64::MAX).await? {
			PodgateEventsAnswer::Events(batch, _) => {
				return resync(
					state,
					server,
					client,
					&Cursor {
						boot_id: batch.boot_id,
						seq: batch.latest,
					},
				)
				.await;
			}
			PodgateEventsAnswer::Gone(_) => return Ok(()),
		},
	};
	// An entry that cannot be read is skipped, not retried: it would be just as unreadable the next
	// time, and every event behind it would wait for it for good.
	for bad in &malformed {
		tracing::warn!(
			server = %server.id,
			cursor = ?cursor,
			seq = ?bad.seq,
			why = %bad.why,
			"skipping an unreadable podgate event"
		);
	}
	match plan(cursor.as_ref(), batch) {
		Plan::Resync(to) => resync(state, server, client, &to).await,
		Plan::Handle(events, to) => {
			for event in &events {
				dispatch(state, server, event).await?;
			}
			if Some(&to) != cursor.as_ref() {
				store(state, server.id, &to).await?;
			}
			Ok(())
		}
	}
}

async fn resync(
	state: &AppState,
	server: &Server,
	client: &AgentClient,
	to: &Cursor,
) -> AppResult<()> {
	reconcile(state, server.id, client).await?;
	store(state, server.id, to).await
}
