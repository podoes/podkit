//! The data view of a Postgres or `MySQL` database: its tables, their rows, one read-only
//! statement at a time and, where the team turned it on, editing single rows.
//!
//! The agent runs everything inside the database's container. Reads are held to reading by the
//! database itself (see [`proto::data`]). Row data passes through and is never stored or logged.

mod routes;
pub mod sql;

use std::collections::BTreeMap;
use std::time::Duration;

use axum::http::Method;
use proto::Engine;
use proto::data::{DataCell, DataRequest, DataResult, FEATURE_DATA_VIEW};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

pub use routes::{router, settings_router};
pub use sql::Start;

use super::{Database, DatabaseStatus, decrypt_credentials};
use crate::audit::{self, Diff, Target};
use crate::auth::permission::{self, Action, Resource, authorize};
use crate::auth::tokens::require_reveal;
use crate::error::{AppResult, ServerError};
use crate::ids::{DatabaseId, ProjectId, TeamId, UserId};
use crate::secret_providers::redact::Redactor;
use crate::state::AppState;
use crate::{scope, servers, throttle};

/// Rows of one page of a table.
pub const PAGE_ROWS: usize = 50;
/// Data view requests one user may make in a minute.
pub const REQUESTS_PER_MINUTE: i64 = 120;
/// Bytes a statement may be.
const MAX_STATEMENT: usize = 100 * 1024;
/// Characters of a statement the audit log keeps.
const AUDITED_STATEMENT: usize = 500;

/// A team's settings of the data view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::FromRow)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "DatabasesDataSettings"))]
pub struct Settings {
	/// Rows can be inserted, edited and deleted.
	#[sqlx(rename = "data_write")]
	pub write_mode: bool,
	/// Seconds a statement may run.
	#[sqlx(rename = "data_timeout_s")]
	pub timeout_s: i32,
}

/// A table or view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct TableInfo {
	pub schema: String,
	pub name: String,
	/// The planner's estimate; `None` when the database has none yet.
	pub rows: Option<i64>,
}

/// How a column's values are written back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum ColumnKind {
	Number,
	Binary,
	Text,
}

/// One column of a table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Column {
	pub name: String,
	pub data_type: String,
	pub kind: ColumnKind,
	/// Its place in the primary key.
	pub key: Option<i64>,
	/// The schema of the `=` of its primary key index. Postgres only.
	#[serde(skip)]
	pub equals: Option<String>,
	/// Write mode can set it.
	pub writable: bool,
}

/// One page of a table.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "DatabasesDataPage"))]
pub struct Page {
	pub columns: Vec<Column>,
	pub rows: Vec<Vec<DataCell>>,
	/// The page was cut at the size limit.
	pub truncated: bool,
	#[serde(skip)]
	pub previous: Option<Start>,
	#[serde(skip)]
	pub next: Option<Start>,
}

/// Which rows of which table.
#[derive(Debug, Clone)]
pub struct Browse {
	pub schema: String,
	pub table: String,
	/// Only rows where this column equals this.
	pub filter: Option<(String, String)>,
	pub start: Start,
}

/// Values by column name; `None` is `NULL`.
pub type Values = BTreeMap<String, Option<String>>;

/// What write mode does to one row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum ChangeKind {
	Insert,
	Update,
	Delete,
}

impl ChangeKind {
	const fn action(self) -> &'static str {
		match self {
			Self::Insert => "database.row.insert",
			Self::Update => "database.row.update",
			Self::Delete => "database.row.delete",
		}
	}
}

/// One change to one row.
#[derive(Clone, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "openapi", schemars(rename = "DatabasesDataChange"))]
pub struct Change {
	pub schema: String,
	pub table: String,
	pub kind: ChangeKind,
	/// Every column of the row as it was shown, for `update` and `delete`: the change applies
	/// only while the row still reads so.
	#[serde(default)]
	pub old: Values,
	/// The columns to set, for `insert` and `update`.
	#[serde(default)]
	pub set: Values,
	/// The table's name, typed by the person.
	pub confirm: String,
}

/// The team's settings. Any member may ask.
///
/// # Errors
/// `NotFound` outside the team.
pub async fn settings(db: &PgPool, user: UserId, team: TeamId) -> AppResult<Settings> {
	if !permission::granted(db, user, team).await?.is_member() {
		return Err(ServerError::NotFound);
	}
	stored(db, team).await
}

async fn stored(db: &PgPool, team: TeamId) -> AppResult<Settings> {
	Ok(
		sqlx::query_as("SELECT data_write, data_timeout_s FROM teams WHERE id = $1")
			.bind(team)
			.fetch_one(db)
			.await?,
	)
}

