//! Automatic failover of stateless applications (#248, `docs/failover.md`).
//!
//! An application with `failover = auto` is rescheduled onto the rest of its environment's pool
//! when its server is `down` ([`crate::servers::health`]). Two things keep that from running the
//! application twice:
//!
//! - **The lease.** Every sweep the control plane renews a lease on each agent
//!   ([`renew`], `PUT /v1/lease`) that names the `auto` applications on it. An agent that is not
//!   renewed stops them itself after [`proto::LEASE_TTL_S`] on its own clock. A server is
//!   rescheduled only once that time and [`LEASE_MARGIN_S`] have passed since its last answered
//!   renewal, and only for applications a renewal listed ([`due`]).
//! - **One writer.** A resource's decision is recorded once per episode of its server being down
//!   (`failover_attempts`), the team is told under a Postgres advisory lock, and the move that
//!   carries it out has its own unique index ([`crate::moves::ONE_ACTIVE_MOVE`]), which is what
//!   lets only one of two sweeps start it.
//!
//! The move is the one that exists ([`crate::moves`]): the old server cannot send its image, so
//! the new one builds the commit that was live, or pulls the image again. When the old server
//! answers again, [`remove_stale`] removes the container it still holds. Databases, anything
//! with a volume and anything not opted in are never moved; the team is told what stays.

mod routes;

pub use routes::router;

#[cfg(test)]
mod live_tests;
#[cfg(test)]
mod tests;

use axum::http::Method;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use time::OffsetDateTime;

use crate::agents::AgentClient;
use crate::applications::{self, Application};
use crate::audit::{self, Diff, Target};
use crate::auth::permission::{Action, Resource, authorize};
use crate::error::{AppResult, ServerError};
use crate::ids::{ApplicationId, MoveId, ProjectId, ServerId, TeamId, UserId};
use crate::moves::{self, NewMove, decide};
use crate::notifications::hooks;
use crate::placement::{self, Policy};
use crate::scope;
use crate::servers::health::{self, State};
use crate::servers::{self, Server};
use crate::state::AppState;

/// Seconds added to the lease before a server is rescheduled: the agent's stop takes a moment
/// (a container's stop timeout) and its clock started when it received the renewal, not when
/// the control plane sent it.
pub const LEASE_MARGIN_S: i64 = 30;

/// Whether an application is rescheduled when its server is down.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[sqlx(type_name = "varchar", rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
pub enum Mode {
	Off,
	Auto,
}

impl Mode {
	#[must_use]
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Off => "off",
			Self::Auto => "auto",
		}
	}
}

/// Renews the lease of `server`'s agent, naming the `auto` applications on its host. Several
/// server rows can be one agent, which replaces the whole set at each renewal, so every renewal
/// names them all and counts for every row. An agent
/// without the lease feature is never rescheduled off: it cannot fence, so its marks are
/// cleared.
pub async fn renew(
	state: &AppState,
	server: &Server,
	client: &AgentClient,
	health: &proto::Health,
) {
	let host = match servers::host_ids(&state.db, server.id).await {
		Ok(host) => host,
		Err(e) => {
			tracing::warn!(server = %server.id, error = %e, "cannot list the rows of a server for a lease");
			return;
		}
	};
	if !health.features.iter().any(|f| f == proto::FEATURE_LEASE) {
		let _ = sqlx::query(
			"UPDATE servers SET lease_renewed_at = NULL, lease_listed_at = NULL WHERE id = ANY($1)",
		)
		.bind(&host)
		.execute(&state.db)
		.await;
		return;
	}
	let listed = match renewal_inputs(&state.db, &host).await {
		Ok(inputs) => inputs,
		Err(e) => {
			tracing::warn!(server = %server.id, error = %e, "cannot list the applications for a lease");
			return;
		}
	};
	let lease = proto::Lease {
		ttl_s: proto::LEASE_TTL_S,
		services: listed.services,
		resident: listed.resident,
	};
	if let Err(e) = client.send_json(Method::PUT, "/v1/lease", &lease).await {
		tracing::warn!(server = %server.id, error = %e, "the lease was not renewed");
		// The agent may have applied it before the call failed, so its deadline can be later
		// than the last answered renewal. Only ever later: nothing is fenced wrongly by it.
		let _ = sqlx::query(
			"UPDATE servers SET lease_renewed_at = NOW() WHERE id = ANY($1) AND lease_renewed_at IS NOT NULL",
		)
		.bind(&host)
		.execute(&state.db)
		.await;
		return;
	}
	// The clock of the database for both: the lease is compared with it, never with an agent's.
	let marked = sqlx::query(
		"UPDATE servers SET lease_listed_at = $2, lease_renewed_at = NOW() WHERE id = ANY($1)",
	)
	.bind(&host)
	.bind(listed.at)
	.execute(&state.db)
	.await;
	if let Err(e) = marked {
		tracing::warn!(server = %server.id, error = %e, "cannot record the lease renewal");
	}
}

