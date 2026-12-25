//! The statements the data view composes. Every name and value a person picked goes through
//! [`ident`] or [`value`].

use std::fmt::Write as _;

use proto::Engine;

use super::{Column, ColumnKind};
use crate::error::{AppResult, ServerError};

fn no_nul(text: &str) -> AppResult<&str> {
	if text.contains('\0') {
		return Err(ServerError::Validation(
			"a name or value must not contain a NUL byte".to_owned(),
		));
	}
	Ok(text)
}

/// `name` as a quoted identifier of the engine.
///
/// # Errors
/// `Validation` for an empty name or one with a NUL byte.
pub fn ident(engine: Engine, name: &str) -> AppResult<String> {
	if no_nul(name)?.is_empty() {
		return Err(ServerError::Validation("a name is missing".to_owned()));
	}
	let quote = if engine == Engine::Postgres { '"' } else { '`' };
	let doubled = name.replace(quote, &format!("{quote}{quote}"));
	Ok(format!("{quote}{doubled}{quote}"))
}

fn is_number(text: &str) -> bool {
	let text = text.strip_prefix('-').unwrap_or(text);
	let (whole, fraction) = text.split_once('.').unwrap_or((text, "0"));
	[whole, fraction]
		.iter()
		.all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

/// `text` as a literal the database converts to the column's type. A Postgres literal is an
/// `E''` string, which reads the same whatever the server's settings are. A `MySQL` one is
/// hexadecimal, and a number for a numeric column, which `MySQL` would otherwise compare as a
/// float.
///
/// # Errors
/// `Validation` for a NUL byte, or text that is no number for a numeric `MySQL` column.
pub fn value(engine: Engine, kind: ColumnKind, text: Option<&str>) -> AppResult<String> {
	let Some(text) = text else {
		return Ok("NULL".to_owned());
	};
	no_nul(text)?;
	if engine == Engine::Postgres {
		return Ok(format!(
			"E'{}'",
			text.replace('\\', "\\\\").replace('\'', "''")
		));
	}
	if kind == ColumnKind::Number {
		if !is_number(text) {
			return Err(ServerError::Validation(format!("{text} is not a number")));
		}
		return Ok(text.to_owned());
	}
	let mut hex = String::with_capacity(text.len() * 2);
	for byte in text.bytes() {
		let _ = write!(hex, "{byte:02x}");
	}
	Ok(format!("CONVERT(X'{hex}' USING utf8mb4)"))
}

/// The quoted `schema.table`.
pub fn table(engine: Engine, schema: &str, name: &str) -> AppResult<String> {
	Ok(format!(
		"{}.{}",
		ident(engine, schema)?,
		ident(engine, name)?
	))
}

/// The tables and views a person can browse, with the planner's row estimate.
pub fn tables(engine: Engine) -> &'static str {
	if engine == Engine::Postgres {
		"SELECT n.nspname AS schema, c.relname AS name, c.reltuples::bigint AS rows \
		 FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
		 WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f') AND NOT c.relispartition \
		 AND n.nspname !~ '^pg_' AND n.nspname <> 'information_schema' ORDER BY 1, 2"
	} else {
		"SELECT table_schema AS `schema`, table_name AS `name`, table_rows AS `rows` \
		 FROM information_schema.tables WHERE table_schema = DATABASE() ORDER BY 2"
	}
}

