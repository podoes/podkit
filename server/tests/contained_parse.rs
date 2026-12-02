//! Compose files from users are read by a child process with its own limits: a file that
//! needs more than they allow ends the child and is refused, and the server goes on.
//!
//! These start the real `server` binary as the reader.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::time::Duration;

use podkit_core::stacks::compose::contain::{Limits, parse_with};
use podkit_core::stacks::compose::{Inputs, parse};

fn worker() -> &'static Path {
	Path::new(env!("CARGO_BIN_EXE_server"))
}

const SMALL: &str = r#"
services:
  web:
    image: nginx:1.27
    command: ["nginx", "-g", "daemon off;"]
    environment:
      - MODE=${MODE:-prod}
      - TOKEN
    ports: ["8080:80"]
    volumes: ["data:/var/lib/data", "./conf:/etc/conf:ro"]
    depends_on:
      db: {condition: service_healthy}
    healthcheck:
      test: ["CMD", "true"]
      interval: 5s
  db:
    image: postgres:16
    mem_limit: 512m
volumes:
  data: {}
"#;

fn inputs<'a>(
	env: &'a BTreeMap<String, String>,
	files: &'a BTreeMap<String, String>,
) -> Inputs<'a> {
	Inputs { env, files }
}

#[test]
fn a_file_reads_the_same_in_the_child_as_in_process() {
	let env = BTreeMap::from([("TOKEN".to_string(), "t0k".to_string())]);
	let files = BTreeMap::from([("conf/app.conf".to_string(), "x=1\n".to_string())]);
	let here = parse(SMALL, &inputs(&env, &files));
	assert!(here.is_ok(), "{here:#?}");
	let there = parse_with(worker(), &Limits::default(), SMALL, &inputs(&env, &files));
	assert_eq!(there, here);

	let bad = "services:\n  x:\n    image: a\n    bogus: 1\n";
	let (env, files) = (BTreeMap::new(), BTreeMap::new());
	let here = parse(bad, &inputs(&env, &files));
	assert!(here.is_err());
	assert_eq!(
		parse_with(worker(), &Limits::default(), bad, &inputs(&env, &files)),
		here
	);
}

/// 3,800 dependency names in 64 services: refused, and about 64 MB while it is read.
fn heavy() -> String {
	let names = (0..3800)
		.map(|n| format!("d{n}"))
		.collect::<Vec<_>>()
		.join(",");
	let mut yaml = format!("x-d: &d [{names}]\nservices:\n");
	for n in 0..64 {
		write!(yaml, "  s{n}:\n    image: a\n    depends_on: *d\n").unwrap();
	}
	yaml
}

#[test]
fn a_file_that_needs_more_memory_than_allowed_is_refused_and_the_next_is_read() {
	let (env, files) = (BTreeMap::new(), BTreeMap::new());
	let limits = Limits {
		data_bytes: 32 << 20,
		children: 1,
		..Limits::default()
	};
	let issues = parse_with(worker(), &limits, &heavy(), &inputs(&env, &files))
		.expect_err("64 MB does not fit in 32");
	assert_eq!(issues.len(), 1, "{issues:#?}");
	assert!(issues[0].message.contains("32 MiB"), "{issues:#?}");

	// The one turn was given back, and a file that fits is read in the same limits.
	let read = parse_with(worker(), &limits, SMALL, &inputs(&env, &files));
	assert!(read.is_ok(), "{read:#?}");
}

#[test]
fn a_file_that_takes_too_long_is_stopped() {
	let (env, files) = (BTreeMap::new(), BTreeMap::new());
	let limits = Limits {
		wall: Duration::ZERO,
		children: 8,
		..Limits::default()
	};
	let issues =
		parse_with(worker(), &limits, SMALL, &inputs(&env, &files)).expect_err("no time at all");
	assert!(issues[0].message.contains("took longer"), "{issues:#?}");
}

#[test]
fn files_beyond_the_number_of_children_wait_their_turn() {
	let limits = Limits {
		children: 1,
		wall: Duration::from_secs(60),
		..Limits::default()
	};
	let threads: Vec<_> = (0..6)
		.map(|_| {
			std::thread::spawn(move || {
				let (env, files) = (BTreeMap::new(), BTreeMap::new());
				parse_with(worker(), &limits, SMALL, &inputs(&env, &files)).is_ok()
			})
		})
		.collect();
	for t in threads {
		assert!(t.join().unwrap(), "a file was refused while it waited");
	}
}
