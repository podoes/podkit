//! The Data tab: the database's tables, one page of a table's rows, a read-only SQL box and,
//! where the team turned write mode on, an editor for one row. See `podkit_core::databases::data`.
//!
//! Row values are never written into a Datastar expression: they reach the page as text and as
//! the values of form controls, which bind their signals themselves.

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chadcn::{Attributes, Label};
use chadcn_components::button::{Button, Size, Variant};
use chadcn_components::card::Card;
use chadcn_components::choice::Checkbox;
use chadcn_components::field::{Input, SelectField, TextArea};
use chadcn_components::table::Table;
use datastar::axum::ReadSignals;
use maud::{Markup, Render, html};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use url::form_urlencoded::Serializer;

use super::{Tab, database_url, forbid_unless_allowed, load, page};
use crate::components::{
	BannerKind, Tone, badge, empty_state, glyph, icon, notice, search_field, signal_error,
};
use crate::extract::TeamCtx;
use crate::sse::js_string;
use crate::{error, sse};
use podkit_core::auth::permission::{Action, Resource};
use podkit_core::databases::data::{
	self, Browse, Change, ChangeKind, Column, Page, Start, TableInfo, Values,
};
use podkit_core::error::ServerError;
use podkit_core::ids::{DatabaseId, ProjectId, TeamId};
use podkit_core::state::AppState;

const DB: &str = "/teams/{team_id}/projects/{project_id}/databases/{database_id}";

pub fn router() -> Router<AppState> {
	Router::new()
		.route(&format!("{DB}/data"), get(data_page))
		.route(&format!("{DB}/data/query"), post(run_query))
		.route(&format!("{DB}/data/row"), post(save_row))
		.route(&format!("{DB}/data/row/delete"), post(delete_row))
}

type DbPath = Path<(TeamId, ProjectId, DatabaseId)>;

#[derive(Debug, Default, Deserialize)]
struct Params {
	schema: Option<String>,
	table: Option<String>,
	column: Option<String>,
	value: Option<String>,
	after: Option<String>,
	before: Option<String>,
	offset: Option<u64>,
	/// The row of this page in the editor.
	edit: Option<usize>,
	/// The editor for a new row.
	new: Option<bool>,
}

impl Params {
	/// The filter, when a column is picked.
	fn filter(&self) -> Option<(String, String)> {
		let column = self.column.clone().filter(|c| !c.is_empty())?;
		Some((column, self.value.clone().unwrap_or_default()))
	}
}

/// The address of one table, filtered and positioned as asked.
fn link(
	base: &str,
	schema: &str,
	table: &str,
	filter: Option<&(String, String)>,
	start: Option<&Start>,
	extra: Option<(&str, &str)>,
) -> String {
	let mut query = Serializer::new(String::new());
	query
		.append_pair("schema", schema)
		.append_pair("table", table);
	if let Some((column, value)) = filter {
		query
			.append_pair("column", column)
			.append_pair("value", value);
	}
	if let Some((name, value)) = start.and_then(Start::parameter) {
		query.append_pair(name, &value);
	}
	if let Some((name, value)) = extra {
		query.append_pair(name, value);
	}
	format!("{base}/data?{}", query.finish())
}

/// A count as the list shows it.
fn count(n: i64) -> String {
	let digits = n.to_string();
	let mut out = String::with_capacity(digits.len() + digits.len() / 3);
	for (i, c) in digits.chars().enumerate() {
		if i > 0 && (digits.len() - i).is_multiple_of(3) {
			out.push(',');
		}
		out.push(c);
	}
	out
}

fn table_list(base: &str, tables: &[TableInfo], picked: Option<(&str, &str)>) -> Markup {
	let mut schemas: Vec<&str> = tables.iter().map(|t| t.schema.as_str()).collect();
	schemas.dedup();
	let body = html! {
			@if tables.is_empty() {
				(empty_state("database", "No tables yet", Some("Tables appear here once something creates them."), None))
			} @else {
				div class="contents" data-signals="{_table_find: ''}" {
					div data-on:input="$_table_find = evt.target.value.toLowerCase()" {
						(search_field("find-table", "table", "Find a table", None))
					}
					nav class="ui-data-tables" aria-label="Tables" {
						@for schema in schemas {
							p class="cn-help font-mono" { (schema) }
							ul {
								@for t in tables.iter().filter(|t| t.schema == schema) {
									li data-name=(format!("{}.{}", t.schema, t.name).to_lowercase())
										data-show="el.dataset.name.includes($_table_find)" {
										a href=(link(base, &t.schema, &t.name, None, None, None))
											aria-current=[(picked == Some((t.schema.as_str(), t.name.as_str()))).then_some("page")] {
											(icon("file-text"))
											span { (t.name) }
											@if let Some(rows) = t.rows { small class="cn-help" { (count(rows)) } }
										}
									}
								}
							}
						}
					}
				}
			}
	};
	Card::new().title("Tables").body(body).render()
}

