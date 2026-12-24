//! `podkit export | plan | apply`: a project's `podkit.toml`, over the infrastructure as
//! code API. `podkit project export | import`: the project with its data, as a bundle.
//! A bundle is streamed to and from disk, never held in memory.

use std::collections::BTreeMap;
use std::io::{IsTerminal as _, Write as _};

use base64::Engine as _;
use reqwest::{Method, Response};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt as _;

use crate::api::{Fail, Result, refused};
use crate::args::Place;
use crate::commands::{Ctx, pick};

/// The help of these commands.
pub const USAGE: &str = "Usage:
  podkit export [-o <file>]                 write the project as podkit.toml (no secrets)
  podkit plan <file> [--secrets <file>] [--prune]
                                            what applying the file would change
  podkit apply <file> [--secrets <file>] [--prune] [--deploy]
                                            apply it
  podkit project export <project> -o <file> [--stop] [--recipient <age1…>]
                                            the project, its secrets and the data of its
                                            volumes and databases, in one sealed file
  podkit project import <file> [--map-server <old>=<new>]... [--identity <file>]
                                [--apply] [--deploy]
                                            show what importing would do; --apply does it

All take --team <slug|id>; export, plan and apply take --project <slug|id>.

A bundle is encrypted as a whole. It is sealed to --recipient (an age public key) or to
a passphrase, read from PODKIT_BUNDLE_PASSPHRASE or from stdin; --identity names the
file with the age secret key that opens it. --stop stops the project's applications and
stacks while their data is read, and starts them again. Every server named in a bundle
needs a --map-server, even to a server of the same name.
";

/// A parsed command line of this module.
#[derive(Debug, Default)]
#[allow(
	clippy::struct_excessive_bools,
	reason = "each is a switch of the command line"
)]
pub struct Args {
	/// `export`, `plan`, `apply`, `project export` or `project import`.
	pub verb: String,
	/// The file or project named.
	pub operand: Option<String>,
	/// `--team` and `--project`.
	pub place: Place,
	output: Option<String>,
	secrets: Option<String>,
	recipient: Option<String>,
	identity: Option<String>,
	servers: BTreeMap<String, String>,
	prune: bool,
	deploy: bool,
	stop: bool,
	apply: bool,
}

/// # Errors
/// An unknown or incomplete option.
pub fn parse(args: Vec<String>) -> Result<Args> {
	let mut out = Args::default();
	let mut it = args.into_iter();
	out.verb = it.next().unwrap_or_default();
	if out.verb == "project" {
		let what = it.next().unwrap_or_default();
		if what != "export" && what != "import" {
			return Err(Fail::usage(format!(
				"project export or project import\n\n{USAGE}"
			)));
		}
		out.verb = format!("project {what}");
	}
	let bad = |what: &str| Fail::usage(format!("podkit {what}\n\n{USAGE}"));
	while let Some(arg) = it.next() {
		let mut value = |name: &str| {
			it.next()
				.ok_or_else(|| bad(&format!("{name} needs a value")))
		};
		match arg.as_str() {
			"--team" | "-t" => out.place.team = Some(value("--team")?),
			"--project" | "-p" => out.place.project = Some(value("--project")?),
			"--output" | "-o" => out.output = Some(value("-o")?),
			"--secrets" => out.secrets = Some(value("--secrets")?),
			"--recipient" => out.recipient = Some(value("--recipient")?),
			"--identity" => out.identity = Some(value("--identity")?),
			"--map-server" => {
				let pair = value("--map-server")?;
				let (old, new) = pair
					.split_once('=')
					.ok_or_else(|| bad("--map-server takes <old>=<new>"))?;
				out.servers.insert(old.to_owned(), new.to_owned());
			}
			"--prune" => out.prune = true,
			"--deploy" => out.deploy = true,
			"--stop" => out.stop = true,
			"--apply" => out.apply = true,
			a if a.starts_with('-') => return Err(bad(&format!("does not know {a}"))),
			_ if out.operand.is_none() => out.operand = Some(arg),
			_ => return Err(bad(&format!("takes one file or project, not also {arg}"))),
		}
	}
	Ok(out)
}

fn read(path: &str) -> Result<String> {
	std::fs::read_to_string(path).map_err(|e| Fail::new(format!("cannot read {path}: {e}")))
}

