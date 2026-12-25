//! The command lines a scenario runs on a node. The node's shell reads them, so every word of
//! an argument list is quoted here and nowhere else.

/// Puts a command in the `podkit` user's shoes, with its runtime directory.
pub const AS_PODKIT: &str =
	"cd /tmp && runuser -u podkit -- env XDG_RUNTIME_DIR=/run/user/$(id -u podkit)";
/// Runs a command inside the `podkit` user's systemd session, which `podman exec` must be part
/// of to join a container's cgroup. Without `--expand-environment=no` systemd would replace
/// `$x` and `$$` in the arguments itself. The command is named by its full path.
pub const IN_PODKIT_SESSION: &str =
	"cd /tmp && systemd-run --user --machine=podkit@ --quiet --pipe --wait --expand-environment=no";

/// `argv` behind `prefix` (empty for root), each argument reaching the program as it is.
pub fn line(prefix: &str, argv: &[&str]) -> String {
	let mut line = prefix.to_owned();
	for arg in argv {
		if !line.is_empty() {
			line.push(' ');
		}
		line.push('\'');
		line.push_str(&arg.replace('\'', r"'\''"));
		line.push('\'');
	}
	line
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn arguments_reach_the_program_as_they_are() {
		let args = [
			"$$ SELECT 1 $$",
			"${HOME} $(id)",
			r#"it's "quoted" \n"#,
			"a; b | c",
			"",
		];
		let mut words = vec!["printf", r"%s\n"];
		words.extend(args);
		let out = std::process::Command::new("sh")
			.args(["-c", &line("", &words)])
			.output()
			.unwrap();
		assert_eq!(
			String::from_utf8(out.stdout).unwrap(),
			args.map(|a| format!("{a}\n")).concat()
		);
	}
}