fn cell(cell: &proto::data::DataCell) -> Markup {
	html! {
		@match cell.value.as_deref() {
			None => span class="ui-data-null" { "NULL" },
			Some("") => span class="ui-data-null" { "empty" },
			Some(value) => span class="ui-data-value" { (value) @if cell.cut { "… (cut)" } },
		}
	}
}

/// The rows of a result, each with its own action in a last column when `action` gives one.
fn grid(
	caption: &str,
	columns: &[&str],
	rows: &[Vec<proto::data::DataCell>],
	action: Option<&dyn Fn(usize) -> Markup>,
) -> Markup {
	// A table with no columns has nothing to draw, and chadcn's refuses an empty row.
	if columns.is_empty() {
		return html! {};
	}
	let table = columns.iter().copied().chain(action.map(|_| "")).fold(
		Table::new(Label(caption))
			.stacked()
			.class("ui-data-grid font-mono"),
		Table::column,
	);
	rows.iter()
		.enumerate()
		.fold(table, |table, (i, row)| {
			table.row(row.iter().map(cell).chain(action.map(|action| action(i))))
		})
		.render()
}

/// The picked table of a page load.
struct Picked<'a> {
	base: &'a str,
	schema: &'a str,
	table: &'a str,
	params: &'a Params,
	/// Write mode is on and the person may use it.
	writes: bool,
}

