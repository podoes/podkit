//! The server firewall: an opt-in nftables ruleset that the `podkit-firewall` helper (a tiny
//! root process, see `crates/firewall`) keeps in its own table, `inet podkit`, on one server.
//!
//! podkit holds what the team *wants* (a few explicit allows and, optionally, the ranges SSH
//! is limited to); the helper holds what is *in force*. Nothing is applied by saving: the
//! Firewall page previews the change as a diff and applies it with a confirm window. The
//! helper reverts the change after 60 s unless podkit confirms it, and podkit confirms only
//! after it has reached the server again over a fresh connection, so a ruleset that cuts podkit
//! off takes itself back.
//!
//! - [`service`] is what the web UI calls: authorize, scope, validate, store, talk to the
//!   helper through the agent, audit.
//! - [`policy()`] turns the stored rows into the helper's [`Policy`].
//!
//! A machine has one firewall, however many teams have a server row for it
//! ([`crate::servers::host_ids`]). Its rules are kept on one of those rows, the [`keeper`]:
//! the oldest one whose agent has answered. On a remote host that row's team controls the
//! firewall and the others read it; the `local` host is the instance administrator's.

pub mod service;

#[cfg(test)]
mod tests;

use podkit_firewall::policy::{Allow, Policy, Proto, Source};
use proto::cidr::Cidr;
use sqlx::{PgConnection, PgExecutor, PgPool};

use crate::error::ServerError;
use crate::ids::{FirewallRuleId, ServerId, TeamId};
use crate::servers;

/// Most explicit allows of one server.
pub const MAX_RULES: i64 = 100;
/// Longest note on a rule.
pub const MAX_NOTE: usize = 80;

const UNIQUE: &str = "server_firewall_rules_server_id_proto_port_source_key";

/// What a team wants of a server's firewall.
#[derive(Debug, Clone, PartialEq, Eq, Default, sqlx::FromRow)]
pub struct Settings {
	/// Applied (and confirmed) at least once and not turned off since.
	pub enabled: bool,
	/// SSH is limited to these ranges when the list is not empty.
	pub ssh_sources: Vec<String>,
	/// The next bootstrap installs the root helper.
	pub install_helper: bool,
}

/// One explicit allow.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct Rule {
	pub id: FirewallRuleId,
	pub proto: String,
	pub port: i32,
	/// A range, or `None` for anyone.
	pub source: Option<String>,
	pub note: String,
}

impl Rule {
	/// `tcp 5432 from 10.0.0.0/24`, as one short phrase.
	#[must_use]
	pub fn summary(&self) -> String {
		match &self.source {
			Some(s) => format!("{} {} from {s}", self.proto, self.port),
			None => format!("{} {} from anywhere", self.proto, self.port),
		}
	}
}

/// What a new allow is asked with, as the form sends it.
#[derive(Debug, Clone, Default)]
pub struct RuleInput {
	pub proto: String,
	pub port: String,
	pub source: String,
	pub note: String,
}

/// A checked allow, in the form it is stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewRule {
	pub proto: Proto,
	pub port: u16,
	pub source: Option<String>,
	pub note: String,
}

impl RuleInput {
	/// Checks what the table cannot and puts the range in its normal form.
	///
	/// # Errors
	/// [`ServerError::Validation`] with a message the form can show.
	pub fn parse(&self) -> Result<NewRule, ServerError> {
		let bad = |m: &str| Err(ServerError::Validation(m.to_owned()));
		let proto = match self.proto.trim() {
			"tcp" | "" => Proto::Tcp,
			"udp" => Proto::Udp,
			_ => return bad("The protocol is TCP or UDP."),
		};
		let port = match self.port.trim().parse::<u16>() {
			Ok(p) if p > 0 => p,
			_ => return bad("The port is a number from 1 to 65535."),
		};
		let source = match self.source.trim() {
			"" => None,
			raw => match Cidr::parse(raw) {
				Ok(c) => Some(c.to_string()),
				Err(_) => return bad("The source is an address or a range such as 10.0.0.0/24."),
			},
		};
		let note = self.note.trim();
		if note.chars().count() > MAX_NOTE {
			return bad("The note can hold 80 characters.");
		}
		if note.chars().any(char::is_control) {
			return bad("The note cannot hold control characters.");
		}
		Ok(NewRule {
			proto,
			port,
			source,
			note: note.to_owned(),
		})
	}
}

/// Checks and normalizes the ranges SSH is limited to (one per line, or separated by commas or
/// spaces).
///
/// # Errors
/// [`ServerError::Validation`] naming the first range that does not parse.
pub fn parse_ssh_sources(raw: &str) -> Result<Vec<String>, ServerError> {
	let mut out: Vec<String> = Vec::new();
	for part in raw
		.split(|c: char| c == ',' || c.is_whitespace())
		.filter(|s| !s.is_empty())
	{
		let cidr = Cidr::parse(part)
			.map_err(|_| ServerError::Validation(format!("{part} is not an address or a range")))?;
		let cidr = cidr.to_string();
		if !out.contains(&cidr) {
			out.push(cidr);
		}
	}
	if out.len() > podkit_firewall::policy::MAX_SSH_SOURCES {
		return Err(ServerError::Validation(format!(
			"SSH can be limited to {} ranges",
			podkit_firewall::policy::MAX_SSH_SOURCES
		)));
	}
	Ok(out)
}