/// Replaces the team's settings; needs `update team`.
///
/// # Errors
/// `Forbidden`, or `Validation` for a timeout outside 1 to 60 seconds.
pub async fn set_settings(
	s: &AppState,
	user: UserId,
	team: TeamId,
	new: Settings,
) -> AppResult<()> {
	authorize(&s.db, user, team, Action::Update, Resource::Team).await?;
	if !(1..=60).contains(&new.timeout_s) {
		return Err(ServerError::Validation(
			"the statement timeout must be between 1 and 60 seconds".to_owned(),
		));
	}
	let old = stored(&s.db, team).await?;
	sqlx::query("UPDATE teams SET data_write = $2, data_timeout_s = $3 WHERE id = $1")
		.bind(team)
		.bind(new.write_mode)
		.bind(new.timeout_s)
		.execute(&s.db)
		.await?;
	audit::log(
		&s.db,
		user,
		team,
		"team.data_view",
		Target::none("team"),
		Diff::new()
			.change("write_mode", old.write_mode, new.write_mode)
			.change("timeout_s", old.timeout_s, new.timeout_s),
	)
	.await;
	Ok(())
}

/// A database a caller may work on the data of.
struct Open {
	database: Database,
	settings: Settings,
	engine: Engine,
}

/// The checks every data request passes. Row data is as secret as the password that reads it,
/// so an API token needs `read:sensitive` too.
async fn open(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: DatabaseId,
	action: Action,
) -> AppResult<Open> {
	authorize(&s.db, user, team, action, Resource::Database).await?;
	require_reveal()?;
	let database = scope::database(&s.db, team, project, id).await?;
	let engine = database.engine();
	if !matches!(engine, Engine::Postgres | Engine::Mysql) {
		return Err(ServerError::Validation(
			"only Postgres and MySQL have a data view".to_owned(),
		));
	}
	throttle::book(
		&s.db,
		&format!("q:{}", user.0),
		REQUESTS_PER_MINUTE,
		time::Duration::minutes(1),
	)
	.await?;
	Ok(Open {
		settings: stored(&s.db, team).await?,
		database,
		engine,
	})
}

/// Sends statements to the agent of the database's server.
async fn send(s: &AppState, open: &Open, sql: String, write: bool) -> AppResult<DataResult> {
	let database = &open.database;
	let Some(container) = database
		.container_id
		.as_deref()
		.filter(|_| database.status == DatabaseStatus::Running)
	else {
		return Err(ServerError::Conflict(
			"the database is not running".to_owned(),
		));
	};
	let server = servers::find(&s.db, database.server_id)
		.await?
		.ok_or(ServerError::ServerNotFound)?;
	let client = s.agents.client(s, &server).await?;
	let health = client.health().await?;
	if !health.features.iter().any(|f| f == FEATURE_DATA_VIEW) {
		return Err(ServerError::Conflict(format!(
			"the agent on server {} (version {}) is too old for the data view: update podkit-agent",
			server.name, health.version
		)));
	}
	let timeout_s = u32::try_from(open.settings.timeout_s).unwrap_or(10);
	Ok(client
		.json_within(
			Duration::from_secs(u64::from(timeout_s) + 60),
			Method::POST,
			&format!("/v1/containers/{container}/data"),
			Some(&DataRequest {
				engine: open.engine,
				sql,
				write,
				timeout_s,
			}),
		)
		.await?)
}

fn text(cell: Option<&DataCell>) -> Option<&str> {
	cell.and_then(|c| c.value.as_deref())
}

async fn list(s: &AppState, open: &Open) -> AppResult<Vec<TableInfo>> {
	let result = send(s, open, sql::tables(open.engine).to_owned(), false).await?;
	Ok(result
		.rows
		.iter()
		.map(|row| TableInfo {
			schema: text(row.first()).unwrap_or_default().to_owned(),
			name: text(row.get(1)).unwrap_or_default().to_owned(),
			rows: text(row.get(2))
				.and_then(|n| n.parse().ok())
				.filter(|n| *n >= 0),
		})
		.collect())
}

/// The tables and views of the database. Needs `read database`.
///
/// # Errors
/// `Forbidden`, `DatabaseNotFound`, `Conflict` for a stopped database or an old agent,
/// `TooManyAttempts` past the rate limit.
pub async fn tables(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: DatabaseId,
) -> AppResult<Vec<TableInfo>> {
	let open = open(s, user, team, project, id, Action::Read).await?;
	list(s, &open).await
}