impl Picked<'_> {
	fn here(&self, extra: Option<(&str, &str)>) -> String {
		let start = Start::parse(
			self.params.after.as_deref(),
			self.params.before.as_deref(),
			self.params.offset,
		)
		.unwrap_or(Start::First);
		let filter = self.params.filter();
		link(
			self.base,
			self.schema,
			self.table,
			filter.as_ref(),
			Some(&start),
			extra,
		)
	}

	fn rows(&self, found: &Page, estimate: Option<i64>) -> Markup {
		let columns: Vec<&str> = found.columns.iter().map(|c| c.name.as_str()).collect();
		let keyed = found.columns.iter().any(|c| c.key.is_some());
		let writes = self.writes && keyed;
		let filter = self.params.filter();
		let step = |start: &Option<Start>, label: &str| match start {
			Some(start) => {
				let href = link(
					self.base,
					self.schema,
					self.table,
					filter.as_ref(),
					Some(start),
					None,
				);
				Button::link(label, &href).render()
			}
			None => Button::new(label).disabled(true).render(),
		};
		let edit = |i: usize| {
			let cut = found.rows[i].iter().any(|c| c.cut);
			html! {
				@if cut {
					span class="cn-help" { "Too long to edit" }
				} @else {
					(Button::link("Edit", &self.here(Some(("edit", &i.to_string()))))
						.variant(Variant::Ghost)
						.size(Size::Small)
						.trailing(html! { span class="ui-visually-hidden" { " row " (i + 1) } }))
				}
			}
		};
		let add = writes.then(|| {
			Button::link("Add row", &self.here(Some(("new", "true"))))
				.icon(glyph("plus"))
				.render()
		});
		let column_filter = columns.iter().fold(
			SelectField::new(Label("Filter column"), "column").option("", "No filter"),
			|select, column| select.option(column, column),
		);
		let column_filter = match &filter {
			Some((column, _)) => column_filter.selected(column),
			None => column_filter,
		};
		let mut value_filter = Input::new(Label("Filter value"), "value").placeholder("equals");
		if let Some((_, value)) = &filter {
			value_filter = value_filter.value(value);
		}
		let title = format!("{}.{}", self.schema, self.table);
		let estimate = estimate.map(|n| format!("about {} rows", count(n)));
		let head = html! {
			div class="flex flex-wrap items-center gap-3" {
				@if let Some(estimate) = &estimate { (badge(Tone::Neutral, estimate)) }
				@if let Some(add) = add { (add) }
			}
		};
		let body = html! {
			div class="flex flex-col gap-4" {
					form class="ui-data-filter" method="get" action={ (self.base) "/data" } {
						input type="hidden" name="schema" value=(self.schema);
						input type="hidden" name="table" value=(self.table);
						div class="ui-bare" { (column_filter) }
						div class="ui-bare" { (value_filter) }
						(Button::new("Filter").submit())
					}
					@if self.writes && !keyed {
						p class="cn-help" { "This table has no primary key, so its rows cannot be edited." }
					}
					@if found.rows.is_empty() {
						(empty_state("file-text", "No rows", None, None))
					} @else {
						(grid(&format!("Rows of {}.{}", self.schema, self.table), &columns, &found.rows, writes.then_some(&edit as &dyn Fn(usize) -> Markup)))
					}
					@if found.truncated { p class="cn-help" { "This page was cut at 5 MB." } }
					div class="flex flex-wrap items-center justify-between gap-2" {
						span class="cn-help" { (found.rows.len()) " rows shown" }
						div class="flex gap-2" {
							(step(&found.previous, "Previous"))
							(step(&found.next, "Next"))
						}
					}
			}
		};
		Card::new()
			.title(&title)
			.action(head)
			.body(body)
			.class("ui-data-rows")
			.render()
	}

	/// The editor of one row, or of a new one when `row` is `None`.
	fn editor(&self, columns: &[Column], row: Option<&[proto::data::DataCell]>) -> Markup {
		let names: Vec<&str> = columns.iter().map(|c| c.name.as_str()).collect();
		let old: Map<String, Value> = row
			.map(|row| {
				names
					.iter()
					.zip(row)
					.map(|(name, c)| ((*name).to_owned(), c.value.clone().into()))
					.collect()
			})
			.unwrap_or_default();
		let url = format!("{}/data/row", self.base);
		let back = self.here(None);
		let title = if row.is_some() { "Edit row" } else { "Add row" };
		let description = if row.is_some() {
			"The change is made only while the row still reads as shown here."
		} else {
			"An empty field takes the column's default."
		};
		let carried = [
			("schema", self.schema.to_owned()),
			("table", self.table.to_owned()),
			("cols", json!(names).to_string()),
			("old", Value::Object(old).to_string()),
			(
				"kind",
				if row.is_some() { "update" } else { "insert" }.to_owned(),
			),
			("back", back.clone()),
		];
		let confirm = format!("Type {} to confirm", self.table);
		let form = html! {
				form id="row-editor" class="flex flex-col gap-4" data-signals="{_row_error: ''}"
					method="post" "data-on:submit"={ "evt.preventDefault(); @post(" (js_string(&url)) ")" } {
					@for (signal, value) in &carried {
						input type="hidden" value=(value) data-bind=(signal);
					}
					@for (i, column) in columns.iter().enumerate() {
						(field(i, column, row.and_then(|r| r.get(i)), row.is_some()))
					}
					(Input::new(Label(&confirm), "row_confirm")
						.autocomplete("off")
						.class("font-mono")
						.attr("spellcheck", "false")
						.attr("data-bind", "row_confirm"))
					(signal_error("_row_error"))
					div class="flex flex-wrap justify-end gap-2" {
						(Button::link("Cancel", &back))
						@if row.is_some() {
							(Button::new("Delete row")
								.variant(Variant::DangerSolid)
								.attr("data-on:click", format_args!("@post({})", js_string(&format!("{url}/delete")))))
						}
						(Button::new("Save").variant(Variant::Primary).submit())
					}
				}
		};
		Card::new()
			.title(title)
			.description(description)
			.body(form)
			.render()
	}
}

/// One column of the editor. A value it cannot set is shown and left alone.
fn field(
	i: usize,
	column: &Column,
	shown: Option<&proto::data::DataCell>,
	editing: bool,
) -> Markup {
	let value = shown.and_then(|c| c.value.as_deref());
	let id = format!("row-v{i}");
	let null = format!("row-n{i}");
	let help = html! { (column.data_type) @if column.key.is_some() { ", primary key" } };
	let area = TextArea::new(Label(&column.name), &id)
		.rows(1)
		.help(help)
		.class("font-mono text-sm")
		.value(if column.writable {
			value.unwrap_or_default()
		} else {
			value.unwrap_or("NULL")
		});
	html! {
		div class="ui-data-field" {
			@if column.writable {
				(area.attr("spellcheck", "false").attr("data-bind", format_args!("v{i}")))
				(Checkbox::new(Label("NULL"), &null)
					.checked(editing && value.is_none())
					.attr("data-bind", format_args!("n{i}")))
			} @else {
				(area.flag("readonly"))
			}
		}
	}
}