/// The helper's policy for a server: its SSH port, the SSH ranges and the allows.
///
/// # Errors
/// [`ServerError::Validation`] when a stored value does not fit the helper's types (the table
/// and [`RuleInput::parse`] keep that from happening).
pub fn policy(ssh_port: i32, settings: &Settings, rules: &[Rule]) -> Result<Policy, ServerError> {
	let bad = |what: &str| ServerError::Validation(format!("invalid stored firewall {what}"));
	let source = |s: &str| Source::try_from(s.to_owned()).map_err(|_| bad("range"));
	let mut allows = Vec::with_capacity(rules.len());
	for r in rules {
		allows.push(Allow {
			proto: if r.proto == "udp" {
				Proto::Udp
			} else {
				Proto::Tcp
			},
			port: u16::try_from(r.port).map_err(|_| bad("port"))?,
			source: r.source.as_deref().map(source).transpose()?,
		});
	}
	Ok(Policy {
		ssh_port: u16::try_from(ssh_port).map_err(|_| bad("SSH port"))?,
		ssh_sources: settings
			.ssh_sources
			.iter()
			.map(|s| source(s))
			.collect::<Result<_, _>>()?,
		allows,
	})
}

/// The row that holds a host's firewall, and the team that row belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Keeper {
	pub row: ServerId,
	pub team: TeamId,
}

/// The oldest of `rows` whose agent has answered, so a row somebody added for a host they
/// cannot reach never takes control of it.
async fn first_of(conn: &mut PgConnection, rows: &[i64]) -> Result<Keeper, sqlx::Error> {
	let (row, team): (i64, i64) = sqlx::query_as(
		"SELECT id, team_id FROM servers WHERE id = ANY($1)
		ORDER BY agent_version IS NULL, id LIMIT 1",
	)
	.bind(rows)
	.fetch_one(conn)
	.await?;
	Ok(Keeper {
		row: ServerId(row),
		team: TeamId(team),
	})
}

/// Moves the rule set of the host onto `keeper` and drops what its other rows hold. Rows saved
/// before the host had one rule set can disagree: the one in force wins (the newest enabled),
/// then the keeper's own draft, then the newest draft. Nothing is merged, so no port that one
/// of them closes is opened by another.
async fn gather(
	conn: &mut PgConnection,
	hosts: &[i64],
	keeper: ServerId,
) -> Result<(), sqlx::Error> {
	sqlx::query("SELECT id FROM servers WHERE id = ANY($1) ORDER BY id FOR UPDATE")
		.bind(hosts)
		.fetch_all(&mut *conn)
		.await?;
	let source: Option<i64> = sqlx::query_scalar(
		"SELECT s.id FROM servers s LEFT JOIN server_firewalls f ON f.server_id = s.id
		WHERE s.id = ANY($1) AND (f.server_id IS NOT NULL
			OR EXISTS (SELECT 1 FROM server_firewall_rules r WHERE r.server_id = s.id))
		ORDER BY f.enabled IS TRUE DESC, (f.enabled IS NOT TRUE AND s.id = $2) DESC,
			f.updated_at DESC NULLS LAST, s.id
		LIMIT 1",
	)
	.bind(hosts)
	.bind(keeper.0)
	.fetch_optional(&mut *conn)
	.await?;
	let Some(source) = source else {
		return Ok(());
	};
	let others: Vec<i64> = hosts.iter().copied().filter(|h| *h != source).collect();
	for sql in [
		"DELETE FROM server_firewall_rules WHERE server_id = ANY($1)",
		"DELETE FROM server_firewalls WHERE server_id = ANY($1)",
	] {
		sqlx::query(sql).bind(&others).execute(&mut *conn).await?;
	}
	if source != keeper.0 {
		for sql in [
			"UPDATE server_firewall_rules SET server_id = $2 WHERE server_id = $1",
			"UPDATE server_firewalls SET server_id = $2 WHERE server_id = $1",
		] {
			sqlx::query(sql)
				.bind(source)
				.bind(keeper.0)
				.execute(&mut *conn)
				.await?;
		}
	}
	Ok(())
}

async fn host_rows(conn: &mut PgConnection, server: ServerId) -> Result<Vec<i64>, sqlx::Error> {
	Ok(servers::host_ids(conn, server)
		.await?
		.into_iter()
		.map(|h| h.0)
		.collect())
}

/// Where the rule set of the host of `server` is, after bringing it there.
///
/// # Errors
/// The database fails.
pub async fn keeper(db: &PgPool, server: ServerId) -> Result<Keeper, sqlx::Error> {
	let mut tx = db.begin().await?;
	let hosts = host_rows(&mut tx, server).await?;
	let keeper = first_of(&mut tx, &hosts).await?;
	if hosts.len() > 1 {
		gather(&mut tx, &hosts, keeper.row).await?;
	}
	tx.commit().await?;
	Ok(keeper)
}