async fn send(ctx: &Ctx, request: reqwest::RequestBuilder) -> Result<Response> {
	request
		.send()
		.await
		.map_err(|e| Fail::new(format!("could not reach podkit at {}: {e}", ctx.api.base())))
}

async fn accepted(response: Response) -> Result<Response> {
	if response.status().is_success() {
		return Ok(response);
	}
	let status = response.status();
	Err(refused(status, &response.text().await.unwrap_or_default()))
}

fn cut(e: &reqwest::Error) -> Fail {
	Fail::new(format!("podkit's answer was cut off: {e}"))
}

async fn body_of(response: Response) -> Result<String> {
	response.text().await.map_err(|e| cut(&e))
}

async fn team_id(ctx: &Ctx, place: &Place) -> Result<i64> {
	let teams = ctx.api.get("/teams").await?;
	let teams = teams.as_array().cloned().unwrap_or_default();
	let wanted = place.team.as_deref().or(ctx.settings.team.as_deref());
	Ok(pick(&teams, wanted, "team", "--team")?["id"]
		.as_i64()
		.unwrap_or_default())
}

async fn project_path(ctx: &Ctx, place: &Place, named: Option<&str>) -> Result<String> {
	let team = team_id(ctx, place).await?;
	let projects = ctx.api.get(&format!("/teams/{team}/projects")).await?;
	let projects = projects.as_array().cloned().unwrap_or_default();
	let wanted = named
		.or(place.project.as_deref())
		.or(ctx.settings.project.as_deref());
	let id = pick(&projects, wanted, "project", "--project")?["id"]
		.as_i64()
		.unwrap_or_default();
	Ok(format!("/teams/{team}/projects/{id}"))
}

/// # Errors
/// When a file cannot be read or written, or podkit refuses.
pub async fn run(ctx: &Ctx, args: Args) -> Result<()> {
	match args.verb.as_str() {
		"export" => export_file(ctx, &args).await,
		"plan" | "apply" => plan_or_apply(ctx, &args).await,
		"project export" => export_bundle(ctx, &args).await,
		_ => import_bundle(ctx, &args).await,
	}
}

async fn export_file(ctx: &Ctx, args: &Args) -> Result<()> {
	let path = project_path(ctx, &args.place, args.operand.as_deref()).await?;
	let request = ctx.api.request(Method::GET, &format!("{path}/export"));
	let text = body_of(accepted(send(ctx, request).await?).await?).await?;
	match args.output.as_deref().filter(|o| *o != "-") {
		Some(out) => {
			std::fs::write(out, text).map_err(|e| Fail::new(format!("cannot write {out}: {e}")))?;
		}
		None => print!("{text}"),
	}
	Ok(())
}

fn print_changes(changes: &Value) {
	for change in changes.as_array().into_iter().flatten() {
		println!(
			"  {} {} {}/{}",
			change["action"].as_str().unwrap_or("?"),
			change["kind"].as_str().unwrap_or("?"),
			change["environment"].as_str().unwrap_or("-"),
			change["name"].as_str().unwrap_or("?"),
		);
	}
}

fn print_issues(issues: &Value) {
	for issue in issues.as_array().into_iter().flatten() {
		match issue.as_str() {
			Some(text) => println!("  issue: {text}"),
			None => println!(
				"  issue: {}: {}",
				issue["path"].as_str().unwrap_or_default(),
				issue["message"].as_str().unwrap_or_default()
			),
		}
	}
}

