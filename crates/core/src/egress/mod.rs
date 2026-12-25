//! Outbound limits for the containers of limited teams (#297).
//!
//! A team is *limited* when it has a CPU or memory limit (see [`crate::quotas::guard`]). The
//! containers of a limited team may not reach the ports and address ranges the instance
//! administrator lists, and may not open more connections than a ceiling. The quota guard stamps
//! the policy ([`stamp`]) on every request that starts a container; the agent applies it in one
//! place (`agent/src/egress.rs`) and reports whether it did, which [`sync`] stores and
//! [`routes`] shows per server. A team the administrator [exempts](set_exempt) and a team
//! without limits get no stamp.
//!
//! The policy is rows of `instance_settings` (`egress.*`); a key that was never saved reads as
//! the factory value, so a fresh install is protected without anyone visiting the page.

pub mod routes;
pub mod sync;

use std::collections::BTreeMap;

use proto::{Egress, EgressRules};
use serde::{Deserialize, Serialize};
use sqlx::{PgExecutor, PgPool};

use crate::audit::{self, Diff, Target};
use crate::error::{AppResult, ServerError};
use crate::ids::{TeamId, UserId};
use crate::quotas::service::is_instance_admin;
use crate::state::AppState;

const ENABLED: &str = "egress.enabled";
const ENFORCEMENT: &str = "egress.enforcement";
const PORTS: &str = "egress.blocked_ports";
const CIDRS: &str = "egress.blocked_cidrs";
const MAX_CONNECTIONS: &str = "egress.max_connections";
const NEW_PER_SECOND: &str = "egress.new_per_second";

/// SMTP, and the ports stratum mining pools use that little else does.
pub const DEFAULT_PORTS: [u16; 6] = [25, 3333, 3334, 14433, 14444, 45700];
/// Link-local (the cloud metadata address and the pasta host mapping), private networks, shared
/// address space and unique local addresses.
pub const DEFAULT_CIDRS: [&str; 7] = [
	"169.254.0.0/16",
	"fe80::/10",
	"10.0.0.0/8",
	"172.16.0.0/12",
	"192.168.0.0/16",
	"100.64.0.0/10",
	"fc00::/7",
];
/// Most simultaneous connections one limited container may have.
pub const DEFAULT_MAX_CONNECTIONS: u32 = 2_000;
/// Most new connections per second one limited container may open.
pub const DEFAULT_NEW_PER_SECOND: u32 = 200;

/// What happens to a limited team's container on a server that cannot apply the policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum Enforcement {
	/// The container is not started; the deploy fails with the reason.
	Required,
	/// The container starts and the server shows as not enforced.
	BestEffort,
}

impl Enforcement {
	const fn key(self) -> &'static str {
		match self {
			Self::Required => "required",
			Self::BestEffort => "best_effort",
		}
	}

	fn parse(raw: &str) -> Option<Self> {
		match raw {
			"required" => Some(Self::Required),
			"best_effort" => Some(Self::BestEffort),
			_ => None,
		}
	}
}

/// The instance's outbound policy for limited teams.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "EgressSettings"))]
pub struct Settings {
	/// Whether any container is limited.
	pub enabled: bool,
	/// See [`Enforcement`].
	pub enforcement: Enforcement,
	/// What a limited container may not do.
	#[serde(flatten)]
	pub rules: EgressRules,
}

impl Default for Settings {
	fn default() -> Self {
		Self {
			enabled: true,
			enforcement: Enforcement::Required,
			rules: EgressRules {
				blocked_ports: DEFAULT_PORTS.to_vec(),
				blocked_cidrs: DEFAULT_CIDRS.map(str::to_owned).to_vec(),
				max_connections: DEFAULT_MAX_CONNECTIONS,
				new_per_second: DEFAULT_NEW_PER_SECOND,
			},
		}
	}
}

/// A change to the policy: what is left out stays as it is. A field the API does not know is
/// refused, so a misspelled one cannot read as "saved".
#[derive(Debug, Default, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", schemars(rename = "EgressChange"))]
pub struct Change {
	/// Turns the limits on or off.
	pub enabled: Option<bool>,
	/// See [`Enforcement`].
	pub enforcement: Option<Enforcement>,
	/// Destination ports refused.
	pub blocked_ports: Option<Vec<u16>>,
	/// Destination ranges refused.
	pub blocked_cidrs: Option<Vec<String>>,
	/// 0 is no limit.
	pub max_connections: Option<u32>,
	/// 0 is no limit.
	pub new_per_second: Option<u32>,
}

fn csv<T: ToString>(items: &[T]) -> String {
	items
		.iter()
		.map(ToString::to_string)
		.collect::<Vec<_>>()
		.join(",")
}

/// The policy now: the factory values with what the administrator saved on top.
///
/// # Errors
/// Database failures only.
pub async fn load(db: impl PgExecutor<'_>) -> Result<Settings, sqlx::Error> {
	let rows: Vec<(String, String)> =
		sqlx::query_as("SELECT key, value FROM instance_settings WHERE key LIKE 'egress.%'")
			.fetch_all(db)
			.await?;
	let mut settings = Settings::default();
	for (key, value) in rows {
		match key.as_str() {
			ENABLED => settings.enabled = value == "true",
			ENFORCEMENT => {
				if let Some(e) = Enforcement::parse(&value) {
					settings.enforcement = e;
				}
			}
			PORTS => {
				settings.rules.blocked_ports = value
					.split(',')
					.filter_map(|p| p.trim().parse().ok())
					.collect();
			}
			CIDRS => {
				settings.rules.blocked_cidrs = value
					.split(',')
					.map(str::trim)
					.filter(|c| !c.is_empty())
					.map(str::to_owned)
					.collect();
			}
			MAX_CONNECTIONS => settings.rules.max_connections = value.parse().unwrap_or(0),
			NEW_PER_SECOND => settings.rules.new_per_second = value.parse().unwrap_or(0),
			_ => {}
		}
	}
	if let Ok(rules) = settings.rules.normalized() {
		settings.rules = rules;
	}
	Ok(settings)
}