/// Before the server rows `leaving` are deleted: the rule set stays with the machine, on a
/// row that stays, when there is one.
///
/// # Errors
/// The database fails.
pub async fn hand_over(conn: &mut PgConnection, leaving: &[ServerId]) -> Result<(), sqlx::Error> {
	for &server in leaving {
		let hosts = host_rows(conn, server).await?;
		let staying: Vec<i64> = hosts
			.iter()
			.copied()
			.filter(|h| !leaving.contains(&ServerId(*h)))
			.collect();
		if !staying.is_empty() {
			let next = first_of(conn, &staying).await?;
			gather(conn, &hosts, next.row).await?;
		}
	}
	Ok(())
}

/// The server's settings; the defaults when it has no row (the firewall off).
pub async fn settings(db: impl PgExecutor<'_>, server: ServerId) -> Result<Settings, sqlx::Error> {
	Ok(sqlx::query_as::<_, Settings>(
		"SELECT enabled, ssh_sources, install_helper FROM server_firewalls WHERE server_id = $1",
	)
	.bind(server.0)
	.fetch_optional(db)
	.await?
	.unwrap_or_default())
}

/// The server's explicit allows, in the order they were added.
pub async fn rules(db: impl PgExecutor<'_>, server: ServerId) -> Result<Vec<Rule>, sqlx::Error> {
	sqlx::query_as::<_, Rule>(
		"SELECT id, proto, port, source, note FROM server_firewall_rules \
		 WHERE server_id = $1 ORDER BY created_at, id",
	)
	.bind(server.0)
	.fetch_all(db)
	.await
}

/// How many allows the server has.
pub async fn rule_count(db: impl PgExecutor<'_>, server: ServerId) -> Result<i64, sqlx::Error> {
	sqlx::query_scalar("SELECT COUNT(*) FROM server_firewall_rules WHERE server_id = $1")
		.bind(server.0)
		.fetch_one(db)
		.await
}

/// Adds an allow; a second one of the same protocol, port and source is a conflict.
pub async fn add_rule(
	db: impl PgExecutor<'_>,
	server: ServerId,
	rule: &NewRule,
) -> Result<FirewallRuleId, ServerError> {
	let id = FirewallRuleId::generate();
	sqlx::query(
		"INSERT INTO server_firewall_rules (id, server_id, proto, port, source, note) \
		 VALUES ($1, $2, $3, $4, $5, $6)",
	)
	.bind(id.0)
	.bind(server.0)
	.bind(rule.proto.as_str())
	.bind(i32::from(rule.port))
	.bind(&rule.source)
	.bind(&rule.note)
	.execute(db)
	.await
	.map_err(|e| {
		if crate::db::is_unique_violation(&e, UNIQUE) {
			ServerError::Conflict("That allow is already in the list.".to_owned())
		} else {
			e.into()
		}
	})?;
	Ok(id)
}

/// Removes an allow of the server; `None` when there was none with that id.
pub async fn delete_rule(
	db: impl PgExecutor<'_>,
	server: ServerId,
	id: FirewallRuleId,
) -> Result<Option<Rule>, sqlx::Error> {
	sqlx::query_as::<_, Rule>(
		"DELETE FROM server_firewall_rules WHERE id = $1 AND server_id = $2 \
		 RETURNING id, proto, port, source, note",
	)
	.bind(id.0)
	.bind(server.0)
	.fetch_optional(db)
	.await
}

/// Stores the SSH ranges, keeping the enabled flag.
pub async fn set_ssh_sources(
	db: impl PgExecutor<'_>,
	server: ServerId,
	sources: &[String],
) -> Result<(), sqlx::Error> {
	sqlx::query(
		"INSERT INTO server_firewalls (server_id, ssh_sources) VALUES ($1, $2) \
		 ON CONFLICT (server_id) DO UPDATE SET ssh_sources = $2, updated_at = NOW()",
	)
	.bind(server.0)
	.bind(sources)
	.execute(db)
	.await?;
	Ok(())
}

/// Asks the next bootstrap to install the helper (or not).
pub async fn set_install_helper(
	db: impl PgExecutor<'_>,
	server: ServerId,
	wanted: bool,
) -> Result<(), sqlx::Error> {
	sqlx::query(
		"INSERT INTO server_firewalls (server_id, install_helper) VALUES ($1, $2) \
		 ON CONFLICT (server_id) DO UPDATE SET install_helper = $2, updated_at = NOW()",
	)
	.bind(server.0)
	.bind(wanted)
	.execute(db)
	.await?;
	Ok(())
}

/// Flips the enabled flag, keeping the ranges.
pub async fn set_enabled(
	db: impl PgExecutor<'_>,
	server: ServerId,
	enabled: bool,
) -> Result<(), sqlx::Error> {
	sqlx::query(
		"INSERT INTO server_firewalls (server_id, enabled) VALUES ($1, $2) \
		 ON CONFLICT (server_id) DO UPDATE SET enabled = $2, updated_at = NOW()",
	)
	.bind(server.0)
	.bind(enabled)
	.execute(db)
	.await?;
	Ok(())
}