async fn plan_or_apply(ctx: &Ctx, args: &Args) -> Result<()> {
	let file = args
		.operand
		.as_deref()
		.ok_or_else(|| Fail::usage(format!("name the podkit.toml\n\n{USAGE}")))?;
	let secrets: BTreeMap<String, String> = match args.secrets.as_deref() {
		Some(path) => toml::from_str(&read(path)?)
			.map_err(|_| Fail::new(format!("{path} is not a table of names to strings")))?,
		None => BTreeMap::new(),
	};
	let body = json!({
		"file": read(file)?,
		"secrets": secrets,
		"prune": args.prune,
		"deploy": args.deploy,
	});
	let path = project_path(ctx, &args.place, None).await?;
	let request = ctx
		.api
		.request(Method::POST, &format!("{path}/{}", args.verb))
		.header("content-type", "application/json")
		.body(body.to_string());
	let response = send(ctx, request).await?;
	let status = response.status();
	let text = body_of(response).await?;
	let answer: Value = serde_json::from_str(&text).map_err(|_| refused(status, &text))?;
	// A plan, a refused apply ({"plan": …}) and a run one ({"plan", "report"}).
	let plan = if answer["plan"].is_object() {
		&answer["plan"]
	} else if answer["changes"].is_array() {
		&answer
	} else {
		return Err(refused(status, &text));
	};
	if plan["changes"].as_array().is_some_and(Vec::is_empty) {
		println!("nothing to change");
	}
	print_changes(&plan["changes"]);
	print_issues(&plan["issues"]);
	if args.verb == "apply" {
		if let Some(failed) = answer["report"]["failed"].as_object() {
			return Err(Fail::new(format!(
				"{} {} failed: {}",
				failed["kind"].as_str().unwrap_or("?"),
				failed["name"].as_str().unwrap_or("?"),
				failed["message"].as_str().unwrap_or("?"),
			)));
		}
		if !status.is_success() {
			return Err(Fail::new("the plan has issues; nothing was changed"));
		}
		println!("applied");
	}
	Ok(())
}

fn passphrase() -> Result<String> {
	if let Ok(passphrase) = std::env::var("PODKIT_BUNDLE_PASSPHRASE")
		&& !passphrase.is_empty()
	{
		return Ok(passphrase);
	}
	if std::io::stdin().is_terminal() {
		eprint!("Bundle passphrase (shown as you type): ");
	}
	let mut line = String::new();
	std::io::stdin()
		.read_line(&mut line)
		.map_err(|e| Fail::new(format!("cannot read the passphrase: {e}")))?;
	let line = line.trim_end_matches(['\r', '\n']);
	if line.is_empty() {
		return Err(Fail::usage("no passphrase given"));
	}
	Ok(line.to_owned())
}

async fn export_bundle(ctx: &Ctx, args: &Args) -> Result<()> {
	let project = args
		.operand
		.as_deref()
		.ok_or_else(|| Fail::usage(format!("name the project\n\n{USAGE}")))?;
	let out = args
		.output
		.as_deref()
		.ok_or_else(|| Fail::usage(format!("say where to write with -o\n\n{USAGE}")))?;
	let path = project_path(ctx, &args.place, Some(project)).await?;
	let mut body = json!({ "stop": args.stop });
	match &args.recipient {
		Some(recipient) => body["recipient"] = json!(recipient),
		None => body["passphrase"] = json!(passphrase()?),
	}
	let request = ctx
		.api
		.request(Method::POST, &format!("{path}/bundle-export"))
		.header("content-type", "application/json")
		.body(body.to_string());
	let mut response = accepted(send(ctx, request).await?).await?;

	// Renamed into place once whole, so `out` never holds half a bundle.
	let part = format!("{out}.part");
	let mut options = tokio::fs::OpenOptions::new();
	options.write(true).create(true).truncate(true).mode(0o600);
	let io = |e: std::io::Error| Fail::new(format!("cannot write {part}: {e}"));
	let mut file = options.open(&part).await.map_err(io)?;
	let written = async {
		while let Some(chunk) = response.chunk().await.map_err(|e| cut(&e))? {
			file.write_all(&chunk).await.map_err(io)?;
		}
		file.sync_all().await.map_err(io)
	}
	.await;
	if let Err(e) = written {
		let _ = tokio::fs::remove_file(&part).await;
		return Err(e);
	}
	tokio::fs::rename(&part, out).await.map_err(io)?;
	println!(
		"wrote {out}; all of it is encrypted, so keep the key: nothing in it can be read without"
	);
	Ok(())
}

