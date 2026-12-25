//! The command line's grammar: which command, with what. Parsing only; nothing here
//! touches the network or the disk.

use crate::completion::Shell;
use crate::sandbox::{self, SandboxCommand};

/// Which team and project a command works in, from `--team` and `--project`. Unset ones
/// come from the environment or the config file, or are worked out.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Place {
	/// `--team`: a slug or an id.
	pub team: Option<String>,
	/// `--project`: a slug or an id.
	pub project: Option<String>,
}

/// How long `--wait` follows a deploy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Wait {
	/// Follow the build log until the deploy ends.
	pub on: bool,
	/// Once running, keep watching this many seconds for the health gate to roll it back.
	pub settle: u64,
	/// Give up after this many seconds.
	pub timeout: u64,
}

/// Default `--timeout` of `--wait`: 30 minutes.
pub const DEFAULT_TIMEOUT: u64 = 30 * 60;

/// A parsed command line. Each variant is the command of its name, its fields the options
/// of the same name; [`help`] says what they do.
#[allow(
	missing_docs,
	reason = "the variants and fields are the documented options"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
	/// The help of one command, or the overview.
	Help(Option<String>),
	Version,
	Mcp,
	/// Send a directory and deploy it.
	Up {
		up: crate::up::Up,
		place: Place,
		wait: Wait,
		json: bool,
	},
	/// Handed to `import::parse` as it is.
	Import(Vec<String>),
	/// `export`, `plan`, `apply` or `project`, with what follows: handed to
	/// `files::run` as it is.
	Files(Vec<String>),
	Login {
		url: Option<String>,
		/// From `--token`; otherwise read from stdin.
		token: Option<String>,
		place: Place,
	},
	Logout,
	Whoami {
		json: bool,
	},
	Apps {
		place: Place,
		json: bool,
	},
	Deployments {
		app: String,
		place: Place,
		limit: u32,
		json: bool,
	},
	Deploy {
		app: String,
		place: Place,
		wait: Wait,
		json: bool,
	},
	Rollback {
		app: String,
		place: Place,
		/// The deployment to go back to; the previous good one when unset.
		to: Option<i64>,
		wait: Wait,
		json: bool,
	},
	Logs {
		app: String,
		place: Place,
		follow: bool,
		tail: u32,
	},
	EnvPull {
		app: String,
		place: Place,
		/// `-` is stdout.
		file: String,
		force: bool,
	},
	EnvPush {
		app: String,
		place: Place,
		file: String,
		yes: bool,
		prune: bool,
		allow_empty: bool,
		dry_run: bool,
	},
	Run {
		app: String,
		place: Place,
		/// The command and its arguments, as given after `--`.
		argv: Vec<String>,
	},
	/// `exec` and `shell`.
	Exec {
		/// An application or a database, or `<stack>/<service>`.
		target: String,
		place: Place,
		/// Empty for the container's shell.
		argv: Vec<String>,
	},
	Connect {
		database: String,
		place: Place,
	},
	Status {
		place: Place,
		json: bool,
	},
	EnvLs {
		app: String,
		place: Place,
		json: bool,
	},
	EnvSet {
		app: String,
		place: Place,
		key: String,
		/// Read from stdin when unset.
		value: Option<String>,
	},
	EnvUnset {
		app: String,
		place: Place,
		key: String,
	},
	Completion(Shell),
	Sandbox(Place, SandboxCommand),
	Templates {
		/// Words to search the catalog for.
		query: Option<String>,
		json: bool,
	},
	TemplateDeploy {
		/// Deploy the files of this folder, not a template of the catalog.
		import: bool,
		/// Do not ask before deploying an import.
		yes: bool,
		template: String,
		place: Place,
		/// `--server`: a name or an id; the team's only server when unset.
		server: Option<String>,
		name: Option<String>,
		/// `--set name=value`, the answers to the template's questions.
		set: Vec<(String, String)>,
		json: bool,
	},
}

/// The overview printed by `podkit --help`.
pub const USAGE: &str = "podkit: the command line

Usage: podkit <command> [options]

  login                  save podkit's address and an API token
  logout                 forget them
  whoami                 who the token acts as, and what it may do
  apps                   list applications
  up [app]               send this directory, build it and deploy it
  deploy <app>           deploy an application (--wait follows the build)
  deployments <app>      list an application's deployments
  rollback <app>         put the previous good deployment back
  logs <app>             print an application's logs (-f follows them)
  status                 applications, their deployments and health, and databases
  run <app> -- <cmd>     run a command here with the application's variables
  exec <target> -- <cmd> run a command in a running container
  shell <target>         open a shell in a running container
  connect <database>     open the database's own client, already signed in
  sandbox <command>      short-lived containers: create, ls, exec, cp, kill
  env ls <app>           list the names of the application's variables
  env set <app> KEY=v    set one variable
  env unset <app> KEY    delete one variable
  env pull <app> [file]  write the application's variables to a .env file
  env push <app> <file>  set the application's variables from a .env file
  templates [words]      list the template catalog, or search it
  templates deploy <id>  deploy a template into a project
  templates import <dir> deploy a template from its files, marked unofficial
  import <platform>      bring projects over from Coolify, Dokploy or CapRover
  export                 write a project as podkit.toml
  plan <file>            show what applying a podkit.toml would change
  apply <file>           apply a podkit.toml to a project
  project export|import  move a project and its data as one sealed bundle
  mcp                    serve podkit's MCP tools over stdio
  completion <shell>     print a completion script for bash, zsh or fish