async fn columns(s: &AppState, open: &Open, schema: &str, table: &str) -> AppResult<Vec<Column>> {
	let query = sql::columns(open.engine, schema, table)?;
	let result = send(s, open, query, false).await?;
	if result.rows.is_empty() {
		return Err(ServerError::NotFound);
	}
	Ok(result
		.rows
		.iter()
		.map(|row| {
			let category = text(row.get(3)).unwrap_or_default();
			let kind = match (open.engine, category) {
				(Engine::Postgres, "N")
				| (
					Engine::Mysql,
					"tinyint" | "smallint" | "mediumint" | "int" | "bigint" | "decimal" | "float"
					| "double" | "year",
				) => ColumnKind::Number,
				(
					Engine::Mysql,
					"binary" | "varbinary" | "tinyblob" | "blob" | "mediumblob" | "longblob"
					| "bit" | "geometry",
				) => ColumnKind::Binary,
				_ => ColumnKind::Text,
			};
			Column {
				name: text(row.first()).unwrap_or_default().to_owned(),
				data_type: text(row.get(1)).unwrap_or_default().to_owned(),
				kind,
				key: text(row.get(2)).and_then(|k| k.parse().ok()),
				equals: text(row.get(5)).map(str::to_owned),
				// An array reads as JSON, which is not how Postgres takes one back; binary
				// text would be stored as it is typed.
				writable: text(row.get(4)) != Some("true")
					&& kind != ColumnKind::Binary
					&& !(open.engine == Engine::Postgres && category == "A"),
			}
		})
		.collect())
}

/// The columns of the primary key, in key order.
fn primary_key(columns: &[Column]) -> Vec<&Column> {
	let mut key: Vec<&Column> = columns.iter().filter(|c| c.key.is_some()).collect();
	key.sort_by_key(|c| c.key);
	key
}

fn column<'a>(columns: &'a [Column], name: &str) -> AppResult<&'a Column> {
	columns
		.iter()
		.find(|c| c.name == name)
		.ok_or_else(|| ServerError::Validation(format!("the table has no column {name}")))
}

/// The primary key of `row`, unless a value of it was cut.
fn cursor(columns: &[Column], key: &[&Column], row: &[DataCell]) -> Option<Vec<String>> {
	key.iter()
		.map(|k| {
			let at = columns.iter().position(|c| c.name == k.name)?;
			let cell = row.get(at).filter(|c| !c.cut)?;
			cell.value.clone()
		})
		.collect()
}

/// One page of a table, by its primary key where it has one. Needs `read database`.
///
/// # Errors
/// As [`tables`], and `NotFound` for a table the database does not list.
pub async fn browse(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: DatabaseId,
	input: &Browse,
) -> AppResult<Page> {
	let open = open(s, user, team, project, id, Action::Read).await?;
	let columns = columns(s, &open, &input.schema, &input.table).await?;
	let key = primary_key(&columns);
	let filter = match &input.filter {
		Some((name, value)) => Some((column(&columns, name)?, value.as_str())),
		None => None,
	};
	let query = sql::rows(
		open.engine,
		&sql::table(open.engine, &input.schema, &input.table)?,
		&key,
		filter,
		&input.start,
		PAGE_ROWS + 1,
	)?;
	let mut result = send(s, &open, query, false).await?;
	let more = result.rows.len() > PAGE_ROWS;
	result.rows.truncate(PAGE_ROWS);
	let backwards = matches!(input.start, Start::Before(_));
	if backwards {
		result.rows.reverse();
	}
	let (previous, next) = if key.is_empty() {
		let offset = match input.start {
			Start::Offset(offset) => offset,
			_ => 0,
		};
		let shown = u64::try_from(result.rows.len()).unwrap_or(0);
		(
			(offset > 0).then(|| Start::Offset(offset.saturating_sub(PAGE_ROWS as u64))),
			(more || result.truncated).then(|| Start::Offset(offset + shown)),
		)
	} else {
		let at = |row: Option<&Vec<DataCell>>| row.and_then(|r| cursor(&columns, &key, r));
		let (first, last) = (at(result.rows.first()), at(result.rows.last()));
		let has_previous = match input.start {
			Start::After(_) => true,
			Start::Before(_) => more,
			Start::First | Start::Offset(_) => false,
		};
		let has_next = backwards || more || result.truncated;
		(
			first.filter(|_| has_previous).map(Start::Before),
			last.filter(|_| has_next).map(Start::After),
		)
	};
	Ok(Page {
		columns,
		rows: result.rows,
		truncated: result.truncated,
		previous,
		next,
	})
}

