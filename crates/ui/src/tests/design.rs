//! The pages draw chadcn's components rather than markup of their own.

use std::path::Path;

/// The page folders and files that build their controls and cards with chadcn. One added
/// here stays that way; the list grows until it names all of `pages`.
const CONVERTED: &[&str] = &[
	"account_security.rs",
	"accounts",
	"apps",
	"backups",
	"buckets",
	"canvas",
	"cloudflare",
	"cron",
	"databases",
	"dns_providers",
	"domains",
	"external",
	"firewall",
	"git_providers",
	"iac",
	"importers",
	"in_env.rs",
	"infrastructure",
	"keys",
	"logs",
	"mcp",
	"mod.rs",
	"models",
	"networks",
	"new_volume.rs",
	"notifications",
	"presets",
	"profile",
	"projects",
	"quadlet.rs",
	"registries",
	"sandboxes",
	"search",
	"security",
	"server_pick.rs",
	"servers",
	"settings",
	"shared_env.rs",
	"sign_in.rs",
	"stacks",
	"templates",
	"terminal.rs",
	"uptime",
	"volume_backups.rs",
];

/// What a converted folder has no use for: class constants, the helpers that only dress an
/// element up, and component classes written by hand.
const BY_HAND: &[&str] = &[
	"button_class",
	"BUTTON",
	"BUTTON_OUTLINE",
	"BUTTON_DANGER",
	"INPUT",
	"LABEL",
	"SELECT",
	"TEXTAREA",
	"CHECKBOX",
	"SWITCH",
	"MENU_ITEM",
	"card_header",
	"card_heading",
	"card_section",
	"card_content",
	"card_footer",
	"card_fields",
	"dialog_cancel",
	"dialog_open_button",
	"ui-card",
	"cn-button",
	"cn-input",
	"cn-label",
	"cn-card",
];

fn sources(path: &Path, out: &mut Vec<(String, String)>) {
	if path.is_dir() {
		for entry in std::fs::read_dir(path).unwrap() {
			sources(&entry.unwrap().path(), out);
		}
	} else if path.extension().is_some_and(|e| e == "rs") && !path.ends_with("tests.rs") {
		let text = std::fs::read_to_string(path).unwrap();
		// A file's own tests read the page they made.
		let code = text.split("#[cfg(test)]").next().unwrap_or(&text);
		out.push((path.display().to_string(), code.to_owned()));
	}
}

/// The words of a source line, with `-` part of a word so class names stay whole.
fn words(line: &str) -> impl Iterator<Item = &str> {
	line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
}

/// Whether podkit's `card` helper is imported; a page's own function may have the name.
fn imports_card(source: &str) -> bool {
	source
		.split("use crate::components::")
		.skip(1)
		.filter_map(|rest| rest.split(';').next())
		.any(|list| words(list).any(|word| word == "card"))
}

fn by_hand(source: &str) -> Vec<&'static str> {
	BY_HAND
		.iter()
		.copied()
		.filter(|wanted| {
			source
				.lines()
				.filter(|line| !line.trim_start().starts_with("//"))
				.any(|line| words(line).any(|word| word == *wanted))
				|| (*wanted == "card" && imports_card(source))
		})
		.collect()
}

#[test]
fn converted_pages_write_no_component_by_hand() {
	let pages = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/pages");
	for folder in CONVERTED {
		let mut files = Vec::new();
		sources(&pages.join(folder), &mut files);
		assert!(!files.is_empty(), "no sources in {folder}");
		for (path, source) in files {
			let found = by_hand(&source);
			assert!(
				found.is_empty(),
				"{path} uses {found:?}: build it with chadcn_components"
			);
		}
	}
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
		by_hand(r#"button class=(button_class(Variant::Ghost, Size::Sm)) { "x" }"#),
		["button_class"]
	);
	assert_eq!(by_hand(r#"class list: "ui-card p-2""#), ["ui-card"]);
	assert_eq!(by_hand("// card(..) in a comment"), [""; 0]);
	assert_eq!(by_hand("Card::new().title(card_title)"), [""; 0]);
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