/// What the SQL box shows under itself.
fn outcome(result: Result<&proto::data::DataResult, &str>) -> Markup {
	html! {
		div id="data-result" class="flex flex-col gap-3" aria-live="polite" {
			@match result {
				Ok(result) => {
					@if result.rows.is_empty() {
						p class="cn-help" { "The statement returned no rows." }
					} @else {
						(grid("Query result", &result.columns.iter().map(String::as_str).collect::<Vec<_>>(), &result.rows, None))
						p class="cn-help" {
							(result.rows.len()) " rows"
							@if result.truncated { ", cut at 1,000 rows or 5 MB" }
						}
					}
				}
				Err(message) => (notice(BannerKind::Error, &html! { (message) }, None)),
			}
		}
	}
}

fn sql_box(base: &str, timeout_s: i32) -> Markup {
	let run = format!("@post({})", js_string(&format!("{base}/data/query")));
	let body = html! {
		div class="flex flex-col gap-4" {
			form class="flex flex-col gap-3" data-signals="{_querying: false}" data-indicator:_querying
				method="post" "data-on:submit"={ "evt.preventDefault(); " (run) } {
				div class="ui-bare" {
					(TextArea::new(Label("SQL query"), "sql")
						.rows(5)
						.class("font-mono text-sm")
						.attr("placeholder", "select 1;")
						.attr("spellcheck", "false")
						.attr("data-bind", "sql"))
				}
				div class="flex flex-wrap items-center gap-3" {
					(Button::new("Run")
						.variant(Variant::Primary)
						.icon(glyph("play"))
						.submit()
						.attr("data-attr:disabled", "$_querying"))
					p class="cn-help" {
						"Read only: one statement, run by a login that cannot write, with a " (timeout_s)
						" s timeout, 1,000 rows at most. Use the console for writes."
					}
				}
			}
			div id="data-result" {}
		}
	};
	Card::new().title("SQL").body(body).render()
}

async fn data_page(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, database)): DbPath,
	Query(params): Query<Params>,
) -> Result<Markup, Response> {
	forbid_unless_allowed(&ctx, Tab::Data)?;
	let (project, d) = load(&s, &ctx, project, database).await?;
	if !Tab::Data.applies(d.database.engine) {
		return Err(error::page(&ctx, &ServerError::DatabaseNotFound));
	}
	let base = database_url(ctx.team.id, project.id, d.database.id);
	let content = content(&s, &ctx, project.id, d.database.id, &base, &params).await;
	Ok(page(&s, &ctx, &project, &d, Tab::Data, &content).await)
}

async fn content(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	database: DatabaseId,
	base: &str,
	params: &Params,
) -> Markup {
	let (user, team) = (ctx.user.id, ctx.team.id);
	let failed = |e: &ServerError| notice(BannerKind::Error, &html! { (error::message(e)) }, None);
	let settings = match data::settings(&s.db, user, team).await {
		Ok(settings) => settings,
		Err(e) => return failed(&e),
	};
	let tables = match data::tables(s, user, team, project, database).await {
		Ok(tables) => tables,
		Err(e) => return failed(&e),
	};
	let may_update = ctx.perms.can(Action::Update, Resource::Database);
	let picked = params.schema.as_deref().zip(params.table.as_deref());
	let rows = match picked {
		None => Card::new()
			.title("Rows")
			.body(empty_state(
				"file-text",
				"No table picked",
				Some("Pick a table to see its rows, 50 at a time."),
				None,
			))
			.render(),
		Some((schema, table)) => {
			let view = Picked {
				base,
				schema,
				table,
				params,
				writes: settings.write_mode && may_update,
			};
			let start = Start::parse(
				params.after.as_deref(),
				params.before.as_deref(),
				params.offset,
			);
			let found = match start {
				Ok(start) => {
					let browse = Browse {
						schema: schema.to_owned(),
						table: table.to_owned(),
						filter: params.filter(),
						start,
					};
					data::browse(s, user, team, project, database, &browse).await
				}
				Err(e) => Err(e),
			};
			match found {
				Ok(found) => {
					let estimate = tables
						.iter()
						.find(|t| t.schema == schema && t.name == table)
						.and_then(|t| t.rows);
					let editable = view.writes && found.columns.iter().any(|c| c.key.is_some());
					let editor = editable
						.then(|| match (params.edit, params.new) {
							(Some(i), _) => found
								.rows
								.get(i)
								.map(|row| view.editor(&found.columns, Some(row))),
							(None, Some(true)) => Some(view.editor(&found.columns, None)),
							_ => None,
						})
						.flatten();
					html! {
						@if let Some(editor) = editor { (editor) }
						(view.rows(&found, estimate))
					}
				}
				Err(e) => failed(&e),
			}
		}
	};
	html! {
		div class="ui-data" {
			(table_list(base, &tables, picked))
			div class="ui-data-main" {
				(rows)
				@if may_update { (sql_box(base, settings.timeout_s)) }
			}
		}
	}
}

