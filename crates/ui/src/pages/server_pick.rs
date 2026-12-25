//! The server select of the create forms (application, database, stack): the team's own
//! servers and lent ones, plus the two Auto choices when the form's environment has a pool.
//! Parsing the select's value back into a [`Where`] is here too, so the three forms agree.

use std::collections::HashMap;
use std::fmt::Write as _;

use chadcn_components::field::SelectField;
use maud::{Markup, html};

use crate::extract::TeamCtx;
use crate::status::Status;
use podkit_core::environments;
use podkit_core::error::ServerError;
use podkit_core::ids::{EnvironmentId, ProjectId, ServerId, TeamId};
use podkit_core::placement::pool::PoolServer;
use podkit_core::placement::service::Kind;
use podkit_core::placement::{Policy, Where, grants, pool};
use podkit_core::servers::{Server, ServerStatus};
use podkit_core::state::AppState;

/// One line of the server select.
pub struct Choice {
	value: String,
	text: String,
	enabled: bool,
}

/// `select` with the lines of [`Picks::choices`]; a server that is not active is listed and
/// cannot be picked.
pub fn with_servers<'a>(select: SelectField<'a>, choices: &'a [Choice]) -> SelectField<'a> {
	choices.iter().fold(select, |select, c| {
		if c.enabled {
			select.option(&c.value, &c.text)
		} else {
			select.disabled_option(&c.value, &c.text)
		}
	})
}

/// The servers a form offers and whether its environment has a pool to place on.
pub struct Picks {
	team: TeamId,
	servers: Vec<Server>,
	lent_by: HashMap<ServerId, String>,
	pool: Vec<PoolServer>,
}

impl Picks {
	/// `environment` is the form's `?environment=`; without one, the project's first.
	///
	/// # Errors
	/// The environment is not the project's, or the pool cannot be read.
	pub async fn load(
		s: &AppState,
		ctx: &TeamCtx,
		project: ProjectId,
		environment: Option<i64>,
		servers: Vec<Server>,
	) -> Result<Self, ServerError> {
		let environment = environments::service::resolve(
			&s.db,
			ctx.team.id,
			project,
			environment.map(EnvironmentId),
		)
		.await?;
		let pool = pool::list(&s.db, ctx.user.id, ctx.team.id, project, environment).await?;
		let lent_by = if servers.iter().any(|x| x.team_id != ctx.team.id) {
			grants::lent_to(&s.db, ctx.user.id, ctx.team.id)
				.await
				.unwrap_or_default()
				.into_iter()
				.map(|l| (l.server_id, l.owner_name))
				.collect()
		} else {
			HashMap::new()
		};
		Ok(Self {
			team: ctx.team.id,
			servers,
			lent_by,
			pool,
		})
	}

	#[must_use]
	pub fn servers(&self) -> &[Server] {
		&self.servers
	}

	#[must_use]
	pub fn any_active(&self) -> bool {
		self.servers
			.iter()
			.any(|x| x.status == ServerStatus::Active)
	}

	/// The environment's pool: what Auto picks among.
	#[must_use]
	pub fn pool(&self) -> &[PoolServer] {
		&self.pool
	}

	/// ` (lent by Owner)` after the name of a server the team does not own, nothing otherwise.
	#[must_use]
	pub fn lent_note(&self, server: &Server) -> String {
		if server.team_id == self.team {
			return String::new();
		}
		match self.lent_by.get(&server.id) {
			Some(owner) => format!(" (lent by {owner})"),
			None => " (lent)".to_owned(),
		}
	}

	/// The lines of the select: Auto first when there is a pool, then the servers.
	#[must_use]
	pub fn choices(&self) -> Vec<Choice> {
		let auto = [
			("spread", "Auto: spread across the environment's pool"),
			("binpack", "Auto: fill servers one by one"),
		];
		let auto = auto
			.into_iter()
			.filter(|_| !self.pool.is_empty())
			.map(|(value, text)| Choice {
				value: value.to_owned(),
				text: text.to_owned(),
				enabled: true,
			});
		let servers = self.servers.iter().map(|server| {
			let enabled = server.status == ServerStatus::Active;
			let mut text = format!("{}{}", server.name, self.lent_note(server));
			if !enabled {
				let _ = write!(text, " ({})", server.status.label());
			}
			Choice {
				value: server.id.0.to_string(),
				text,
				enabled,
			}
		});
		auto.chain(servers).collect()
	}

	/// The `<option>`s of the select: Auto first when there is a pool, then the servers.
	pub fn options(&self) -> Markup {
		html! {
			@if !self.pool.is_empty() {
				option value="spread" { "Auto: spread across the environment's pool" }
				option value="binpack" { "Auto: fill servers one by one" }
			}
			@for server in &self.servers {
				option value=(server.id.0) disabled[server.status != ServerStatus::Active] {
					(server.name)
					(self.lent_note(server))
					@if server.status != ServerStatus::Active { " (" (server.status.label()) ")" }
				}
			}
		}
	}
}

/// What the select's value says: `spread`, `binpack` or a server's id.
///
/// # Errors
/// "Pick a server." for anything else.
pub fn parse(raw: &str) -> Result<Where, ServerError> {
	let raw = raw.trim();
	match Policy::parse(raw) {
		Some(policy @ (Policy::Spread | Policy::Binpack)) => Ok(Where::Auto(policy)),
		_ => raw
			.parse::<i64>()
			.map(|id| Where::Server(ServerId(id)))
			.map_err(|_| ServerError::Validation("Pick a server.".to_owned())),
	}
}

/// How an Auto-placed resource was placed, one muted line for its page; nothing for a pinned
/// one or when the lookup fails.
pub async fn placed(s: &AppState, kind: Kind, id: i64) -> Option<(Policy, String)> {
	podkit_core::placement::service::why(&s.db, kind, id)
		.await
		.ok()
		.flatten()
}

/// The line itself, for under the Server fact.
pub fn placed_note(placed: Option<&(Policy, String)>) -> Markup {
	html! {
		@if let Some((policy, why)) = placed {
			p class="text-xs font-normal text-muted-foreground" { "Placed by " (policy.as_str()) ": " (why) }
		}
	}
}

#[cfg(test)]
mod unit {
	use super::*;

	#[test]
	fn the_select_value_is_a_policy_or_a_server() {
		assert_eq!(parse("spread").unwrap(), Where::Auto(Policy::Spread));
		assert_eq!(parse(" binpack ").unwrap(), Where::Auto(Policy::Binpack));
		assert_eq!(parse("42").unwrap(), Where::Server(ServerId(42)));
		for bad in ["", "pinned", "x", "4.2"] {
			assert_eq!(
				crate::error::message(&parse(bad).unwrap_err()),
				"Pick a server."
			);
		}
	}
}
