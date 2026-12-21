//! `--version` and `-V` print the build's version and exit before any configuration is read.

use std::process::Command;

fn run(flag: &str) -> (bool, String) {
	// An empty environment and a directory without a `.env`: a start-up would fail or hang, not print.
	let out = Command::new(env!("CARGO_BIN_EXE_podkit-firewall"))
		.arg(flag)
		.env_clear()
		.current_dir(std::env::temp_dir())
		.output()
		.expect("spawn the binary");
	(
		out.status.success(),
		String::from_utf8(out.stdout).expect("utf-8 output"),
	)
}

#[test]
fn version_flags_print_the_package_version() {
	let want = format!("podkit-firewall {}\n", env!("CARGO_PKG_VERSION"));
	assert_eq!(run("--version"), (true, want.clone()));
	assert_eq!(run("-V"), (true, want));
}