struct RenewalInputs {
	at: OffsetDateTime,
	services: Vec<String>,
	resident: Vec<String>,
}

async fn renewal_inputs(db: &PgPool, host: &[ServerId]) -> Result<RenewalInputs, sqlx::Error> {
	Ok(RenewalInputs {
		at: sqlx::query_scalar("SELECT NOW()").fetch_one(db).await?,
		services: sqlx::query_scalar(
			"SELECT 'app-' || id FROM applications
			WHERE server_id = ANY($1) AND failover = 'auto' ORDER BY id",
		)
		.bind(host)
		.fetch_all(db)
		.await?,
		resident: sqlx::query_scalar(
			"SELECT 'app-' || id FROM applications WHERE server_id = ANY($1) ORDER BY id",
		)
		.bind(host)
		.fetch_all(db)
		.await?,
	})
}

/// An application whose server is down and may be rescheduled now.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Due {
	pub application_id: ApplicationId,
	pub server_id: ServerId,
	/// When the server became `down`: one episode.
	pub down_since: OffsetDateTime,
	pub last_seen_at: Option<OffsetDateTime>,
}

/// The `auto` applications on `down` servers whose lease has lapsed at `now`, that a renewal
/// listed, and that no queued move already covers in this episode.
///
/// # Errors
/// The query fails.
pub async fn due(db: &PgPool, now: OffsetDateTime) -> Result<Vec<Due>, sqlx::Error> {
	sqlx::query_as::<_, Due>(
		"SELECT a.id AS application_id, a.server_id, s.health_since AS down_since, s.last_seen_at
		FROM applications a JOIN servers s ON s.id = a.server_id
		WHERE a.failover = 'auto' AND s.health = 'down'
			AND s.lease_renewed_at IS NOT NULL
			AND s.lease_listed_at >= a.failover_since
			AND $1 >= s.lease_renewed_at + make_interval(secs => $2)
			AND NOT EXISTS (
				SELECT 1 FROM failover_attempts f
				WHERE f.application_id = a.id AND f.server_id = a.server_id
					AND f.down_since = s.health_since AND f.outcome = 'moving')
		ORDER BY a.id",
	)
	.bind(now)
	.bind(f64::from(proto::LEASE_TTL_S) + LEASE_MARGIN_S as f64)
	.fetch_all(db)
	.await
}

/// What follows a sweep's checks: the team is told what a server that just went down holds,
/// applications that can be rescheduled are, and old containers of a server that is back go.
pub async fn sweep(state: &AppState, changes: &[health::Change]) {
	for change in changes.iter().filter(|c| c.to == State::Down) {
		announce(state, change.server).await;
	}
	let now: OffsetDateTime = match sqlx::query_scalar("SELECT NOW()")
		.fetch_one(&state.db)
		.await
	{
		Ok(now) => now,
		Err(e) => {
			tracing::warn!(error = %e, "the failover sweep could not read the clock");
			return;
		}
	};
	reschedule_due(state, now).await;
	remove_stale(state).await;
}