async fn import_bundle(ctx: &Ctx, args: &Args) -> Result<()> {
	let file = args
		.operand
		.as_deref()
		.ok_or_else(|| Fail::usage(format!("name the bundle\n\n{USAGE}")))?;
	let mut choices = json!({ "servers": args.servers, "deploy": args.deploy });
	match args.identity.as_deref() {
		Some(path) => {
			let text = read(path)?;
			let identity = text
				.lines()
				.find(|l| l.starts_with("AGE-SECRET-KEY-"))
				.ok_or_else(|| Fail::usage(format!("{path} holds no age secret key")))?;
			choices["identity"] = json!(identity.trim());
		}
		None => choices["passphrase"] = json!(passphrase()?),
	}
	let team = team_id(ctx, &args.place).await?;
	let bundle = tokio::fs::File::open(file)
		.await
		.map_err(|e| Fail::new(format!("cannot read {file}: {e}")))?;
	let verb = if args.apply { "apply" } else { "plan" };
	let request = ctx
		.api
		.request(Method::POST, &format!("/teams/{team}/bundles/{verb}"))
		.header(
			"x-podkit-bundle",
			base64::engine::general_purpose::STANDARD.encode(choices.to_string()),
		)
		.header("content-type", "application/octet-stream")
		.body(reqwest::Body::from(bundle));
	let response = send(ctx, request).await?;
	if !args.apply {
		let text = body_of(accepted(response).await?).await?;
		let plan: Value =
			serde_json::from_str(&text).map_err(|e| Fail::new(format!("not a plan: {e}")))?;
		print_plan(&plan);
		return Ok(());
	}
	if response.status() == reqwest::StatusCode::UNPROCESSABLE_ENTITY {
		let text = body_of(response).await?;
		let answer: Value = serde_json::from_str(&text).unwrap_or_default();
		print_plan(&answer["plan"]);
		return Err(Fail::new("the plan has issues; nothing was changed"));
	}
	follow(accepted(response).await?).await
}

fn print_plan(plan: &Value) {
	println!(
		"project {} ({})",
		plan["project"].as_str().unwrap_or("?"),
		plan["state"].as_str().unwrap_or("?")
	);
	print_changes(&plan["changes"]);
	for data in plan["data"].as_array().into_iter().flatten() {
		println!(
			"  {} {} ({} bytes in the bundle, {} unpacked)",
			if data["restored"] == true {
				"already restored"
			} else {
				"restore"
			},
			data["what"].as_str().unwrap_or("?"),
			data["bytes"].as_u64().unwrap_or_default(),
			data["unpacked"].as_u64().unwrap_or_default()
		);
	}
	for (old, new) in plan["servers"].as_object().into_iter().flatten() {
		println!("  server {old} -> {}", new.as_str().unwrap_or("?"));
	}
	for note in plan["left_out"].as_array().into_iter().flatten() {
		println!(
			"  left out: {} {}: {}",
			note["what"].as_str().unwrap_or("?"),
			note["name"].as_str().unwrap_or("?"),
			note["reason"].as_str().unwrap_or("?")
		);
	}
	for warning in plan["warnings"].as_array().into_iter().flatten() {
		println!("  warning: {}", warning.as_str().unwrap_or("?"));
	}
	print_issues(&plan["issues"]);
}

/// Prints an apply's progress lines and says how it ended.
async fn follow(mut response: Response) -> Result<()> {
	let mut buffer = Vec::new();
	while let Some(chunk) = response.chunk().await.map_err(|e| cut(&e))? {
		buffer.extend_from_slice(&chunk);
		while let Some(end) = buffer.iter().position(|&b| b == b'\n') {
			let line: Vec<u8> = buffer.drain(..=end).collect();
			let event: Value = serde_json::from_slice(&line).unwrap_or_default();
			match event["type"].as_str() {
				Some("log") => println!("{}", event["line"].as_str().unwrap_or_default()),
				Some("done") => {
					println!("imported");
					return std::io::stdout()
						.flush()
						.map_err(|e| Fail::new(e.to_string()));
				}
				Some("failed") => {
					return Err(Fail::new(
						event["message"].as_str().unwrap_or("the import failed"),
					));
				}
				_ => {}
			}
		}
	}
	Err(Fail::new(
		"the connection ended before the import did; run it again to see where it stands and finish it",
	))
}

#[cfg(test)]
mod tests {
	use super::*;

	fn line(text: &str) -> Vec<String> {
		text.split(' ').map(str::to_owned).collect()
	}

	#[test]
	fn a_project_import_reads_its_server_map_and_plans_unless_told_to_apply() {
		let a = parse(line(
			"project import web.podkit --map-server local=vps --team acme",
		))
		.unwrap();
		assert_eq!(a.verb, "project import");
		assert_eq!(a.operand.as_deref(), Some("web.podkit"));
		assert_eq!(a.servers.get("local").map(String::as_str), Some("vps"));
		assert_eq!(a.place.team.as_deref(), Some("acme"));
		assert!(!a.apply);
		assert!(parse(line("project import x --map-server nowhere")).is_err());
		assert!(parse(line("project move x")).is_err());
	}
}