#[derive(Deserialize)]
struct QuerySignals {
	#[serde(default)]
	sql: String,
}

async fn run_query(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, database)): DbPath,
	ReadSignals(sig): ReadSignals<QuerySignals>,
) -> Response {
	let result = data::query(&s, ctx.user.id, ctx.team.id, project, database, &sig.sql).await;
	let shown = match &result {
		Ok(result) => outcome(Ok(result)),
		Err(e) => outcome(Err(&error::message(e))),
	};
	sse::patch(&shown).into_response()
}

/// The editor's signals: `v0`, `n0`, … are the value and the `NULL` box of each column.
fn change_from(signals: &Map<String, Value>, kind: Option<ChangeKind>) -> Option<Change> {
	let text = |name: &str| signals.get(name).and_then(Value::as_str);
	let old: Values = serde_json::from_str(text("old")?).ok()?;
	let columns: Vec<String> = serde_json::from_str(text("cols")?).ok()?;
	let kind = match kind {
		Some(kind) => kind,
		None if text("kind")? == "insert" => ChangeKind::Insert,
		None => ChangeKind::Update,
	};
	let mut set = Values::new();
	for (i, column) in columns.iter().enumerate() {
		// A column that cannot be set has no control, so no signal.
		let Some(value) = text(&format!("v{i}")) else {
			continue;
		};
		let null = signals.get(&format!("n{i}")).and_then(Value::as_bool) == Some(true);
		let value = (!null).then(|| value.to_owned());
		let keep = match kind {
			ChangeKind::Insert => value.as_deref() != Some(""),
			// A textarea gives back `\n` for every line end.
			ChangeKind::Update => {
				old.get(column)
					.map(|old| old.as_ref().map(|o| o.replace("\r\n", "\n")))
					!= Some(value.clone())
			}
			ChangeKind::Delete => false,
		};
		if keep {
			set.insert(column.clone(), value);
		}
	}
	Some(Change {
		schema: text("schema")?.to_owned(),
		table: text("table")?.to_owned(),
		kind,
		old,
		set,
		confirm: text("row_confirm").unwrap_or_default().to_owned(),
	})
}

async fn change_row(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	database: DatabaseId,
	signals: &Map<String, Value>,
	kind: Option<ChangeKind>,
) -> Response {
	let fail = |message: &str| sse::signals(&json!({ "_row_error": message })).into_response();
	let Some(change) = change_from(signals, kind) else {
		return fail("The editor is out of date: reload the page.");
	};
	match data::change(s, ctx.user.id, ctx.team.id, project, database, &change).await {
		Ok(()) => {
			// Back to the page of the table the editor was opened on, and nowhere else.
			let base = database_url(ctx.team.id, project, database);
			let back = signals
				.get("back")
				.and_then(Value::as_str)
				.filter(|b| b.starts_with(&format!("{base}/data?")));
			sse::redirect(back.unwrap_or(&format!("{base}/data"))).into_response()
		}
		Err(e) => fail(&error::message(&e)),
	}
}

async fn save_row(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, database)): DbPath,
	ReadSignals(signals): ReadSignals<Map<String, Value>>,
) -> Response {
	change_row(&s, &ctx, project, database, &signals, None).await
}

async fn delete_row(
	State(s): State<AppState>,
	ctx: TeamCtx,
	Path((_, project, database)): DbPath,
	ReadSignals(signals): ReadSignals<Map<String, Value>>,
) -> Response {
	change_row(
		&s,
		&ctx,
		project,
		database,
		&signals,
		Some(ChangeKind::Delete),
	)
	.await
}

#[cfg(test)]
mod tests;