/// Reschedules every application [`due`] at `now`.
pub async fn reschedule_due(state: &AppState, now: OffsetDateTime) {
	let due = match due(&state.db, now).await {
		Ok(due) => due,
		Err(e) => {
			tracing::warn!(error = %e, "the failover sweep could not list what is due");
			return;
		}
	};
	for d in due {
		if let Err(e) = reschedule(state, &d, now).await {
			// An application or a server deleted since the list was read is not a failed failover.
			if e.status() == axum::http::StatusCode::NOT_FOUND {
				tracing::debug!(application = %d.application_id, error = %e, "failover: what it needed was deleted meanwhile");
			} else {
				tracing::warn!(application = %d.application_id, error = %e, "failover of an application failed");
			}
		}
	}
}

fn lock_key(app: ApplicationId) -> String {
	format!("failover:{}", app.0)
}

/// Decides and starts the move of one application. What cannot be done yet is kept as a
/// `waiting` attempt, tried again next sweep and reported once.
///
/// No connection is held across a decision: [`choose`] and the move's own queueing take the
/// pool's connections, so a transaction opened first would need a second one at a time, and on
/// a small pool that waits for itself. Two sweeps at once are told apart by the move's unique
/// index; the attempt's record is written under an advisory lock of its own ([`Episode::keep_waiting`]).
///
/// # Errors
/// The database fails.
pub async fn reschedule(
	state: &AppState,
	due: &Due,
	now: OffsetDateTime,
) -> Result<(), ServerError> {
	let Some(app) = applications::find_by_id(&state.db, due.application_id).await? else {
		return Ok(());
	};
	if app.server_id != due.server_id || mode_of(&state.db, app.id).await? != Mode::Auto {
		return Ok(());
	}
	if moves::moving(&state.db, app.id).await? {
		return Ok(());
	}
	let before: Option<String> = sqlx::query_scalar(
		"SELECT outcome FROM failover_attempts
		WHERE application_id = $1 AND server_id = $2 AND down_since = $3",
	)
	.bind(app.id)
	.bind(due.server_id)
	.bind(due.down_since)
	.fetch_optional(&state.db)
	.await?;
	if before.as_deref() == Some("moving") {
		return Ok(());
	}
	let team = team_of(&state.db, &app).await?;
	let Ok(from) = scope::resource_server(&state.db, team, due.server_id).await else {
		return Ok(());
	};
	let silent = now - due.last_seen_at.unwrap_or(due.down_since);
	let episode = Episode {
		due,
		app: &app,
		team,
		from: &from,
	};
	match choose(state, team, &app, &from).await {
		Err(why) => episode.keep_waiting(state, &why).await,
		Ok(to) => {
			let reason = format!(
				"rescheduled from {} to {} because {} was down for {} min",
				from.name,
				to.name,
				from.name,
				silent.whole_minutes().max(1)
			);
			episode.start(state, &to, &reason).await
		}
	}
}

/// One application's outage, for the two ways a decision ends.
struct Episode<'a> {
	due: &'a Due,
	app: &'a Application,
	team: TeamId,
	from: &'a Server,
}

