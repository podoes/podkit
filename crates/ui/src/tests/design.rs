//! The pages draw chadcn's components rather than markup of their own.

use std::path::Path;

/// What a page has no use for: chadcn's classes written by hand.
const BY_HAND: &[&str] = &[
	"ui-card",
	"cn-badge",
	"cn-button",
	"cn-card",
	"cn-checkbox",
	"cn-input",
	"cn-label",
	"cn-menu-danger",
	"cn-menu-item",
	"cn-switch",
	"cn-textarea",
];

fn sources(path: &Path, out: &mut Vec<(String, String)>) {
	if path.is_dir() {
		for entry in std::fs::read_dir(path).unwrap() {
			sources(&entry.unwrap().path(), out);
		}
	} else if path.extension().is_some_and(|e| e == "rs") && !path.ends_with("tests.rs") {
		let text = std::fs::read_to_string(path).unwrap();
		out.push((path.display().to_string(), without_tests(&text).to_owned()));
	}
}

/// A file's source up to its own test module, whose assertions read the page they made. A
/// `#[cfg(test)]` on anything else (an import, `mod tests;`) cuts nothing off.
fn without_tests(source: &str) -> &str {
	let end = source
		.match_indices("#[cfg(test)]\nmod ")
		.find(|(at, found)| {
			let line = source[at + found.len()..].lines().next();
			line.is_some_and(|line| line.ends_with('{'))
		})
		.map_or(source.len(), |(at, _)| at);
	&source[..end]
}

/// The words of a source line, with `-` part of a word so class names stay whole.
fn words(line: &str) -> impl Iterator<Item = &str> {
	line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
}

fn by_hand(source: &str) -> Vec<&'static str> {
	BY_HAND
		.iter()
		.copied()
		.filter(|wanted| {
			source
				.lines()
				.filter(|line| !line.trim_start().starts_with("//"))
				// `[&_.cn-label]:sr-only` styles a component's part; it draws none.
				.any(|line| {
					line.split_whitespace()
						.filter(|part| !part.contains("[&"))
						.any(|part| words(part).any(|word| word == *wanted))
				})
		})
		.collect()
}

#[test]
fn pages_write_no_component_by_hand() {
	let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
	let mut files = Vec::new();
	sources(&src.join("pages"), &mut files);
	sources(&src.join("lib.rs"), &mut files);
	let bad: Vec<String> = files
		.iter()
		.filter_map(|(path, source)| {
			let found = by_hand(source);
			(!found.is_empty()).then(|| format!("{path}: {found:?}"))
		})
		.collect();
	assert!(
		bad.is_empty(),
		"build these with chadcn_components: {bad:#?}"
	);
}

/// The lines of the forms sent by a script that do not say `method` before `data-on:submit`.
fn forms_without_method(source: &str) -> Vec<usize> {
	source
		.match_indices("\"data-on:submit\"=")
		.filter(|(at, _)| {
			let before = &source[..*at];
			let form = before.rfind("form ").unwrap_or(0);
			!before[form..].contains("method=")
		})
		.map(|(at, _)| source[..at].matches('\n').count() + 1)
		.collect()
}

/// A form sent before the scripts run is sent by the browser: without a method that is a GET,
/// and what was typed, passwords included, ends up in the address bar and in logs.
#[test]
fn every_form_says_how_the_browser_sends_it() {
	let mut files = Vec::new();
	sources(
		Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/src/pages")),
		&mut files,
	);
	sources(
		Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/src/components")),
		&mut files,
	);
	sources(
		Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/src/lib.rs")),
		&mut files,
	);
	let bad: Vec<String> = files
		.iter()
		.flat_map(|(path, source)| {
			forms_without_method(source)
				.into_iter()
				.map(move |line| format!("{path}:{line}"))
		})
		.collect();
	assert!(
		bad.is_empty(),
		"write method=\"post\" (or \"get\" for a search) before data-on:submit: {bad:#?}"
	);
}

#[test]
fn a_form_without_a_method_is_found() {
	assert_eq!(
		forms_without_method("form \"data-on:submit\"=(save) {"),
		[1]
	);
	assert_eq!(
		forms_without_method(
			"form method=\"post\" \"data-on:submit\"=(a) {}\nform id=\"x\" \"data-on:submit\"=(b) {"
		),
		[2]
	);
}

#[test]
fn a_hand_written_component_is_found() {
	assert_eq!(
		by_hand(r#"a class="cn-button cn-button-secondary" href="/" { "x" }"#),
		["cn-button"]
	);
	assert_eq!(by_hand(r#"class list: "ui-card p-2""#), ["ui-card"]);
	assert_eq!(by_hand("// cn-card in a comment"), [""; 0]);
	assert_eq!(by_hand(r#"class="ui-card-action""#), [""; 0]);
	assert_eq!(by_hand(r#"div class="p-1 [&_.cn-label]:sr-only""#), [""; 0]);
	assert_eq!(
		without_tests("#[cfg(test)]\nmod tests;\nfn a() {}\n#[cfg(test)]\nmod tests {\n}"),
		"#[cfg(test)]\nmod tests;\nfn a() {}\n"
	);
}

/// `build.rs` serves the scripts of the components it lists; one that is used and not listed
/// would render and then do nothing.
#[test]
fn every_component_in_use_has_its_script_served() {
	let build = include_str!("../../build.rs");
	let (_, list) = build.split_once("const SCRIPTS: &[&str] = &[").unwrap();
	let (list, _) = list.split_once("];").unwrap();
	let mut files = Vec::new();
	sources(
		&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
		&mut files,
	);
	for part in chadcn_components::PARTS {
		let used = format!("chadcn_components::{}::", part.name);
		if !part.js.is_empty() && files.iter().any(|(_, source)| source.contains(&used)) {
			assert!(
				list.contains(&format!("\"{}\"", part.name)),
				"build.rs does not serve the script of `{}`",
				part.name
			);
		}
	}
}