/// `statement` as the audit log keeps it: the database's password masked, then cut.
fn audited(s: &AppState, database: &Database, statement: &str) -> String {
	let redactor = Redactor::default();
	if let Ok(credentials) = decrypt_credentials(&s.secrets, database) {
		redactor.add(&credentials.password);
	}
	redactor
		.apply(statement)
		.chars()
		.take(AUDITED_STATEMENT)
		.collect()
}

fn target(database: &Database, project: ProjectId) -> Target {
	Target::new("database", database.id)
		.named(&database.name)
		.in_project(project)
}

/// Runs one statement as the read-only role. Needs `update database`. The statement is audited
/// whether it works or not; its result is not kept.
///
/// # Errors
/// As [`tables`], and `Conflict` with the database's message when it refuses the statement.
pub async fn query(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: DatabaseId,
	statement: &str,
) -> AppResult<DataResult> {
	let open = open(s, user, team, project, id, Action::Update).await?;
	let statement = statement.trim();
	if statement.is_empty() || statement.len() > MAX_STATEMENT || statement.contains('\0') {
		return Err(ServerError::Validation(
			"enter a statement of at most 100 KB".to_owned(),
		));
	}
	let result = send(s, &open, statement.to_owned(), false).await;
	let diff = Diff::new().set("statement", audited(s, &open.database, statement));
	let diff = match &result {
		Ok(result) => diff.set("rows", result.rows.len()),
		Err(_) => diff.set("failed", true),
	};
	audit::log(
		&s.db,
		user,
		team,
		"database.query",
		target(&open.database, project),
		diff,
	)
	.await;
	result
}

fn fields<'a>(columns: &'a [Column], values: &'a Values) -> AppResult<Vec<sql::Field<'a>>> {
	values
		.iter()
		.map(|(name, value)| Ok((column(columns, name)?, value.as_deref())))
		.collect()
}

/// Inserts, edits or deletes one row, as the database's own user. Needs `update database` and
/// the team's write mode.
///
/// # Errors
/// As [`tables`]; `Conflict` with write mode off, for a table with no primary key, or when the
/// row no longer reads as `old`; `Validation` for a wrong confirmation or column.
pub async fn change(
	s: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	id: DatabaseId,
	change: &Change,
) -> AppResult<()> {
	let open = open(s, user, team, project, id, Action::Update).await?;
	if !open.settings.write_mode {
		return Err(ServerError::Conflict(
			"write mode is off for this team".to_owned(),
		));
	}
	if change.confirm != change.table {
		return Err(ServerError::Validation(format!(
			"type the table's name, {}, to confirm",
			change.table
		)));
	}
	let columns = columns(s, &open, &change.schema, &change.table).await?;
	if primary_key(&columns).is_empty() {
		return Err(ServerError::Conflict(
			"a table without a primary key cannot be edited".to_owned(),
		));
	}
	let set = fields(&columns, &change.set)?;
	if let Some((c, _)) = set.iter().find(|(c, _)| !c.writable) {
		return Err(ServerError::Validation(format!(
			"the column {} cannot be set here",
			c.name
		)));
	}
	let old = fields(&columns, &change.old)?;
	if change.kind != ChangeKind::Insert && old.len() != columns.len() {
		return Err(ServerError::Validation(
			"every column of the row as it was shown is needed".to_owned(),
		));
	}
	if change.kind == ChangeKind::Update && set.is_empty() {
		return Err(ServerError::Validation("nothing to change".to_owned()));
	}
	let table = sql::table(open.engine, &change.schema, &change.table)?;
	let statement = match change.kind {
		ChangeKind::Insert => sql::insert(open.engine, &table, &set)?,
		ChangeKind::Update => sql::change(open.engine, &table, &old, Some(&set))?,
		ChangeKind::Delete => sql::change(open.engine, &table, &old, None)?,
	};
	let result = send(s, &open, statement, true).await?;
	if result.matched != Some(1) {
		return Err(ServerError::Conflict(
			"the row changed or is gone since it was read: reload the table and try again"
				.to_owned(),
		));
	}
	// Names only: the values are row data.
	let names: Vec<&str> = change.set.keys().map(String::as_str).collect();
	audit::log(
		&s.db,
		user,
		team,
		change.kind.action(),
		target(&open.database, project),
		Diff::new()
			.set("table", format!("{}.{}", change.schema, change.table))
			.set("columns", names.join(", ")),
	)
	.await;
	Ok(())
}

#[cfg(test)]
mod tests;