impl Episode<'_> {
	/// No server can take the application yet: keep why, tell the team once, try again. The
	/// record and the look at what it said before are one step under the application's advisory
	/// lock, so two sweeps tell the team once between them.
	async fn keep_waiting(&self, state: &AppState, why: &str) -> Result<(), ServerError> {
		let mut tx = state.db.begin().await?;
		let locked: bool =
			sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0))")
				.bind(lock_key(self.app.id))
				.fetch_one(&mut *tx)
				.await?;
		if !locked {
			return Ok(());
		}
		let before: Option<(String, String)> = sqlx::query_as(
			"SELECT outcome, detail FROM failover_attempts
			WHERE application_id = $1 AND server_id = $2 AND down_since = $3",
		)
		.bind(self.app.id)
		.bind(self.due.server_id)
		.bind(self.due.down_since)
		.fetch_optional(&mut *tx)
		.await?;
		if before
			.as_ref()
			.is_some_and(|(outcome, _)| outcome == "moving")
		{
			return Ok(());
		}
		let told = before.is_some_and(|(_, detail)| detail == why);
		sqlx::query(
			"INSERT INTO failover_attempts (application_id, server_id, down_since, outcome, detail)
			VALUES ($1, $2, $3, 'waiting', $4)
			ON CONFLICT (application_id, server_id, down_since) DO UPDATE SET detail = $4",
		)
		.bind(self.app.id)
		.bind(self.due.server_id)
		.bind(self.due.down_since)
		.bind(why)
		.execute(&mut *tx)
		.await?;
		tx.commit().await?;
		if !told {
			hooks::failover_blocked(state, self.team, self.app, &self.from.name, why).await;
		}
		Ok(())
	}

	/// Queues the move to `to` and closes the episode: nothing else is tried for it.
	async fn start(&self, state: &AppState, to: &Server, reason: &str) -> Result<(), ServerError> {
		let mv = match moves::service::queue(
			state,
			&NewMove {
				application: self.app.id,
				from: self.from,
				to,
				method: moves::Method::Rebuild,
				backup_target: None,
				drain: None,
				requested_by: None,
				failover_reason: Some(reason),
			},
		)
		.await
		{
			Ok(mv) => mv,
			Err(ServerError::Conflict(_)) => return Ok(()),
			Err(e) => return Err(e),
		};
		sqlx::query(
			"INSERT INTO failover_attempts (application_id, server_id, down_since, outcome, move_id)
			VALUES ($1, $2, $3, 'moving', $4)
			ON CONFLICT (application_id, server_id, down_since)
			DO UPDATE SET outcome = 'moving', move_id = $4",
		)
		.bind(self.app.id)
		.bind(self.due.server_id)
		.bind(self.due.down_since)
		.bind(mv.id)
		.execute(&state.db)
		.await?;
		audit::record(
			&state.db,
			&audit::system(self.team),
			"app.failover",
			Target::new("application", self.app.id)
				.named(&self.app.slug)
				.in_project(self.app.project_id),
			Diff::new()
				.set("from_server", self.from.name.as_str())
				.set("to_server", to.name.as_str())
				.set("move_id", mv.id.0)
				.set("reason", reason),
		)
		.await;
		Ok(())
	}
}

/// Whether the application is set to fail over.
///
/// # Errors
/// The query fails.
pub async fn is_auto(db: &PgPool, app: ApplicationId) -> Result<bool, sqlx::Error> {
	Ok(mode_of(db, app).await? == Mode::Auto)
}

pub(crate) async fn mode_of(db: &PgPool, app: ApplicationId) -> Result<Mode, sqlx::Error> {
	sqlx::query_scalar("SELECT failover FROM applications WHERE id = $1")
		.bind(app)
		.fetch_one(db)
		.await
}

async fn team_of(db: &PgPool, app: &Application) -> Result<TeamId, sqlx::Error> {
	sqlx::query_scalar("SELECT team_id FROM projects WHERE id = $1")
		.bind(app.project_id)
		.fetch_one(db)
		.await
}