/// Saves a change of the policy, for the instance administrator, and returns it as it is now.
///
/// # Errors
/// `Forbidden` for anyone but the instance administrator; `Validation` for a port or range that
/// is not one, or a limit out of range.
pub async fn save(s: &AppState, user: UserId, change: Change) -> AppResult<Settings> {
	if !is_instance_admin(&s.db, user).await? {
		return Err(ServerError::Forbidden);
	}
	let before = load(&s.db).await?;
	let mut after = before.clone();
	if let Some(v) = change.enabled {
		after.enabled = v;
	}
	if let Some(v) = change.enforcement {
		after.enforcement = v;
	}
	if let Some(v) = change.blocked_ports {
		after.rules.blocked_ports = v;
	}
	if let Some(v) = change.blocked_cidrs {
		after.rules.blocked_cidrs = v;
	}
	if let Some(v) = change.max_connections {
		after.rules.max_connections = v;
	}
	if let Some(v) = change.new_per_second {
		after.rules.new_per_second = v;
	}
	after.rules = after
		.rules
		.normalized()
		.map_err(|m| ServerError::Validation(format!("{m}.")))?;
	let mut tx = s.db.begin().await?;
	for (key, value) in [
		(ENABLED, after.enabled.to_string()),
		(ENFORCEMENT, after.enforcement.key().to_owned()),
		(PORTS, csv(&after.rules.blocked_ports)),
		(CIDRS, csv(&after.rules.blocked_cidrs)),
		(MAX_CONNECTIONS, after.rules.max_connections.to_string()),
		(NEW_PER_SECOND, after.rules.new_per_second.to_string()),
	] {
		sqlx::query(
			"INSERT INTO instance_settings (key, value) VALUES ($1, $2)
			ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = NOW()",
		)
		.bind(key)
		.bind(value)
		.execute(&mut *tx)
		.await?;
	}
	tx.commit().await?;
	let diff = Diff::new()
		.changed("enabled", before.enabled, after.enabled)
		.changed(
			"enforcement",
			before.enforcement.key(),
			after.enforcement.key(),
		)
		.changed(
			"blocked_ports",
			csv(&before.rules.blocked_ports),
			csv(&after.rules.blocked_ports),
		)
		.changed(
			"blocked_cidrs",
			csv(&before.rules.blocked_cidrs),
			csv(&after.rules.blocked_cidrs),
		)
		.changed(
			"max_connections",
			before.rules.max_connections,
			after.rules.max_connections,
		)
		.changed(
			"new_per_second",
			before.rules.new_per_second,
			after.rules.new_per_second,
		);
	if let Some(team) = crate::teams::list_for_user(&s.db, user).await?.first() {
		audit::log(
			&s.db,
			user,
			team.id,
			"egress.settings",
			Target::none("instance"),
			diff,
		)
		.await;
	}
	Ok(after)
}

/// The stamp a launch request of `team` carries: `None` for a team that is not limited, one the
/// administrator exempted, or while the policy is off. `limited` is whether the quota guard found
/// a CPU or memory limit.
///
/// # Errors
/// Database failures only.
pub async fn stamp(db: &PgPool, team: TeamId, limited: bool) -> AppResult<Option<Egress>> {
	if !limited {
		return Ok(None);
	}
	let settings = load(db).await?;
	if !settings.enabled {
		return Ok(None);
	}
	let exempt: bool =
		sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM egress_exempt_teams WHERE team_id = $1)")
			.bind(team.0)
			.fetch_one(db)
			.await?;
	if exempt {
		return Ok(None);
	}
	Ok(Some(Egress {
		required: settings.enforcement == Enforcement::Required,
		rules: settings.rules,
	}))
}

/// Exempts a team from the limits, or ends the exemption. It reaches a team's containers when the
/// team next deploys them.
///
/// # Errors
/// `Forbidden` for anyone but the instance administrator; `NotFound` for a team that does not
/// exist.
pub async fn set_exempt(s: &AppState, user: UserId, team: TeamId, exempt: bool) -> AppResult<()> {
	if !is_instance_admin(&s.db, user).await? {
		return Err(ServerError::Forbidden);
	}
	let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM teams WHERE id = $1)")
		.bind(team.0)
		.fetch_one(&s.db)
		.await?;
	if !exists {
		return Err(ServerError::NotFound);
	}
	let changed = if exempt {
		sqlx::query("INSERT INTO egress_exempt_teams (team_id) VALUES ($1) ON CONFLICT DO NOTHING")
	} else {
		sqlx::query("DELETE FROM egress_exempt_teams WHERE team_id = $1")
	}
	.bind(team.0)
	.execute(&s.db)
	.await?
	.rows_affected()
		> 0;
	if changed {
		audit::log(
			&s.db,
			user,
			team,
			"egress.exempt",
			Target::none("team"),
			Diff::new().set("exempt", exempt),
		)
		.await;
	}
	Ok(())
}

/// The teams that are exempt, with their names.
///
/// # Errors
/// Database failures only.
pub async fn exempt_teams(db: &PgPool) -> Result<BTreeMap<i64, String>, sqlx::Error> {
	let rows: Vec<(i64, String)> = sqlx::query_as(
		"SELECT t.id, t.name FROM egress_exempt_teams e JOIN teams t ON t.id = e.team_id",
	)
	.fetch_all(db)
	.await?;
	Ok(rows.into_iter().collect())
}
