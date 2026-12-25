//! `podkit sandbox`: short-lived containers over the sandbox API. A sandbox is a team's, in no
//! project.

use std::collections::BTreeMap;
use std::io::{IsTerminal as _, Read as _, Write as _};

use serde_json::{Value, json};

use crate::api::{Fail, Result};
use crate::args::{self, Opts, Place, seconds, split};
use crate::commands::{Ctx, exited, id_of, pick, print_json, table, text};

/// The most `cp` sends or receives, the API's own limit.
const MAX_FILE: usize = 10 * 1024 * 1024;

/// A side of `cp`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Spot {
	/// A file here; `-` is stdin or stdout.
	Local(String),
	/// A file in a sandbox.
	In {
		/// The sandbox's name or id.
		sandbox: String,
		/// The path in it.
		path: String,
	},
}

/// One `podkit sandbox` command, its fields the options of the same name.
#[allow(
	missing_docs,
	reason = "the variants and fields are the documented options"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SandboxCommand {
	Create {
		/// The request's body, less the server.
		body: Value,
		/// A name or an id.
		server: Option<String>,
		json: bool,
	},
	Ls {
		json: bool,
	},
	Exec {
		sandbox: String,
		argv: Vec<String>,
		cwd: Option<String>,
		/// Seconds.
		timeout: Option<u64>,
		json: bool,
	},
	Cp {
		from: Spot,
		to: Spot,
	},
	Kill {
		sandbox: String,
		json: bool,
	},
}

/// The help of `podkit sandbox`.
pub const HELP: &str = "Usage: podkit sandbox create [--template <t> | --image <ref>] [--name <n>]
                             [--server <s>] [--network none|open] [--runtime <r>]
                             [--cpu <cores>] [--memory <MB>] [--lifetime <time>]
                             [--idle <time>] [--env <KEY>=<value>]... [--json]
       podkit sandbox ls [--json]
       podkit sandbox exec <sandbox> [--cwd <dir>] [--timeout <time>] [--json] -- <cmd> [args]...
       podkit sandbox cp <from> <to>
       podkit sandbox kill <sandbox> [--json]

Short-lived containers for code nobody has reviewed. <sandbox> is a name or an id. Every
command takes --team. Times are seconds, or a number with s, m or h.

exec runs exactly these arguments and exits with their status (124 when the time limit,
default 60s, stopped them); it has no terminal and no input. cp copies one file of at most
10 MB: one side is <sandbox>:<path>, the other a local file or - for stdin and stdout.

The token needs the sandbox scope (or root).
";

fn number<T: std::str::FromStr>(name: &str, raw: &str) -> std::result::Result<T, String> {
	raw.trim()
		.parse()
		.map_err(|_| format!("{name} wants a number, not {raw:?}"))
}

fn spot(raw: &str) -> Spot {
	match raw.split_once(':') {
		// `./a:b` is how to name a local file with a colon.
		Some((sandbox, path)) if !sandbox.is_empty() && !sandbox.contains('/') => Spot::In {
			sandbox: sandbox.to_owned(),
			path: path.to_owned(),
		},
		_ => Spot::Local(raw.to_owned()),
	}
}

/// The body of the create request, from the flags given.
fn create_body(o: &Opts) -> std::result::Result<Value, String> {
	let mut body = serde_json::Map::new();
	for (flag, field) in [
		("--template", "template"),
		("--image", "image"),
		("--name", "name"),
		("--network", "network"),
		("--runtime", "runtime"),
	] {
		if let Some(value) = o.value(flag) {
			body.insert(field.to_owned(), value.into());
		}
	}
	if let Some(cpu) = o.value("--cpu") {
		body.insert("cpu".to_owned(), number::<f64>("--cpu", &cpu)?.into());
	}
	if let Some(mb) = o.value("--memory") {
		body.insert(
			"memory_mb".to_owned(),
			number::<i64>("--memory", &mb)?.into(),
		);
	}
	for (flag, field) in [("--lifetime", "lifetime_s"), ("--idle", "idle_timeout_s")] {
		if let Some(time) = o.value(flag) {
			body.insert(field.to_owned(), seconds(&time)?.into());
		}
	}
	let env = o
		.values
		.iter()
		.filter(|(k, _)| *k == "--env")
		.map(|(_, v)| {
			v.split_once('=')
				.map(|(key, value)| json!({ "key": key, "value": value }))
				.ok_or_else(|| format!("--env takes <KEY>=<value>\n\n{HELP}"))
		})
		.collect::<std::result::Result<Vec<_>, _>>()?;
	if !env.is_empty() {
		body.insert("env".to_owned(), env.into());
	}
	Ok(body.into())
}