/// The server that takes the application, or why none can. Every other server of the
/// environment's pool is judged the way a move to it would be, with the application's own
/// server taken as not answering, then [`placement::decide`] picks among those left.
async fn choose(
	state: &AppState,
	team: TeamId,
	app: &Application,
	from: &Server,
) -> Result<Server, String> {
	let db = &state.db;
	let e = |e: sqlx::Error| e.to_string();
	let pool = placement::service::candidates(db, team, app.environment_id)
		.await
		.map_err(e)?;
	let draining = moves::draining_servers(db, team).await.map_err(e)?;
	let policy: String = sqlx::query_scalar("SELECT placement FROM applications WHERE id = $1")
		.bind(app.id)
		.fetch_one(db)
		.await
		.map_err(e)?;
	let policy = match Policy::parse(&policy) {
		Some(Policy::Binpack) => Policy::Binpack,
		_ => Policy::Spread,
	};
	let mut usable = Vec::new();
	let mut passed_over = Vec::new();
	for candidate in pool.into_iter().filter(|c| c.id != from.id) {
		let Ok(to) = scope::placeable_server(db, team, candidate.id).await else {
			continue;
		};
		match target_refusal(state, app, from, &to, &draining).await {
			Ok(None) => usable.push(candidate),
			Ok(Some(why)) => passed_over.push(format!("{}: {why}", to.name)),
			Err(why) => return Err(why),
		}
	}
	let need = placement::service::need(app.memory_limit_mb, app.cpu_limit.map(f64::from));
	if usable.is_empty() {
		return Err(if passed_over.is_empty() {
			"The environment's pool has no other server.".to_owned()
		} else {
			passed_over.join(" ")
		});
	}
	let choice = placement::decide(&usable, &need, policy).map_err(|e| e.0)?;
	scope::placeable_server(db, team, choice.server)
		.await
		.map_err(|e| e.to_string())
}

/// Why `to` cannot take `app` from the dead `from`, or `None`.
async fn target_refusal(
	state: &AppState,
	app: &Application,
	from: &Server,
	to: &Server,
	draining: &[ServerId],
) -> Result<Option<String>, String> {
	let mut facts = moves::service::facts(&state.db, app, Some(from), Some(to), false, draining)
		.await
		.map_err(|e| e.to_string())?;
	if let Some(end) = facts.from.as_mut() {
		end.active = false;
	}
	let verdict = decide::decide(&facts);
	if !verdict.movable() {
		return Ok(Some(verdict.refusals.join(" ")));
	}
	if let Err(e) = crate::edge::check_move(state, app, to).await {
		return Ok(Some(e.to_string()));
	}
	if app.source_kind == applications::SourceKind::Git {
		// A git application is built again, at the commit that was live: an agent that does not
		// read the commit would build the branch tip.
		let health = match state.agents.client(state, to).await {
			Ok(client) => client.health().await.map_err(|e| e.to_string())?,
			Err(e) => return Ok(Some(e.to_string())),
		};
		if !health
			.features
			.iter()
			.any(|f| f == proto::FEATURE_COMMIT_PIN)
		{
			return Ok(Some(
				"its agent cannot build a pinned commit; upgrade it.".to_owned(),
			));
		}
	}
	Ok(None)
}

/// Tells the team what a server that just went down holds and what stays there.
async fn announce(state: &AppState, server: ServerId) {
	let Ok(Some(found)) = servers::find(&state.db, server).await else {
		return;
	};
	let rows = sqlx::query_as::<_, (String, bool)>(
		"SELECT 'application ' || name, failover = 'auto' FROM applications WHERE server_id = $1
		UNION ALL SELECT 'database ' || name, FALSE FROM databases WHERE server_id = $1
		UNION ALL SELECT 'storage bucket ' || name, FALSE FROM buckets WHERE server_id = $1
		UNION ALL SELECT 'stack ' || name, FALSE FROM stacks WHERE server_id = $1
		UNION ALL SELECT 'model ' || name, FALSE FROM models WHERE server_id = $1
		ORDER BY 1",
	)
	.bind(server)
	.fetch_all(&state.db)
	.await;
	let Ok(rows) = rows else { return };
	let (moving, staying): (Vec<_>, Vec<_>) = rows.into_iter().partition(|(_, auto)| *auto);
	let names = |rows: Vec<(String, bool)>| rows.into_iter().map(|(n, _)| n).collect::<Vec<_>>();
	hooks::server_down(
		state,
		found.team_id,
		&found,
		&names(moving),
		&names(staying),
	)
	.await;
}

