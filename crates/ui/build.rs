//! Generates the web UI stylesheet into `$OUT_DIR/app.css` and the components' script into
//! `$OUT_DIR/chadcn.js`. The stylesheet is in five parts:
//!
//! 0. chadcn: its `warm` theme and every component's stylesheet;
//! 1. `src/theme.css`: podkit's names for those tokens, and the fonts;
//! 2. `src/components.css`: hand-written rules for what utilities cannot express
//!    (top layer, anchor positioning, `@starting-style`, view transitions, ...);
//! 3. `src/css/*.css`, in file name order: one stylesheet per area of the app, so that two
//!    changes to different areas never touch the same file;
//! 4. the utilities: encre-css scans the templates under `src` for
//!    Tailwind-compatible classes and emits only the CSS they use.
//!
//! A class in a template must be a utility encre-css knows or a `.class` defined in
//! `components.css` or a file of `src/css`; anything else fails the build instead of silently styling nothing.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::{env, fs};

const UI_DIR: &str = "src";

/// The components whose script the pages need. `tests/design.rs` fails when a page names a
/// component with a script that is not here.
const SCRIPTS: &[&str] = &[
	"base",
	"app_shell",
	"checkbox_group",
	"code_block",
	"command_menu",
	"confirm_dialog",
	"data_table",
	"date_picker",
	"date_range",
	"dialog",
	"field",
	"file_drop",
	"log_view",
	"menu",
	"one_time_code",
	"permission_grid",
	"popover",
	"save_bar",
	"schedule_field",
	"sidebar",
	"tabs",
	"toast",
	"tooltip",
];

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
	for entry in fs::read_dir(dir).expect("read src") {
		let path = entry.expect("read src entry").path();
		if path.is_dir() {
			rust_files(&path, out);
		} else if path.extension().is_some_and(|e| e == "rs") {
			out.push(path);
		}
	}
}

fn main() {
	// A directory makes Cargo rerun this script when any file below it changes.
	println!("cargo::rerun-if-changed={UI_DIR}");

	let mut files = Vec::new();
	rust_files(Path::new(UI_DIR), &mut files);
	files.sort();
	let sources: Vec<String> = files
		.iter()
		.map(|f| fs::read_to_string(f).expect("read template source"))
		.collect();

	let theme = fs::read_to_string(Path::new(UI_DIR).join("theme.css")).expect("read theme.css");
	let components =
		fs::read_to_string(Path::new(UI_DIR).join("components.css")).expect("read components.css");
	assert_balanced("theme.css", &theme);
	assert_balanced("components.css", &components);
	let scripts: Vec<chadcn::Part> = chadcn_components::PARTS
		.iter()
		.map(|part| chadcn::Part {
			js: if SCRIPTS.contains(&part.name) {
				part.js
			} else {
				""
			},
			..*part
		})
		.collect();
	let chadcn = chadcn::Bundle::new(chadcn_components::WARM, &scripts, &[]);

	let mut hand_written = squeeze(&components);
	let mut own_classes = css_classes(&chadcn.css);
	own_classes.extend(css_classes(&components));
	// The directory is below `src`, so the rerun rule above covers it.
	let areas = stylesheets(&Path::new(UI_DIR).join("css"));
	for (name, css) in &areas {
		assert_balanced(name, css);
		own_classes.extend(css_classes(css));
		hand_written.push('\n');
		hand_written.push_str(&squeeze(css));
	}
	let tokens = color_tokens(&theme);
	let full = encre_config(&tokens, encre_css::Preflight::default());
	let check = encre_config(&tokens, encre_css::Preflight::None);

	let mut unknown: Vec<&str> = files
		.iter()
		.zip(&sources)
		.flat_map(|(path, src)| class_lists(path, src))
		.flat_map(str::split_whitespace)
		.filter(|class| !own_classes.contains(*class))
		.filter(|class| encre_css::generate([*class], &check).trim().is_empty())
		.collect();
	unknown.sort_unstable();
	unknown.dedup();
	assert!(
		unknown.is_empty(),
		"neither encre-css nor a hand-written stylesheet generates CSS for these classes in src: {unknown:?}"
	);

	let utilities = without_moz_focusring(&encre_css::generate(
		sources.iter().map(String::as_str),
		&full,
	));
	let out = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
	fs::write(
		out.join("app.css"),
		format!(
			"{}\n{}\n{hand_written}\n{utilities}",
			squeeze(&chadcn.css),
			squeeze(&theme)
		),
	)
	.expect("write app.css");
	fs::write(out.join("chadcn.js"), &chadcn.js).expect("write chadcn.js");
}

/// Every `*.css` directly in `dir` with its contents, in file name order, so the cascade does
/// not depend on the order the file system lists them in.
fn stylesheets(dir: &Path) -> Vec<(String, String)> {
	let mut paths: Vec<PathBuf> = fs::read_dir(dir)
		.expect("read src/css")
		.map(|entry| entry.expect("read src/css entry").path())
		.filter(|path| path.extension().is_some_and(|e| e == "css"))
		.collect();
	paths.sort();
	paths
		.iter()
		.map(|path| {
			let css = fs::read_to_string(path).expect("read area stylesheet");
			(path.display().to_string(), css)
		})
		.collect()
}

/// Removes the preflight rule `:-moz-focusring { outline: auto }`. Only Firefox knows that
/// pseudo-class, and the utilities come after `theme.css` and `components.css`, so at equal
/// specificity the rule beat every focus style of ours there: the command palette input got
/// a thick native ring inside the palette's own, and `outline: none` was ignored. Without it
/// the cascade is the same in every engine (`:focus-visible` in `theme.css`).
fn without_moz_focusring(css: &str) -> String {
	let mut out = String::with_capacity(css.len());
	let mut rest = css;
	while let Some(at) = rest.find(":-moz-focusring") {
		let Some(end) = rest[at..].find('}') else {
			break;
		};
		out.push_str(&rest[..at]);
		rest = &rest[at + end + 1..];
	}
	out.push_str(rest);
	out
}

