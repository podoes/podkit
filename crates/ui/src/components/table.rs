//! Table: semantic `<table>` with a sticky header and a row header, in a scrollable
//! region that a keyboard can focus. Below 36rem of its own width the table stacks: each
//! row becomes a block and every cell shows its column name (`data-label`), so nothing
//! needs sideways scrolling on a phone. A column with no name (a row menu) has no label, and
//! `cn-table-act` on its cell keeps it to the end of the row.

use chadcn::Label;
use chadcn_components::table::Table;
use maud::{Markup, Render};

/// `caption` names the table for assistive technology and for the focusable scroll region
/// (it is visually hidden: the page's own heading is the visible title). `headers` are the
/// column names; the first cell of every row is the row header. A row shorter than
/// `headers` is filled with empty cells.
pub fn table(id: &str, caption: &str, headers: &[&str], rows: &[Vec<Markup>]) -> Markup {
	let table = headers.iter().fold(
		Table::new(Label(caption)).id(id).row_headers().stacked(),
		|table, header| table.column(*header),
	);
	rows.iter()
		.fold(table, |table, row| {
			table.row(
				row.iter()
					.cloned()
					.chain(std::iter::repeat_with(Markup::default))
					.take(headers.len()),
			)
		})
		.render()
}

#[cfg(test)]
mod tests {
	use super::*;
	use maud::html;

	fn sample() -> Markup {
		table(
			"apps",
			"Applications",
			&["Name", "Status", "Updated"],
			&[
				vec![html! { "api" }, html! { "Running" }, html! { "now" }],
				vec![html! { "<b>web</b>" }, html! { "Failed" }],
			],
		)
	}

	#[test]
	fn the_region_is_named_by_the_caption_and_focusable() {
		let html = sample().into_string();
		assert!(html.contains("role=\"region\""), "{html}");
		assert!(html.contains("tabindex=\"0\""), "{html}");
		assert!(html.contains("aria-label=\"Applications\""), "{html}");
		assert!(
			html.contains("<caption class=\"cn-sr\">Applications</caption>"),
			"{html}"
		);
	}

	#[test]
	fn headers_are_column_headers_and_the_first_cell_is_the_row_header() {
		let html = sample().into_string();
		assert_eq!(html.matches("<th scope=\"col\">").count(), 3, "{html}");
		assert_eq!(html.matches("<th scope=\"row\">").count(), 2, "{html}");
		assert!(
			html.contains("<td data-label=\"Status\">Running</td>"),
			"{html}"
		);
		assert!(
			html.contains("<td data-label=\"Status\">Failed</td>"),
			"{html}"
		);
	}

	#[test]
	fn a_column_without_a_name_has_no_label_for_the_stacked_layout() {
		let html = table(
			"t",
			"T",
			&["Name", "Role", ""],
			&[vec![html! { "a" }, html! { "Owner" }, html! { "menu" }]],
		)
		.into_string();
		assert!(
			html.contains("<td data-label=\"Role\">Owner</td>"),
			"{html}"
		);
		assert!(
			html.contains("<td class=\"cn-table-act\">menu</td>"),
			"{html}"
		);
	}

	#[test]
	fn cells_given_as_text_are_escaped() {
		let html = table("t", "<script>", &["<h>"], &[vec![html! { "<b>x</b>" }]]).into_string();
		assert!(!html.contains("<script>"), "{html}");
		assert!(html.contains("&lt;h&gt;"), "{html}");
	}
}