/// Reports a failover move that did not finish: the application stays where it was.
pub async fn failed(state: &AppState, mv: &moves::Move, reason: &str, why: &str) {
	let Ok(Some(app)) = applications::find_by_id(&state.db, mv.application_id).await else {
		return;
	};
	let Ok(team) = team_of(&state.db, &app).await else {
		return;
	};
	hooks::failover_failed(state, team, &app, reason, why).await;
}

/// Removes, from servers that answer again, the containers of applications a rebuild move took
/// elsewhere while they were away. Only a server that is `healthy` (past its probation) and only
/// an application that lives on another server now.
pub async fn remove_stale(state: &AppState) {
	let rows = sqlx::query_as::<_, (MoveId, ApplicationId, ServerId, ServerId)>(
		"SELECT m.id, m.application_id, m.from_server_id, a.server_id
		FROM application_moves m
		JOIN servers s ON s.id = m.from_server_id
		JOIN applications a ON a.id = m.application_id
		WHERE m.status = 'succeeded' AND m.method = 'rebuild' AND m.stale_removed_at IS NULL
			AND s.health = 'healthy' AND s.status = 'active'
		ORDER BY m.id",
	)
	.fetch_all(&state.db)
	.await;
	let rows = match rows {
		Ok(rows) => rows,
		Err(e) => {
			tracing::warn!(error = %e, "the failover sweep could not list stale containers");
			return;
		}
	};
	for (mv, app, from, now_on) in rows {
		if from != now_on && !remove_one(state, app, from).await {
			continue;
		}
		let _ = sqlx::query("UPDATE application_moves SET stale_removed_at = NOW() WHERE id = $1")
			.bind(mv)
			.execute(&state.db)
			.await;
	}
}

async fn remove_one(state: &AppState, app: ApplicationId, from: ServerId) -> bool {
	let Ok(Some(server)) = servers::find(&state.db, from).await else {
		return true;
	};
	let removed = async {
		let client = state.agents.client(state, &server).await?;
		client
			.send(Method::DELETE, &format!("/v1/services/app-{app}"))
			.await
	}
	.await;
	match removed {
		Ok(()) => true,
		Err(e) => {
			tracing::warn!(application = %app, server = %from, error = %e, "cannot remove the stale container yet");
			false
		}
	}
}