/// The columns of one table, with each one's place in the primary key.
pub fn columns(engine: Engine, schema: &str, name: &str) -> AppResult<String> {
	let schema = value(engine, ColumnKind::Text, Some(schema))?;
	let name = value(engine, ColumnKind::Text, Some(name))?;
	Ok(if engine == Engine::Postgres {
		format!(
			"SELECT a.attname AS name, pg_catalog.format_type(a.atttypid, a.atttypmod) AS type, \
			 pg_catalog.array_position(i.indkey::int2[], a.attnum) AS key, \
			 t.typcategory AS category, \
			 (a.attgenerated <> '' OR a.attidentity = 'a') AS generated, \
			 (SELECT en.nspname FROM pg_catalog.pg_opclass oc \
			 JOIN pg_catalog.pg_amop am ON am.amopfamily = oc.opcfamily \
			 AND am.amoplefttype = oc.opcintype AND am.amoprighttype = oc.opcintype \
			 AND am.amopstrategy = 3 \
			 JOIN pg_catalog.pg_operator o ON o.oid = am.amopopr \
			 JOIN pg_catalog.pg_namespace en ON en.oid = o.oprnamespace \
			 WHERE oc.oid = (i.indclass::pg_catalog.oid[])[pg_catalog.array_position(\
			 i.indkey::int2[], a.attnum)]) AS equals \
			 FROM pg_catalog.pg_attribute a \
			 JOIN pg_catalog.pg_type t ON t.oid = a.atttypid \
			 JOIN pg_catalog.pg_class c ON c.oid = a.attrelid \
			 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
			 LEFT JOIN pg_catalog.pg_index i ON i.indrelid = c.oid AND i.indisprimary \
			 WHERE n.nspname = {schema} AND c.relname = {name} AND a.attnum > 0 \
			 AND NOT a.attisdropped AND c.relkind IN ('r', 'p', 'v', 'm', 'f') \
			 AND n.nspname !~ '^pg_' AND n.nspname <> 'information_schema' ORDER BY a.attnum"
		)
	} else {
		format!(
			"SELECT c.column_name AS `name`, c.column_type AS `type`, s.seq_in_index AS `key`, \
			 c.data_type AS `category`, IF(c.extra LIKE '%GENERATED%' \
			 AND c.extra NOT LIKE '%DEFAULT_GENERATED%', 'true', 'false') AS `generated` \
			 FROM information_schema.columns c LEFT JOIN information_schema.statistics s \
			 ON s.table_schema = c.table_schema AND s.table_name = c.table_name \
			 AND s.column_name = c.column_name AND s.index_name = 'PRIMARY' \
			 WHERE c.table_schema = {schema} AND c.table_name = {name} \
			 AND c.table_schema = DATABASE() ORDER BY c.ordinal_position"
		)
	})
}

/// Where a page of rows starts.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub enum Start {
	First,
	/// The rows after this primary key.
	After(Vec<String>),
	/// The rows before this primary key, read backwards.
	Before(Vec<String>),
	/// For a table with no primary key.
	Offset(u64),
}

/// One page of a table, `limit` rows of it, in primary key order where there is one.
pub fn rows(
	engine: Engine,
	table: &str,
	key: &[&Column],
	filter: Option<(&Column, &str)>,
	start: &Start,
	limit: usize,
) -> AppResult<String> {
	let names = key
		.iter()
		.map(|c| ident(engine, &c.name))
		.collect::<AppResult<Vec<_>>>()?;
	let mut conditions = Vec::new();
	if let Some((column, text)) = filter {
		conditions.push(format!(
			"{} = {}",
			ident(engine, &column.name)?,
			value(engine, column.kind, Some(text))?
		));
	}
	if let Start::After(cursor) | Start::Before(cursor) = start {
		if key.is_empty() || cursor.len() != key.len() {
			return Err(ServerError::Validation(
				"the page position does not match the table's primary key".to_owned(),
			));
		}
		let values = key
			.iter()
			.zip(cursor)
			.map(|(c, v)| value(engine, c.kind, Some(v)))
			.collect::<AppResult<Vec<_>>>()?;
		let than = if matches!(start, Start::After(_)) {
			">"
		} else {
			"<"
		};
		conditions.push(format!(
			"({}) {than} ({})",
			names.join(", "),
			values.join(", ")
		));
	}
	let mut sql = format!("SELECT * FROM {table}");
	if !conditions.is_empty() {
		sql = format!("{sql} WHERE {}", conditions.join(" AND "));
	}
	if !names.is_empty() {
		let direction = if matches!(start, Start::Before(_)) {
			" DESC"
		} else {
			""
		};
		let order: Vec<String> = names.iter().map(|n| format!("{n}{direction}")).collect();
		sql = format!("{sql} ORDER BY {}", order.join(", "));
	}
	sql = format!("{sql} LIMIT {limit}");
	if let Start::Offset(offset) = start {
		sql = format!("{sql} OFFSET {offset}");
	}
	Ok(sql)
}

/// A column and the value a row shows for it.
pub type Field<'a> = (&'a Column, Option<&'a str>);