/// Parses everything after `podkit sandbox`; `None` asks for the help.
///
/// # Errors
/// A message naming what is wrong.
pub fn parse(
	mut rest: Vec<String>,
) -> std::result::Result<Option<(Place, SandboxCommand)>, String> {
	let argv = match rest.iter().position(|a| a == "--") {
		Some(at) => {
			let argv = rest.split_off(at + 1);
			rest.pop();
			argv
		}
		None => Vec::new(),
	};
	if rest.is_empty() || rest.iter().any(|a| a == "--help" || a == "-h") {
		return Ok(None);
	}
	let action = rest.remove(0);
	let wrong = |what: &str| format!("{what}\n\n{HELP}");
	if action != "exec" && !argv.is_empty() {
		return Err(wrong("only sandbox exec takes a command after --"));
	}
	let valued: &[&'static str] = match action.as_str() {
		"create" => &[
			"--team",
			"--template",
			"--image",
			"--name",
			"--server",
			"--network",
			"--runtime",
			"--cpu",
			"--memory",
			"--lifetime",
			"--idle",
			"--env",
		],
		"exec" => &["--team", "--cwd", "--timeout"],
		"ls" | "cp" | "kill" => &["--team"],
		other => return Err(wrong(&format!("unknown sandbox command {other}"))),
	};
	let switches: &[&'static str] = if action == "cp" { &[] } else { &["--json"] };
	let o = split(rest, switches, valued)?;
	let json = o.has("--json");
	let command = match (action.as_str(), o.positional.as_slice()) {
		("create", []) => SandboxCommand::Create {
			body: create_body(&o)?,
			server: o.value("--server"),
			json,
		},
		("ls", []) => SandboxCommand::Ls { json },
		("exec", [sandbox]) if !argv.is_empty() => SandboxCommand::Exec {
			sandbox: sandbox.clone(),
			argv,
			cwd: o.value("--cwd"),
			timeout: o.value("--timeout").as_deref().map(seconds).transpose()?,
			json,
		},
		("cp", [from, to]) => {
			let (from, to) = (spot(from), spot(to));
			if matches!(from, Spot::In { .. }) == matches!(to, Spot::In { .. }) {
				return Err(wrong(
					"one side of cp is <sandbox>:<path>, the other is local",
				));
			}
			SandboxCommand::Cp { from, to }
		}
		("kill", [sandbox]) => SandboxCommand::Kill {
			sandbox: sandbox.clone(),
			json,
		},
		_ => return Err(wrong(&format!("wrong arguments for sandbox {action}"))),
	};
	Ok(Some((
		Place {
			team: o.value("--team"),
			project: None,
		},
		command,
	)))
}

/// `argv` as one line `sh -c` splits back into the same arguments: the API runs a line.
#[must_use]
pub fn quoted(argv: &[String]) -> String {
	let quoted: Vec<String> = argv
		.iter()
		.map(|a| format!("'{}'", a.replace('\'', r"'\''")))
		.collect();
	quoted.join(" ")
}

/// `bytes` as they are in a URL's query.
fn encoded(text: &str) -> String {
	text.bytes()
		.map(|b| {
			if b.is_ascii_alphanumeric() || b"-_.~/".contains(&b) {
				char::from(b).to_string()
			} else {
				format!("%{b:02X}")
			}
		})
		.collect()
}

/// The sandbox `wanted` names, by id or else by name: a running one before an ended one.
async fn find(ctx: &Ctx, base: &str, wanted: &str) -> Result<Value> {
	let all = ctx.api.get(base).await?;
	let all = all.as_array().map(Vec::as_slice).unwrap_or_default();
	if let Some(one) = all.iter().find(|s| id_of(s).to_string() == wanted) {
		return Ok(one.clone());
	}
	let named: Vec<&Value> = all
		.iter()
		.filter(|s| s["name"].as_str() == Some(wanted))
		.collect();
	let live: Vec<&Value> = named
		.iter()
		.filter(|s| matches!(s["status"].as_str(), Some("running" | "starting")))
		.copied()
		.collect();
	match (live.as_slice(), named.as_slice()) {
		([one], _) | ([], [one]) => Ok((*one).clone()),
		(_, []) => Err(Fail::usage(format!("there is no sandbox {wanted}"))),
		_ => Err(Fail::usage(format!(
			"several sandboxes are called {wanted}; name one by its id (podkit sandbox ls)"
		))),
	}
}

fn read_local(path: &str) -> Result<Vec<u8>> {
	let failed = |e: std::io::Error| Fail::usage(format!("could not read {path}: {e}"));
	let reader: Box<dyn std::io::Read> = if path == "-" {
		if std::io::stdin().is_terminal() {
			return Err(Fail::usage(
				"- reads stdin, which is a terminal: pipe the file",
			));
		}
		Box::new(std::io::stdin())
	} else {
		Box::new(std::fs::File::open(path).map_err(failed)?)
	};
	let mut content = Vec::new();
	reader
		.take(MAX_FILE as u64 + 1)
		.read_to_end(&mut content)
		.map_err(failed)?;
	if content.len() > MAX_FILE {
		return Err(Fail::usage(format!("{path} is larger than 10 MB")));
	}
	Ok(content)
}

async fn create(
	ctx: &Ctx,
	team: i64,
	mut body: Value,
	server: Option<&str>,
	json: bool,
) -> Result<()> {
	if let Some(server) = server {
		let servers = ctx.api.get(&format!("/teams/{team}/servers")).await?;
		let servers = servers.as_array().map(Vec::as_slice).unwrap_or_default();
		let found = match servers.iter().find(|s| s["name"] == server) {
			Some(found) => found,
			None => pick(servers, Some(server), "server", "--server")?,
		};
		body["server_id"] = id_of(found).into();
	}
	let made = ctx
		.api
		.post(&format!("/teams/{team}/sandboxes"), Some(&body))
		.await?;
	if json {
		print_json(&made);
	} else {
		println!("{} ({})", text(&made, "name"), id_of(&made));
	}
	Ok(())
}

async fn copy(ctx: &Ctx, base: &str, from: Spot, to: Spot) -> Result<()> {
	let url = async |sandbox: &str, path: &str| {
		let found = find(ctx, base, sandbox).await?;
		Ok::<_, Fail>(format!(
			"{base}/{}/file?path={}",
			id_of(&found),
			encoded(path)
		))
	};
	match (from, to) {
		(Spot::Local(local), Spot::In { sandbox, path }) => {
			let content = read_local(&local)?;
			ctx.api
				.put_bytes(&url(&sandbox, &path).await?, content)
				.await
		}
		(Spot::In { sandbox, path }, Spot::Local(local)) => {
			let content = ctx.api.get_bytes(&url(&sandbox, &path).await?).await?;
			let written = if local == "-" {
				std::io::stdout().write_all(&content)
			} else {
				std::fs::write(&local, &content)
			};
			written.map_err(|e| Fail::new(format!("could not write {local}: {e}")))
		}
		_ => Err(Fail::usage("one side of cp is <sandbox>:<path>")),
	}
}

/// Runs one `podkit sandbox` command.
///
/// # Errors
/// When podkit refuses, a file cannot be read or written, or the command in the sandbox
/// fails.
pub async fn run(ctx: &Ctx, place: &args::Place, command: SandboxCommand) -> Result<()> {
	let team = id_of(&ctx.team(place).await?);
	let base = format!("/teams/{team}/sandboxes");
	match command {
		SandboxCommand::Create { body, server, json } => {
			create(ctx, team, body, server.as_deref(), json).await?;
		}
		SandboxCommand::Ls { json } => {
			let all = ctx.api.get(&base).await?;
			if json {
				print_json(&all);
				return Ok(());
			}
			let mut rows = vec![
				["ID", "NAME", "STATUS", "IMAGE", "EXPIRES"]
					.map(String::from)
					.to_vec(),
			];
			for s in all.as_array().into_iter().flatten() {
				rows.push(vec![
					id_of(s).to_string(),
					text(s, "name"),
					text(s, "status"),
					text(s, "image")
						.split('@')
						.next()
						.unwrap_or_default()
						.to_owned(),
					text(s, "expires_at"),
				]);
			}
			print!("{}", table(&rows));
		}
		SandboxCommand::Exec {
			sandbox,
			argv,
			cwd,
			timeout,
			json,
		} => {
			let found = find(ctx, &base, &sandbox).await?;
			let body = json!({
				"cmd": quoted(&argv),
				"cwd": cwd,
				"env": BTreeMap::<String, String>::new(),
				"timeout": timeout,
			});
			let result = ctx
				.api
				.post(&format!("{base}/{}/exec", id_of(&found)), Some(&body))
				.await?;
			if json {
				print_json(&result);
			} else {
				print!("{}", text(&result, "stdout"));
				let _ = std::io::stdout().flush();
				eprint!("{}", text(&result, "stderr"));
				if result["truncated"] == true {
					eprintln!("podkit: the output was cut at 1 MB");
				}
			}
			return exited(result["exit_code"].as_i64().unwrap_or(1));
		}
		SandboxCommand::Cp { from, to } => copy(ctx, &base, from, to).await?,
		SandboxCommand::Kill { sandbox, json } => {
			let found = find(ctx, &base, &sandbox).await?;
			let killed = ctx
				.api
				.post(&format!("{base}/{}/kill", id_of(&found)), None)
				.await?;
			if json {
				print_json(&killed);
			} else {
				println!("Killed {}", text(&found, "name"));
			}
		}
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	fn line(args: &[&str]) -> std::result::Result<Option<(Place, SandboxCommand)>, String> {
		parse(args.iter().map(|a| (*a).to_owned()).collect())
	}

	#[test]
	fn create_builds_the_request() {
		let parsed = line(&[
			"create",
			"--team",
			"t",
			"--template",
			"python",
			"--cpu",
			"1.5",
			"--memory",
			"256",
			"--lifetime",
			"5m",
			"--env",
			"A=b=c",
			"--json",
		]);
		let Ok(Some((place, SandboxCommand::Create { body, json, .. }))) = parsed else {
			panic!("{parsed:?}");
		};
		assert_eq!((place.team.as_deref(), json), (Some("t"), true));
		assert_eq!(
			body,
			serde_json::json!({ "template": "python", "cpu": 1.5, "memory_mb": 256,
				"lifetime_s": 300, "env": [{ "key": "A", "value": "b=c" }] })
		);
	}

	#[test]
	fn exec_cp_and_their_mistakes() {
		assert!(matches!(
			line(&["exec", "sb", "--timeout", "2m", "--", "ls", "--help"]),
			Ok(Some((_, SandboxCommand::Exec { argv, timeout: Some(120), .. })))
				if argv == ["ls", "--help"]
		));
		assert!(matches!(
			line(&["cp", "./a:b", "sb:/tmp/x"]),
			Ok(Some((
				_,
				SandboxCommand::Cp {
					from: Spot::Local(_),
					to: Spot::In { .. }
				}
			)))
		));
		assert_eq!(line(&["exec", "--help"]), Ok(None));
		for bad in [
			&["exec", "sb"][..],
			&["exec", "sb", "ls"],
			&["cp", "a", "b"],
			&["cp", "sb:a", "sb:b"],
			&["kill"],
			&["ls", "x"],
			&["rm"],
		] {
			assert!(line(bad).is_err(), "{bad:?}");
		}
	}

	#[test]
	fn a_shell_gets_back_the_same_arguments() {
		let argv = ["printf", "[%s]", "a  b", "it's", "$HOME", "", "*", "\n;rm"].map(String::from);
		let out = std::process::Command::new("sh")
			.args(["-c", &quoted(&argv)])
			.output()
			.unwrap();
		assert_eq!(
			String::from_utf8_lossy(&out.stdout),
			"[a  b][it's][$HOME][][*][\n;rm]"
		);
	}
}