/// What a person sees about an application's failover.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "FailoverView"))]
pub struct View {
	pub mode: Mode,
	/// Why `auto` is refused for it now; empty when it can be turned on.
	pub refusals: Vec<String>,
	/// The latest episode of its server being down, when there was one.
	pub attempt: Option<Attempt>,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Attempt {
	pub outcome: String,
	pub detail: String,
	#[cfg_attr(feature = "openapi", schemars(with = "String"))]
	#[serde(serialize_with = "rfc3339")]
	pub down_since: OffsetDateTime,
	pub move_id: Option<MoveId>,
}

fn rfc3339<S: serde::Serializer>(t: &OffsetDateTime, s: S) -> Result<S::Ok, S::Error> {
	s.serialize_str(
		&t.format(&time::format_description::well_known::Rfc3339)
			.map_err(serde::ser::Error::custom)?,
	)
}

/// Why failover cannot be `auto` for `app` on `server`.
///
/// # Errors
/// The database fails.
pub async fn refusals(
	state: &AppState,
	team: TeamId,
	app: &Application,
	server: &Server,
) -> AppResult<Vec<String>> {
	let mut out = Vec::new();
	if crate::sleep::settings(&state.db, app.id)
		.await?
		.sleep_after_s
		.is_some()
	{
		out.push("Sleeping when idle and automatic failover cannot be combined.".to_owned());
	}
	if crate::canary::settings(&state.db, app.id).await?.is_some() {
		out.push("Canary rollouts and automatic failover cannot be combined.".to_owned());
	}
	let fences: bool =
		sqlx::query_scalar("SELECT lease_renewed_at IS NOT NULL FROM servers WHERE id = $1")
			.bind(server.id)
			.fetch_one(&state.db)
			.await?;
	if !fences {
		out.push(format!(
			"The agent on {} does not keep a lease yet, so a copy that lost the control plane would not stop. Upgrade it; this is checked every 30 seconds.",
			server.name
		));
	}
	let pool = placement::service::candidates(&state.db, team, app.environment_id).await?;
	let healthy = pool.iter().filter(|c| c.health == State::Healthy).count();
	if !pool.iter().any(|c| c.id == server.id) || healthy < 2 {
		out.push(
			"The environment's pool needs at least two healthy servers, one of them this one. Set the pool on the environment first."
				.to_owned(),
		);
	}
	let draining = moves::draining_servers(&state.db, team).await?;
	let mut facts =
		moves::service::facts(&state.db, app, Some(server), None, false, &draining).await?;
	if let Some(end) = facts.from.as_mut() {
		end.active = false;
	}
	if facts.volumes > 0 {
		out.push(
			"It has a volume. Its data is on the server, so it cannot start elsewhere when the server is down."
				.to_owned(),
		);
		facts.volumes = 0;
	}
	// A move or a deploy in flight passes; neither is a property of the application.
	facts.moving = false;
	facts.deploying = false;
	out.extend(decide::decide(&facts).refusals);
	Ok(out)
}

/// The application's failover setting, what stops it being turned on, and how the last outage
/// went.
///
/// # Errors
/// `Forbidden` without `read application`; the application is not the team's.
pub async fn get(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
) -> AppResult<View> {
	authorize(&s.db, user, team, Action::Read, Resource::Application).await?;
	let application = scope::application(&s.db, team, project, app).await?;
	let server = scope::resource_server(&s.db, team, application.server_id).await?;
	let mode = mode_of(&s.db, application.id).await?;
	let refusals = if mode == Mode::Auto {
		Vec::new()
	} else {
		refusals(s, team, &application, &server).await?
	};
	let attempt = sqlx::query_as::<_, Attempt>(
		"SELECT outcome, detail, down_since, move_id FROM failover_attempts
		WHERE application_id = $1 ORDER BY down_since DESC LIMIT 1",
	)
	.bind(application.id)
	.fetch_optional(&s.db)
	.await?;
	Ok(View {
		mode,
		refusals,
		attempt,
	})
}

/// Turns failover on or off for an application.
///
/// # Errors
/// `Forbidden` without `update application`; `Validation` with every reason `auto` is refused.
pub async fn set(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
	mode: Mode,
) -> AppResult<View> {
	authorize(&s.db, user, team, Action::Update, Resource::Application).await?;
	let application = scope::application(&s.db, team, project, app).await?;
	let server = scope::resource_server(&s.db, team, application.server_id).await?;
	if mode == Mode::Auto {
		let refused = refusals(s, team, &application, &server).await?;
		if !refused.is_empty() {
			return Err(ServerError::Validation(refused.join(" ")));
		}
	}
	let before = mode_of(&s.db, application.id).await?;
	sqlx::query(
		"UPDATE applications SET failover = $2,
			failover_since = CASE WHEN $2 = 'auto' THEN COALESCE(
				CASE WHEN failover = 'auto' THEN failover_since END, NOW()) END
		WHERE id = $1",
	)
	.bind(application.id)
	.bind(mode)
	.execute(&s.db)
	.await?;
	if before != mode {
		audit::log(
			&s.db,
			user,
			team,
			"app.failover_mode",
			Target::new("application", application.id)
				.named(&application.slug)
				.in_project(application.project_id),
			Diff::new()
				.set("from", before.as_str())
				.set("to", mode.as_str()),
		)
		.await;
	}
	get(s, user, team, project, app).await
}