Run podkit <command> --help for its options.

<app> is an application's slug or id; <target> is an application, a database (its name or
id) or <stack>/<service>. Options shared by the commands that take one:
  --team <slug|id>       the team (default: PODKIT_TEAM, the saved one, or your only team)
  --project <slug|id>    the project (default: PODKIT_PROJECT, the saved one, or the one
                         that has an application of that name)

Environment (wins over the config file):
  PODKIT_URL      podkit's address (default http://127.0.0.1:8080)
  PODKIT_TOKEN    an API token (pk_...), made in Settings -> API tokens
  PODKIT_TEAM, PODKIT_PROJECT
  PODKIT_CONFIG   the config file (default ~/.config/podkit/config.json)

Exit status: 0 done, 1 failed, 2 usage or configuration mistake, 3 the deploy failed,
was cancelled or was rolled back. run, exec, shell and connect exit with the command's status.
";

/// The help of one command.
#[must_use]
#[allow(clippy::too_many_lines, reason = "one table of help texts")]
pub fn help(command: &str) -> Option<&'static str> {
	Some(match command {
		"export" | "plan" | "apply" | "project" => crate::files::USAGE,
		"login" => {
			"Usage: podkit login [--url <address>] [--token <pk_...>] [--team <t>] [--project <p>]

Checks the token against podkit, then saves the address, the token and the default team
and project in the config file (mode 0600). Without --token the token is read from
stdin, so it stays out of your shell history:

  printf %s \"$TOKEN\" | podkit login --url https://podkit.example.com

PODKIT_URL and PODKIT_TOKEN, when set, win over the saved values.
"
		}
		"logout" => {
			"Usage: podkit logout\n\nDeletes the config file. The token itself stays valid: revoke it in Settings -> API tokens.\n"
		}
		"whoami" => {
			"Usage: podkit whoami [--json]\n\nShows podkit's address, the account the token acts as, its scopes and limits.\n"
		}
		"apps" => {
			"Usage: podkit apps [--team <t>] [--project <p>] [--json]

Lists the applications of a project, or of every project you can see.
"
		}
		"deployments" => {
			"Usage: podkit deployments <app> [--limit <n>] [--json]\n\nLists the newest deployments (default 10), with the health gate's verdict.\n"
		}
		"up" => {
			"Usage: podkit up [app] [--project <p>] [--dir <path>] [--server <s>] [--port <n>]
                 [--build <strategy>] [--include-env] [--include-git]
                 [--wait] [--settle <time>] [--timeout <time>] [--json]

Packs the directory, sends it and deploys it, with no git repository. The first time it
creates the application (named after the directory unless you give a name); later calls
send the directory again to the same one.

.gitignore files (nested, with !negations) and .dockerignore are honoured. .git and .env
files are not sent unless you ask.
  --dir <path>      the directory (default: the current one)
  --server <s>      for a new application, the server by name or id (default: the only one)
  --port <n>        for a new application, the port it listens on (default 3000)
  --build <b>       for a new application: dockerfile, nixpacks, railpack or static
                    (default: dockerfile when there is a Dockerfile, else nixpacks)
  --include-env     send .env files too
  --include-git     send .git too
  --wait, --settle, --timeout and --json work as for deploy.
"
		}
		"deploy" => {
			"Usage: podkit deploy <app> [--wait] [--settle <time>] [--timeout <time>] [--json]

Queues a deploy of the application's configured source (its branch or image).

  --wait            follow the build log until the deploy ends; exit 3 if it failed,
                    was cancelled or the health gate kept the old container
  --settle <time>   with --wait: once running, keep watching this long and exit 3 if
                    the health gate rolls the release back (e.g. 90s, 5m)
  --timeout <time>  with --wait: give up after this long (default 30m), exit 1
  --json            print the final deployment as JSON (build output goes to stderr)

Times are seconds, or a number with s, m or h.
"
		}
		"rollback" => {
			"Usage: podkit rollback <app> [--to <deployment id>] [--wait] [--settle <time>] [--json]

Redeploys an earlier deployment's image (no rebuild). Without --to it picks the newest
deployment before the running one that built an image and was not found unhealthy.
--wait, --settle and --timeout work as for deploy.
"
		}
		"logs" => {
			"Usage: podkit logs <app> [-f|--follow] [-n|--tail <lines>]

Prints the running container's output: the last lines (default 200, at most 5000), and
with --follow everything after until the container stops or you press Ctrl-C.
"
		}
		"status" => {
			"Usage: podkit status [--team <t>] [--project <p>] [--json]

The applications of a project, or of every project you can see, with their newest
deployment, its health gate's verdict and their server; then the databases.
"
		}
		"run" => {
			"Usage: podkit run <app> -- <command> [args]...

Runs the command on this machine with the application's variables, its own and the shared
ones it inherits, in its environment, and exits with the command's status. References to
databases and external resources are filled in; a database's host is only reachable from
the server. Variables that read a secret provider are left out, with a warning.

The token needs read:sensitive, and you must be allowed to update variables. Each call is
in the audit log as env.reveal.
"
		}
		"exec" => {
			"Usage: podkit exec <target> [-- <command> [args]...]

Runs the command in the running container, exactly these arguments, with no shell in
between; without one, opens the container's shell. A terminal is used when stdin and
stdout are one; otherwise stdin is passed on and stderr stays apart. Exits with the
command's status. A session with nothing typed or printed for 15 minutes is closed.

<target> is an application or database, by slug, name or id, or <stack>/<service>. When
an application and a database share a name, say app:<name> or db:<name>.

The token needs the exec scope (or root).
"
		}
		"shell" => {
			"Usage: podkit shell <target>

Opens a shell in the running container; see podkit exec --help for <target>. The token
needs the exec scope (or root).
"
		}
		"connect" => {
			"Usage: podkit connect <database>

Opens psql, mysql, redis-cli or mongosh in the database's container, signed in with the
password the container holds; it is never on a command line. Pipe a script to run it.
The token needs the exec scope (or root).
"
		}
		"sandbox" => sandbox::HELP,
		"completion" => {
			"Usage: podkit completion <bash|zsh|fish>

Prints the completion script:
  podkit completion bash > ~/.local/share/bash-completion/completions/podkit
  podkit completion zsh > \"${fpath[1]}/_podkit\"
  podkit completion fish > ~/.config/fish/completions/podkit.fish
"
		}
		"env" => {
			"Usage: podkit env ls <app> [--json]
       podkit env set <app> <KEY>=<value>
       podkit env set <app> <KEY>[=-]     the value is read from stdin
       podkit env unset <app> <KEY>
       podkit env pull <app> [file] [--force]
       podkit env push <app> <file> [--yes] [--prune] [--allow-empty] [--dry-run]

ls prints names, never values. set and unset change one variable; give a secret on stdin
(KEY or KEY=-) to keep it out of your shell history. Changes take effect on the next deploy.

pull writes the application's variables to file (default .env, - for stdout), mode 0600.
Values are write-only in podkit: no token can read them back, so the file lists the
names with empty values. It refuses to overwrite a file without --force.

push sets the variables in file with one request, after printing what changes (names
only) and asking. Variables not in the file are kept, unless --prune deletes them.
  --yes          do not ask (needed when stdin is not a terminal)
  --prune        delete the application's variables that are not in the file
  --allow-empty  set a variable to an empty value; otherwise an empty line for a
                 variable the application has is skipped, so a pulled file pushed back
                 blanks nothing
  --dry-run      print what would change and stop
"
		}
		"templates" => {
			"Usage: podkit templates [words...] [--json]
       podkit templates deploy <id> [--project <p>] [--server <s>] [--name <n>]
                                    [--set <variable>=<value>]... [--json]
       podkit templates import <folder> [the options of deploy] [--yes]

Without deploy, lists the templates of podkit's catalog, or the ones that match the words.

deploy makes an application or a stack from the template <id> in a project, and prints
its address and any credentials podkit generated, which are shown this once.
  --project <p>  the project (default: the saved one, or the team's only project)
  --server <s>   the server to run it on, by name or id (default: the team's only server)
  --name <n>     what to call it (default: the template's name)
  --set a=b      an answer to one of the template's questions, or the host of a domain;
                 give it once per variable

import deploys the template.toml and docker-compose.yml of a folder, which need not come
from the catalog. It prints what they would run and the whole compose file, and asks. The
result is a stack that podkit marks as unofficial.
  --yes          do not ask (needed when stdin is not a terminal)
"
		}
		_ => return None,
	})
}

/// Options and positional arguments of one command.
#[derive(Debug, Default)]
pub(crate) struct Opts {
	pub(crate) positional: Vec<String>,
	switches: Vec<&'static str>,
	pub(crate) values: Vec<(&'static str, String)>,
}

impl Opts {
	pub(crate) fn has(&self, name: &str) -> bool {
		self.switches.contains(&name)
	}

	pub(crate) fn value(&self, name: &str) -> Option<String> {
		self.values
			.iter()
			.rev()
			.find(|(k, _)| *k == name)
			.map(|(_, v)| v.clone())
	}

	fn place(&self) -> Place {
		Place {
			team: self.value("--team"),
			project: self.value("--project"),
		}
	}
}

fn long(arg: &str) -> &str {
	match arg {
		"-f" => "--follow",
		"-n" => "--tail",
		"-y" => "--yes",
		"-t" => "--team",
		"-p" => "--project",
		other => other,
	}
}

/// Splits `args` into positional ones, the `switches` given and the `valued` options with
/// their values (`--name value` or `--name=value`).
pub(crate) fn split(
	args: Vec<String>,
	switches: &[&'static str],
	valued: &[&'static str],
) -> Result<Opts, String> {
	let mut out = Opts::default();
	let mut it = args.into_iter();
	while let Some(arg) = it.next() {
		if arg == "--" {
			out.positional.extend(it.by_ref());
			break;
		}
		if !arg.starts_with('-') || arg == "-" {
			out.positional.push(arg);
			continue;
		}
		let (name, inline) = match arg.split_once('=') {
			Some((n, v)) if n.starts_with("--") => (n.to_owned(), Some(v.to_owned())),
			_ => (arg.clone(), None),
		};
		let name = long(&name);
		if let Some(s) = switches.iter().find(|s| **s == name) {
			if inline.is_some() {
				return Err(format!("{name} takes no value"));
			}
			out.switches.push(s);
		} else if let Some(v) = valued.iter().find(|v| **v == name) {
			let value = match inline {
				Some(v) => v,
				None => it.next().ok_or(format!("{name} needs a value"))?,
			};
			out.values.push((v, value));
		} else {
			return Err(format!("unknown option {arg}"));
		}
	}
	Ok(out)
}

/// Seconds from `90`, `90s`, `5m` or `1h`.
///
/// # Errors
/// When it is none of those.
pub fn seconds(raw: &str) -> Result<u64, String> {
	let raw = raw.trim();
	let (digits, unit) = match raw.char_indices().find(|(_, c)| !c.is_ascii_digit()) {
		Some((at, _)) => raw.split_at(at),
		None => (raw, ""),
	};
	let n: u64 = digits
		.parse()
		.map_err(|_| format!("{raw:?} is not a time; use seconds, or e.g. 90s, 5m, 1h"))?;
	let factor = match unit {
		"" | "s" => 1,
		"m" => 60,
		"h" => 3600,
		_ => {
			return Err(format!(
				"{raw:?} is not a time; use seconds, or e.g. 90s, 5m, 1h"
			));
		}
	};
	Ok(n.saturating_mul(factor))
}

fn number<T: std::str::FromStr>(name: &str, raw: Option<String>, default: T) -> Result<T, String> {
	match raw {
		None => Ok(default),
		Some(r) => r
			.trim()
			.parse()
			.map_err(|_| format!("{name} wants a number, not {r:?}")),
	}
}

const PLACE: [&str; 2] = ["--team", "--project"];

fn with_place(extra: &[&'static str]) -> Vec<&'static str> {
	PLACE.iter().chain(extra).copied().collect()
}

/// `up [app]` and its options.
fn up(rest: Vec<String>, usage: &str) -> Result<Command, String> {
	let o = split(
		rest,
		&["--wait", "--json", "--include-env", "--include-git"],
		&with_place(&[
			"--settle",
			"--timeout",
			"--server",
			"--port",
			"--build",
			"--dir",
		]),
	)?;
	let app = match o.positional.as_slice() {
		[] => None,
		[app] if !app.trim().is_empty() => Some(app.clone()),
		_ => return Err(format!("too many arguments\n\n{usage}")),
	};
	let port = o
		.value("--port")
		.map(|v| {
			v.trim()
				.parse()
				.map_err(|_| format!("--port wants a number, not {v:?}"))
		})
		.transpose()?;
	Ok(Command::Up {
		up: crate::up::Up {
			app,
			dir: o.value("--dir"),
			server: o.value("--server"),
			port,
			build: o.value("--build"),
			include_env: o.has("--include-env"),
			include_git: o.has("--include-git"),
		},
		place: o.place(),
		wait: wait(&o)?,
		json: o.has("--json"),
	})
}

/// The one application a command acts on.
fn app(o: &Opts, usage: &str) -> Result<String, String> {
	match o.positional.as_slice() {
		[app] if !app.trim().is_empty() => Ok(app.clone()),
		[] => Err(format!("name the application\n\n{usage}")),
		_ => Err(format!("too many arguments\n\n{usage}")),
	}
}

fn wait(o: &Opts) -> Result<Wait, String> {
	let wait = Wait {
		on: o.has("--wait"),
		settle: o
			.value("--settle")
			.as_deref()
			.map(seconds)
			.transpose()?
			.unwrap_or(0),
		timeout: o
			.value("--timeout")
			.as_deref()
			.map(seconds)
			.transpose()?
			.unwrap_or(DEFAULT_TIMEOUT),
	};
	if !wait.on && (o.value("--settle").is_some() || o.value("--timeout").is_some()) {
		return Err("--settle and --timeout only mean something with --wait".to_owned());
	}
	if wait.timeout == 0 {
		return Err("--timeout must be more than 0".to_owned());
	}
	Ok(wait)
}

/// The name a command that needs exactly one of something got.
fn one(o: &Opts, what: &str, usage: &str) -> Result<String, String> {
	match o.positional.as_slice() {
		[one] if !one.trim().is_empty() => Ok(one.clone()),
		[] => Err(format!("name the {what}\n\n{usage}")),
		_ => Err(format!("too many arguments\n\n{usage}")),
	}
}

/// `run`, `exec`, `shell`: what follows `--` is the command's, options and all.
fn command_line(command: &str, mut rest: Vec<String>) -> Result<Command, String> {
	let usage = help(command).unwrap_or(USAGE);
	let argv = match rest.iter().position(|a| a == "--") {
		Some(at) => {
			let argv = rest.split_off(at + 1);
			rest.pop();
			if argv.is_empty() {
				return Err(format!("name the command after --\n\n{usage}"));
			}
			argv
		}
		None => Vec::new(),
	};
	if rest.iter().any(|a| a == "--help" || a == "-h") {
		return Ok(Command::Help(Some(command.to_owned())));
	}
	let o = split(rest, &[], &PLACE)?;
	match command {
		"run" => {
			if argv.is_empty() {
				return Err(format!("name the command after --\n\n{usage}"));
			}
			Ok(Command::Run {
				app: app(&o, usage)?,
				place: o.place(),
				argv,
			})
		}
		"shell" if !argv.is_empty() => Err(format!("shell takes no command\n\n{usage}")),
		_ => Ok(Command::Exec {
			target: one(&o, "application, database or service", usage)?,
			place: o.place(),
			argv,
		}),
	}
}

/// Parses everything after `podkit`.
///
/// # Errors
/// A message naming what is wrong; the caller prints it and exits with status 2.
#[allow(clippy::too_many_lines, reason = "one table of commands")]
pub fn parse(args: Vec<String>) -> Result<Command, String> {
	let mut it = args.into_iter();
	let Some(command) = it.next() else {
		return Ok(Command::Help(None));
	};
	let rest: Vec<String> = it.collect();
	if command == "sandbox" {
		return Ok(match sandbox::parse(rest)? {
			Some((place, sandbox)) => Command::Sandbox(place, sandbox),
			None => Command::Help(Some(command)),
		});
	}
	if ["run", "exec", "shell"].contains(&command.as_str()) {
		return command_line(&command, rest);
	}
	if !matches!(
		command.as_str(),
		"import" | "export" | "plan" | "apply" | "project"
	) && rest.iter().any(|a| a == "--help" || a == "-h")
	{
		return Ok(Command::Help(Some(command)));
	}
	let usage = |c: &str| help(c).unwrap_or(USAGE);
	match command.as_str() {
		"--help" | "-h" | "help" => Ok(Command::Help(rest.into_iter().next())),
		"--version" | "-V" | "version" => Ok(Command::Version),
		"mcp" => {
			if rest.is_empty() {
				Ok(Command::Mcp)
			} else {
				Err("podkit mcp takes no arguments".to_owned())
			}
		}
		"import" => Ok(Command::Import(rest)),
		"export" | "plan" | "apply" | "project" => Ok(Command::Files(
			std::iter::once(command).chain(rest).collect(),
		)),
		"login" => {
			let o = split(rest, &[], &with_place(&["--url", "--token"]))?;
			if !o.positional.is_empty() {
				return Err(format!(
					"unexpected {}\n\n{}",
					o.positional[0],
					usage("login")
				));
			}
			Ok(Command::Login {
				url: o.value("--url"),
				token: o.value("--token"),
				place: o.place(),
			})
		}
		"logout" => {
			let o = split(rest, &[], &[])?;
			if o.positional.is_empty() {
				Ok(Command::Logout)
			} else {
				Err("podkit logout takes no arguments".to_owned())
			}
		}
		"whoami" => {
			let o = split(rest, &["--json"], &[])?;
			if !o.positional.is_empty() {
				return Err("podkit whoami takes no arguments".to_owned());
			}
			Ok(Command::Whoami {
				json: o.has("--json"),
			})
		}
		"apps" => {
			let o = split(rest, &["--json"], &PLACE)?;
			if !o.positional.is_empty() {
				return Err(format!(
					"unexpected {}\n\n{}",
					o.positional[0],
					usage("apps")
				));
			}
			Ok(Command::Apps {
				place: o.place(),
				json: o.has("--json"),
			})
		}
		"deployments" => {
			let o = split(rest, &["--json"], &with_place(&["--limit"]))?;
			let limit = number("--limit", o.value("--limit"), 10_u32)?;
			if !(1..=200).contains(&limit) {
				return Err("--limit must be between 1 and 200".to_owned());
			}
			Ok(Command::Deployments {
				app: app(&o, usage("deployments"))?,
				place: o.place(),
				limit,
				json: o.has("--json"),
			})
		}
		"up" => up(rest, usage("up")),
		"deploy" => {
			let o = split(
				rest,
				&["--wait", "--json"],
				&with_place(&["--settle", "--timeout"]),
			)?;
			Ok(Command::Deploy {
				app: app(&o, usage("deploy"))?,
				place: o.place(),
				wait: wait(&o)?,
				json: o.has("--json"),
			})
		}
		"rollback" => {
			let o = split(
				rest,
				&["--wait", "--json"],
				&with_place(&["--to", "--settle", "--timeout"]),
			)?;
			let to = o
				.value("--to")
				.map(|v| {
					v.trim()
						.parse::<i64>()
						.map_err(|_| format!("--to wants a deployment id, not {v:?}"))
				})
				.transpose()?;
			Ok(Command::Rollback {
				app: app(&o, usage("rollback"))?,
				place: o.place(),
				to,
				wait: wait(&o)?,
				json: o.has("--json"),
			})
		}
		"logs" => {
			let o = split(rest, &["--follow"], &with_place(&["--tail"]))?;
			let tail = number("--tail", o.value("--tail"), 200_u32)?;
			if tail > 5000 {
				return Err("--tail is at most 5000".to_owned());
			}
			Ok(Command::Logs {
				app: app(&o, usage("logs"))?,
				place: o.place(),
				follow: o.has("--follow"),
				tail,
			})
		}
		"env" => env(rest),
		"connect" => {
			let o = split(rest, &[], &PLACE)?;
			Ok(Command::Connect {
				database: one(&o, "database", usage("connect"))?,
				place: o.place(),
			})
		}
		"status" => {
			let o = split(rest, &["--json"], &PLACE)?;
			if !o.positional.is_empty() {
				return Err(format!(
					"podkit status takes no arguments\n\n{}",
					usage("status")
				));
			}
			Ok(Command::Status {
				place: o.place(),
				json: o.has("--json"),
			})
		}
		"completion" => {
			let o = split(rest, &[], &[])?;
			let shell = match o.positional.as_slice() {
				[shell] if shell == "bash" => Shell::Bash,
				[shell] if shell == "zsh" => Shell::Zsh,
				[shell] if shell == "fish" => Shell::Fish,
				_ => return Err(format!("say bash, zsh or fish\n\n{}", usage("completion"))),
			};
			Ok(Command::Completion(shell))
		}
		"templates" => templates(rest),
		other => Err(format!("unknown command {other}\n\n{USAGE}")),
	}
}

fn templates(rest: Vec<String>) -> Result<Command, String> {
	let usage = help("templates").unwrap_or(USAGE);
	let import = rest.first().map(String::as_str) == Some("import");
	if !import && rest.first().map(String::as_str) != Some("deploy") {
		let o = split(rest, &["--json"], &[])?;
		return Ok(Command::Templates {
			query: (!o.positional.is_empty()).then(|| o.positional.join(" ")),
			json: o.has("--json"),
		});
	}
	let o = split(
		rest.into_iter().skip(1).collect(),
		&["--json", "--yes"],
		&with_place(&["--server", "--name", "--set"]),
	)?;
	let [template] = o.positional.as_slice() else {
		return Err(format!(
			"name one {}\n\n{usage}",
			if import { "folder" } else { "template" }
		));
	};
	let set = o
		.values
		.iter()
		.filter(|(k, _)| *k == "--set")
		.map(|(_, v)| {
			v.split_once('=')
				.filter(|(name, _)| !name.is_empty())
				.map(|(name, value)| (name.to_owned(), value.to_owned()))
				.ok_or(format!("--set takes <variable>=<value>, not {v}"))
		})
		.collect::<Result<Vec<_>, _>>()?;
	Ok(Command::TemplateDeploy {
		import,
		yes: o.has("--yes"),
		template: template.clone(),
		place: o.place(),
		server: o.value("--server"),
		name: o.value("--name"),
		set,
		json: o.has("--json"),
	})
}

fn env(rest: Vec<String>) -> Result<Command, String> {
	let usage = help("env").unwrap_or(USAGE);
	let mut it = rest.into_iter();
	let action = it.next();
	let rest: Vec<String> = it.collect();
	match action.as_deref() {
		Some("pull") => {
			let o = split(rest, &["--force"], &PLACE)?;
			let (app, file) = match o.positional.as_slice() {
				[app] => (app.clone(), ".env".to_owned()),
				[app, file] => (app.clone(), file.clone()),
				[] => return Err(format!("name the application\n\n{usage}")),
				_ => return Err(format!("too many arguments\n\n{usage}")),
			};
			Ok(Command::EnvPull {
				app,
				place: o.place(),
				file,
				force: o.has("--force"),
			})
		}
		Some("push") => {
			let o = split(
				rest,
				&["--yes", "--prune", "--allow-empty", "--dry-run"],
				&PLACE,
			)?;
			let [app, file] = o.positional.as_slice() else {
				return Err(format!("name the application and the file\n\n{usage}"));
			};
			Ok(Command::EnvPush {
				app: app.clone(),
				place: o.place(),
				file: file.clone(),
				yes: o.has("--yes"),
				prune: o.has("--prune"),
				allow_empty: o.has("--allow-empty"),
				dry_run: o.has("--dry-run"),
			})
		}
		Some("ls") => {
			let o = split(rest, &["--json"], &PLACE)?;
			Ok(Command::EnvLs {
				app: app(&o, usage)?,
				place: o.place(),
				json: o.has("--json"),
			})
		}
		Some("set") => {
			let o = split(rest, &[], &PLACE)?;
			let [app, pair] = o.positional.as_slice() else {
				return Err(format!("name the application and one variable\n\n{usage}"));
			};
			let (key, value) = match pair.split_once('=') {
				Some((key, "-")) => (key, None),
				Some((key, value)) => (key, Some(value.to_owned())),
				None => (pair.as_str(), None),
			};
			Ok(Command::EnvSet {
				app: app.clone(),
				place: o.place(),
				key: key.to_owned(),
				value,
			})
		}
		Some("unset") => {
			let o = split(rest, &[], &PLACE)?;
			let [app, key] = o.positional.as_slice() else {
				return Err(format!("name the application and the variable\n\n{usage}"));
			};
			Ok(Command::EnvUnset {
				app: app.clone(),
				place: o.place(),
				key: key.clone(),
			})
		}
		Some(other) => Err(format!("unknown env command {other}\n\n{usage}")),
		None => Err(format!("say ls, set, unset, pull or push\n\n{usage}")),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn p(line: &str) -> Result<Command, String> {
		parse(line.split_whitespace().map(str::to_owned).collect())
	}

	#[test]
	fn templates_lists_searches_and_deploys() {
		assert_eq!(
			p("templates"),
			Ok(Command::Templates {
				query: None,
				json: false
			})
		);
		assert_eq!(
			p("templates password manager --json"),
			Ok(Command::Templates {
				query: Some("password manager".into()),
				json: true
			})
		);
		assert_eq!(
			p(
				"templates deploy n8n -p shop --server node-01 --set timezone=Europe/Berlin --set a=b=c"
			),
			Ok(Command::TemplateDeploy {
				import: false,
				yes: false,
				template: "n8n".into(),
				place: place(None, Some("shop")),
				server: Some("node-01".into()),
				name: None,
				set: vec![
					("timezone".into(), "Europe/Berlin".into()),
					("a".into(), "b=c".into())
				],
				json: false,
			})
		);
		assert!(
			p("templates deploy")
				.unwrap_err()
				.starts_with("name one template")
		);
		assert!(
			p("templates deploy n8n --set novalue")
				.unwrap_err()
				.contains("--set takes")
		);
		assert!(matches!(
			p("templates import ./mine --yes"),
			Ok(Command::TemplateDeploy { import: true, yes: true, template, .. }) if template == "./mine"
		));
		assert!(
			p("templates import")
				.unwrap_err()
				.starts_with("name one folder")
		);
	}

	fn place(team: Option<&str>, project: Option<&str>) -> Place {
		Place {
			team: team.map(str::to_owned),
			project: project.map(str::to_owned),
		}
	}

	#[test]
	fn no_command_and_help_flags_give_help() {
		assert_eq!(p(""), Ok(Command::Help(None)));
		assert_eq!(p("--help"), Ok(Command::Help(None)));
		assert_eq!(p("help env"), Ok(Command::Help(Some("env".into()))));
		assert_eq!(
			p("deploy web --help"),
			Ok(Command::Help(Some("deploy".into())))
		);
		assert_eq!(p("-V"), Ok(Command::Version));
		// import has its own help, handled by its parser.
		assert_eq!(
			p("import coolify --help"),
			Ok(Command::Import(vec!["coolify".into(), "--help".into()]))
		);
		for c in [
			"login",
			"logout",
			"whoami",
			"apps",
			"deploy",
			"deployments",
			"rollback",
			"logs",
			"env",
		] {
			assert!(help(c).is_some(), "{c}");
		}
	}

	#[test]
	fn deploy_takes_the_app_place_and_wait_options() {
		assert_eq!(
			p("deploy web"),
			Ok(Command::Deploy {
				app: "web".into(),
				place: Place::default(),
				wait: Wait {
					on: false,
					settle: 0,
					timeout: DEFAULT_TIMEOUT
				},
				json: false,
			})
		);
		assert_eq!(
			p("deploy --team=chikof -p chiko-web web --wait --settle 5m --timeout 600 --json"),
			Ok(Command::Deploy {
				app: "web".into(),
				place: place(Some("chikof"), Some("chiko-web")),
				wait: Wait {
					on: true,
					settle: 300,
					timeout: 600
				},
				json: true,
			})
		);
		assert!(p("deploy").unwrap_err().contains("name the application"));
		assert!(p("deploy a b").unwrap_err().contains("too many"));
		assert!(p("deploy web --settle 5m").unwrap_err().contains("--wait"));
		assert!(p("deploy web --wait --timeout 0").is_err());
		assert!(
			p("deploy web --ref main")
				.unwrap_err()
				.contains("unknown option --ref")
		);
		assert!(
			p("deploy web --wait=yes")
				.unwrap_err()
				.contains("takes no value")
		);
		assert!(
			p("deploy web --team")
				.unwrap_err()
				.contains("needs a value")
		);
	}

	#[test]
	fn rollback_logs_and_deployments() {
		assert_eq!(
			p("rollback api --to 42 --wait"),
			Ok(Command::Rollback {
				app: "api".into(),
				place: Place::default(),
				to: Some(42),
				wait: Wait {
					on: true,
					settle: 0,
					timeout: DEFAULT_TIMEOUT
				},
				json: false,
			})
		);
		assert!(p("rollback api --to x").is_err());
		assert_eq!(
			p("logs api -f -n 50"),
			Ok(Command::Logs {
				app: "api".into(),
				place: Place::default(),
				follow: true,
				tail: 50,
			})
		);
		assert!(matches!(
			p("logs api"),
			Ok(Command::Logs {
				follow: false,
				tail: 200,
				..
			})
		));
		assert!(p("logs api --tail 9999").is_err());
		assert!(p("logs api --tail many").is_err());
		assert!(matches!(
			p("deployments api --limit 3 --json"),
			Ok(Command::Deployments {
				limit: 3,
				json: true,
				..
			})
		));
		assert!(p("deployments api --limit 0").is_err());
	}

	#[test]
	fn env_pull_and_push() {
		assert_eq!(
			p("env pull web"),
			Ok(Command::EnvPull {
				app: "web".into(),
				place: Place::default(),
				file: ".env".into(),
				force: false,
			})
		);
		assert_eq!(
			p("env pull web - --force"),
			Ok(Command::EnvPull {
				app: "web".into(),
				place: Place::default(),
				file: "-".into(),
				force: true,
			})
		);
		assert_eq!(
			p("env push web .env.prod -y --prune --dry-run --project 3"),
			Ok(Command::EnvPush {
				app: "web".into(),
				place: place(None, Some("3")),
				file: ".env.prod".into(),
				yes: true,
				prune: true,
				allow_empty: false,
				dry_run: true,
			})
		);
		assert!(p("env push web").is_err());
		assert!(p("env").unwrap_err().contains("pull or push"));
		assert!(
			p("env sync web")
				.unwrap_err()
				.contains("unknown env command")
		);
	}

	#[test]
	fn login_whoami_apps_and_unknowns() {
		assert_eq!(
			p("login --url https://pk.example.com --team chikof"),
			Ok(Command::Login {
				url: Some("https://pk.example.com".into()),
				token: None,
				place: place(Some("chikof"), None),
			})
		);
		assert!(p("login extra").is_err());
		assert_eq!(p("whoami --json"), Ok(Command::Whoami { json: true }));
		assert_eq!(
			p("apps --project chiko-web"),
			Ok(Command::Apps {
				place: place(None, Some("chiko-web")),
				json: false,
			})
		);
		assert!(p("frobnicate").unwrap_err().contains("unknown command"));
		assert!(p("mcp now").is_err());
		// `--` ends the options: a slug that starts with a dash is still an app.
		assert!(matches!(p("deploy -- -odd"), Ok(Command::Deploy { app, .. }) if app == "-odd"));
	}

	#[test]
	fn times_take_seconds_minutes_and_hours() {
		assert_eq!(seconds("90"), Ok(90));
		assert_eq!(seconds("90s"), Ok(90));
		assert_eq!(seconds("5m"), Ok(300));
		assert_eq!(seconds("2h"), Ok(7200));
		assert!(seconds("5d").is_err());
		assert!(seconds("m").is_err());
		assert!(seconds("-5").is_err());
	}
	#[test]
	fn what_follows_the_dashes_is_the_commands_own() {
		let line = |args: &[&str]| parse(args.iter().map(|a| (*a).to_owned()).collect());
		assert_eq!(
			line(&[
				"exec", "web", "-p", "shop", "--", "sh", "-c", "a  b", "--help", "-p"
			]),
			Ok(Command::Exec {
				target: "web".into(),
				place: place(None, Some("shop")),
				argv: ["sh", "-c", "a  b", "--help", "-p"]
					.map(String::from)
					.to_vec(),
			})
		);
		assert!(matches!(
			line(&["shell", "shop/api"]),
			Ok(Command::Exec { target, argv, .. }) if target == "shop/api" && argv.is_empty()
		));
		assert_eq!(
			line(&["run", "web", "--", "env"]),
			Ok(Command::Run {
				app: "web".into(),
				place: Place::default(),
				argv: vec!["env".into()],
			})
		);
		assert_eq!(
			line(&["exec", "--help"]),
			Ok(Command::Help(Some("exec".into())))
		);
		for bad in [
			&["run", "web"][..],
			&["run", "web", "env"],
			&["exec", "web", "ls"],
			&["exec", "web", "--"],
			&["shell", "web", "--", "ls"],
		] {
			assert!(line(bad).is_err(), "{bad:?}");
		}
	}

	#[test]
	fn connect_status_and_one_variable() {
		assert_eq!(
			p("connect pg"),
			Ok(Command::Connect {
				database: "pg".into(),
				place: Place::default()
			})
		);
		assert_eq!(
			p("status --project shop --json"),
			Ok(Command::Status {
				place: place(None, Some("shop")),
				json: true
			})
		);
		assert_eq!(
			p("env ls web --json"),
			Ok(Command::EnvLs {
				app: "web".into(),
				place: Place::default(),
				json: true
			})
		);
		let set = |value: Option<&str>| {
			Ok(Command::EnvSet {
				app: "web".into(),
				place: Place::default(),
				key: "K".into(),
				value: value.map(str::to_owned),
			})
		};
		assert_eq!(p("env set web K=a=b"), set(Some("a=b")));
		assert_eq!(p("env set web K="), set(Some("")));
		assert_eq!(p("env set web K"), set(None));
		assert_eq!(p("env set web K=-"), set(None));
		assert_eq!(
			p("env unset web K"),
			Ok(Command::EnvUnset {
				app: "web".into(),
				place: Place::default(),
				key: "K".into()
			})
		);
		assert!(p("env set web A=1 B=2").is_err());
		assert!(p("completion tcsh").is_err());
	}
}