fn assignments(engine: Engine, fields: &[Field<'_>], joint: &str) -> AppResult<String> {
	let parts = fields
		.iter()
		.map(|(c, v)| {
			Ok(format!(
				"{} = {}",
				ident(engine, &c.name)?,
				value(engine, c.kind, *v)?
			))
		})
		.collect::<AppResult<Vec<_>>>()?;
	Ok(parts.join(joint))
}

/// The condition that picks the row `old` showed: its primary key, and every column still
/// holding the value shown.
fn unchanged(engine: Engine, old: &[Field<'_>]) -> AppResult<String> {
	let key: Vec<Field<'_>> = old
		.iter()
		.copied()
		.filter(|(c, _)| c.key.is_some())
		.collect();
	if engine == Engine::Postgres {
		// The write runs as the superuser with the database's own `search_path`, so every
		// operator and function says where it is from. The key's operator is the one of its
		// index, which for a type of an extension is not in `pg_catalog`.
		let key = key
			.iter()
			.map(|(c, v)| {
				Ok(format!(
					"{} OPERATOR({}.=) {}",
					ident(engine, &c.name)?,
					ident(engine, c.equals.as_deref().unwrap_or("pg_catalog"))?,
					value(engine, c.kind, *v)?
				))
			})
			.collect::<AppResult<Vec<_>>>()?
			.join(" AND ");
		// The same text the row was read as, whatever the columns' types are.
		let shown: serde_json::Map<String, serde_json::Value> = old
			.iter()
			.map(|(c, v)| {
				(
					c.name.clone(),
					v.map_or(serde_json::Value::Null, Into::into),
				)
			})
			.collect();
		let shown = serde_json::Value::Object(shown).to_string();
		return Ok(format!(
			"{key} AND (SELECT pg_catalog.jsonb_object_agg(key, value) \
			 FROM pg_catalog.json_each_text(pg_catalog.row_to_json(pk_row.*))) \
			 OPERATOR(pg_catalog.=) {}::pg_catalog.jsonb",
			value(engine, ColumnKind::Text, Some(&shown))?
		));
	}
	let mut condition = assignments(engine, &key, " AND ")?;
	for (column, shown) in old {
		let name = ident(engine, &column.name)?;
		let printed = if column.kind == ColumnKind::Binary {
			format!("IF(LENGTH({name}) = 0, '', CONCAT('0x', HEX(CAST({name} AS BINARY))))")
		} else {
			format!("CAST({name} AS CHAR)")
		};
		condition = format!(
			"{condition} AND BINARY {printed} <=> BINARY {}",
			value(engine, ColumnKind::Text, *shown)?
		);
	}
	Ok(condition)
}

fn matched(engine: Engine, statement: &str) -> String {
	if engine == Engine::Postgres {
		// A table others inherit from can hold the key twice: more than one row is undone.
		format!(
			"BEGIN;\n{statement};\n\\set pk_n :ROW_COUNT\nSELECT :pk_n OPERATOR(pg_catalog.<=) 1 AS pk_one \\gset\n\
			 \\if :pk_one\nCOMMIT;\n\\else\nROLLBACK;\n\\endif\n\\echo pk:n :pk_n"
		)
	} else {
		format!("START TRANSACTION;\n{statement};\nSELECT CONCAT('pk:n ', ROW_COUNT());\nCOMMIT;")
	}
}

/// Inserts one row; columns left out take their default.
pub fn insert(engine: Engine, table: &str, set: &[Field<'_>]) -> AppResult<String> {
	let names = set
		.iter()
		.map(|(c, _)| ident(engine, &c.name))
		.collect::<AppResult<Vec<_>>>()?;
	let values = set
		.iter()
		.map(|(c, v)| value(engine, c.kind, *v))
		.collect::<AppResult<Vec<_>>>()?;
	let statement = if set.is_empty() && engine == Engine::Postgres {
		format!("INSERT INTO {table} DEFAULT VALUES")
	} else {
		format!(
			"INSERT INTO {table} ({}) VALUES ({})",
			names.join(", "),
			values.join(", ")
		)
	};
	Ok(matched(engine, &statement))
}

/// `UPDATE` (with `set`) or `DELETE` of the one row `old` showed, only if it still reads so.
/// Prints how many rows matched: 0 means it changed or is gone.
pub fn change(
	engine: Engine,
	table: &str,
	old: &[Field<'_>],
	set: Option<&[Field<'_>]>,
) -> AppResult<String> {
	let condition = unchanged(engine, old)?;
	let target = format!("{table} AS pk_row");
	let statement = match set {
		Some(set) => {
			let set = assignments(engine, set, ", ")?;
			format!("UPDATE {target} SET {set} WHERE {condition}")
		}
		None => format!("DELETE FROM {target} WHERE {condition}"),
	};
	if engine == Engine::Postgres {
		return Ok(matched(engine, &statement));
	}
	// MySQL counts an update by the rows it changed, not the ones it matched, so the row is
	// counted and locked first.
	Ok(format!(
		"START TRANSACTION;\nSELECT COUNT(*) INTO @pk_n FROM {target} WHERE {condition} FOR UPDATE;\n\
		 {statement};\nSELECT CONCAT('pk:n ', @pk_n);\nCOMMIT;"
	))
}
