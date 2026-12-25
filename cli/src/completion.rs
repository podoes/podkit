//! `podkit completion`: scripts that complete the commands and their options. The parser is
//! our own, so this table stands for it; a test keeps the two together.

use std::fmt::Write as _;

/// The shells there is a script for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shell {
	/// Bash.
	Bash,
	/// Zsh.
	Zsh,
	/// Fish.
	Fish,
}

/// Each command with the words that may follow it.
pub const COMMANDS: &[(&str, &str)] = &[
	("login", "--url --token --team --project"),
	("logout", ""),
	("whoami", "--json"),
	("apps", "--team --project --json"),
	("status", "--team --project --json"),
	(
		"up",
		"--project --team --dir --server --port --build --include-env --include-git --wait --settle --timeout --json",
	),
	(
		"deploy",
		"--wait --settle --timeout --team --project --json",
	),
	("deployments", "--limit --team --project --json"),
	(
		"rollback",
		"--to --wait --settle --timeout --team --project --json",
	),
	("logs", "--follow --tail --team --project"),
	("exec", "--team --project"),
	("shell", "--team --project"),
	("connect", "--team --project"),
	(
		"sandbox",
		"create ls exec cp kill --template --image --name --server --network --runtime --cpu --memory --lifetime --idle --env --cwd --timeout --team --json",
	),
	("run", "--team --project"),
	(
		"env",
		"pull push set unset ls --force --yes --prune --allow-empty --dry-run --json --team --project",
	),
	(
		"templates",
		"deploy import --server --name --set --yes --team --project --json",
	),
	("import", "coolify dokploy caprover"),
	("export", "--output --team --project"),
	("plan", "--secrets --prune --team --project"),
	("apply", "--secrets --prune --deploy --team --project"),
	(
		"project",
		"export import --output --stop --recipient --identity --map-server --apply --deploy --team",
	),
	("mcp", ""),
	("completion", "bash zsh fish"),
	("help", ""),
];

/// The script for `shell`.
#[must_use]
pub fn script(shell: Shell) -> String {
	let names: Vec<&str> = COMMANDS.iter().map(|(name, _)| *name).collect();
	let names = names.join(" ");
	let mut arms = String::new();
	for (name, words) in COMMANDS.iter().filter(|(_, words)| !words.is_empty()) {
		let _ = writeln!(arms, "		{name}) words=\"{words}\" ;;");
	}
	match shell {
		Shell::Bash => format!(
			"_podkit() {{
	local cur=${{COMP_WORDS[COMP_CWORD]}} words=
	if [ \"$COMP_CWORD\" -eq 1 ]; then
		COMPREPLY=($(compgen -W \"{names}\" -- \"$cur\"))
		return
	fi
	case ${{COMP_WORDS[1]}} in
{arms}	esac
	COMPREPLY=($(compgen -W \"$words\" -- \"$cur\"))
}}
complete -o default -F _podkit podkit
"
		),
		Shell::Zsh => format!(
			"#compdef podkit
_podkit() {{
	local words_=
	if (( CURRENT == 2 )); then
		compadd -- {names}
		return
	fi
	case $words[2] in
{}	esac
	compadd -- ${{=words_}} || _files
}}
compdef _podkit podkit
",
			arms.replace(") words=", ") words_=")
		),
		Shell::Fish => {
			let mut out =
				format!("complete -c podkit -n __fish_use_subcommand -f -a \"{names}\"\n");
			for (name, words) in COMMANDS {
				for word in words.split_whitespace() {
					let what = match word.strip_prefix("--") {
						Some(long) => format!("-l {long}"),
						None => format!("-a {word}"),
					};
					let _ = writeln!(
						out,
						"complete -c podkit -n \"__fish_seen_subcommand_from {name}\" {what}"
					);
				}
			}
			out
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::args::{self, Command};

	#[test]
	fn every_command_of_the_overview_is_completed_and_has_help() {
		let listed: Vec<&str> = args::USAGE
			.lines()
			.skip_while(|l| !l.starts_with("  login"))
			.take_while(|l| !l.is_empty())
			.filter_map(|l| l.split_whitespace().next())
			.collect();
		assert!(listed.len() > 10, "{listed:?}");
		for command in listed {
			assert!(
				COMMANDS.iter().any(|(name, _)| *name == command),
				"{command} is not completed"
			);
			assert!(
				args::help(command).is_some() || ["mcp", "import"].contains(&command),
				"{command} has no help"
			);
		}
	}

	#[test]
	fn each_shell_gets_its_own_script() {
		assert!(script(Shell::Bash).contains("complete -o default -F _podkit podkit"));
		assert!(script(Shell::Zsh).starts_with("#compdef podkit"));
		assert!(script(Shell::Fish).contains("__fish_seen_subcommand_from env\" -a set"));
		assert_eq!(
			args::parse(vec!["completion".into(), "fish".into()]),
			Ok(Command::Completion(Shell::Fish))
		);
	}
}