/// Fails the build when a hand-written stylesheet has an unclosed `{`. A missing `}` at the
/// end of one block (a merge of two cards that both end `components.css` does it) turns the
/// rest of the bundle, utilities and preflight included, into the body of that rule, and the
/// page loses `box-sizing: border-box` and every utility without any other error.
fn assert_balanced(name: &str, css: &str) {
	let mut depth = 0_i32;
	let mut in_comment = false;
	let mut in_string: Option<char> = None;
	let mut chars = css.chars().peekable();
	let mut line = 1;
	while let Some(c) = chars.next() {
		if c == '\n' {
			line += 1;
		}
		if in_comment {
			if c == '*' && chars.peek() == Some(&'/') {
				chars.next();
				in_comment = false;
			}
			continue;
		}
		if let Some(quote) = in_string {
			if c == '\\' {
				chars.next();
			} else if c == quote {
				in_string = None;
			}
			continue;
		}
		match c {
			'/' if chars.peek() == Some(&'*') => {
				chars.next();
				in_comment = true;
			}
			'"' | '\'' => in_string = Some(c),
			'{' => depth += 1,
			'}' => {
				depth -= 1;
				assert!(depth >= 0, "{name}:{line}: a `}}` closes nothing");
			}
			_ => {}
		}
	}
	assert!(
		depth == 0,
		"{name}: {depth} unclosed `{{` at the end of the file"
	);
}

/// Drops comments and the whitespace that carries no meaning (around `{`, `}`, `;`, `,` and
/// after `:`), so the hand-written parts weigh what they say. Strings are copied as they are.
fn squeeze(css: &str) -> String {
	let mut out = String::with_capacity(css.len() / 2);
	let mut chars = css.chars().peekable();
	let mut pending_space = false;
	while let Some(c) = chars.next() {
		if c == '/' && chars.peek() == Some(&'*') {
			chars.next();
			let mut prev = ' ';
			for d in chars.by_ref() {
				if prev == '*' && d == '/' {
					break;
				}
				prev = d;
			}
			pending_space = true;
			continue;
		}
		if c.is_whitespace() {
			pending_space = true;
			continue;
		}
		if pending_space {
			let tight_before = out.chars().last().is_none_or(|l| "{};,:".contains(l));
			if !tight_before && !"{};,".contains(c) {
				out.push(' ');
			}
			pending_space = false;
		}
		out.push(c);
		if c == '"' || c == '\'' {
			while let Some(d) = chars.next() {
				out.push(d);
				if d == '\\' {
					out.extend(chars.next());
				} else if d == c {
					break;
				}
			}
		}
	}
	out
}

/// Every `--name:` declared in the first `:root` block of `theme.css`, so a
/// token added there becomes `bg-name`, `text-name`, ... with no other edit.
fn color_tokens(theme: &str) -> Vec<&str> {
	let block = theme
		.split_once(":root {")
		.and_then(|(_, rest)| rest.split_once('}'))
		.expect("theme.css has a :root block")
		.0;
	block
		.lines()
		.filter_map(|line| line.trim().strip_prefix("--")?.split_once(':'))
		.map(|(name, _)| name)
		.collect()
}

/// Class names that `css` defines as selectors (`.ui-dialog`). A dot after a digit
/// is a decimal point, not a class.
fn css_classes(css: &str) -> BTreeSet<&str> {
	let bytes = css.as_bytes();
	let mut classes = BTreeSet::new();
	for (i, _) in css.match_indices('.') {
		if i > 0 && bytes[i - 1].is_ascii_digit() {
			continue;
		}
		let rest = &css[i + 1..];
		let end = rest
			.find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
			.unwrap_or(rest.len());
		if end > 0 {
			classes.insert(&rest[..end]);
		}
	}
	classes
}

fn encre_config(tokens: &[&str], preflight: encre_css::Preflight) -> encre_css::Config {
	let mut config = encre_css::Config::default();
	config.preflight = preflight;
	for token in tokens {
		config
			.theme
			.colors
			.add(token.to_string(), format!("var(--{token})"));
	}
	config
}

/// Class lists that must all produce CSS:
///
/// - `class="..."` attributes in every template;
/// - in `components.rs` and `components/*.rs`, every string literal of a
///   `const NAME: &str = ...;` item (including `concat!` parts). Constants in those
///   files are class lists by convention, so anything else (paths, ids) lives
///   outside them.
fn class_lists<'a>(path: &Path, src: &'a str) -> Vec<&'a str> {
	let mut lists: Vec<&str> = src
		.split("class=\"")
		.skip(1)
		.filter_map(|rest| rest.split('"').next())
		.collect();
	let in_components = path.file_name().is_some_and(|f| f == "components.rs")
		|| path
			.parent()
			.and_then(Path::file_name)
			.is_some_and(|d| d == "components");
	if in_components {
		for (i, _) in src.match_indices("const ") {
			let item = &src[i..];
			let Some(end) = item.find(';') else { continue };
			let item = &item[..end];
			// `const X: &str = ...` only; skip `const fn`, arrays and the like.
			if !item
				.split('=')
				.next()
				.is_some_and(|head| head.contains(": &str"))
			{
				continue;
			}
			let Some((_, value)) = item.split_once('=') else {
				continue;
			};
			lists.extend(value.split('"').skip(1).step_by(2));
		}
	}
	lists
}
