//! `podkit-e2e`: setup, teardown and scenarios for prova (`prova.toml`).
//!
//! `bootstrap` and `teardown` are lab hooks. `scenario <id>` runs one scenario against the
//! nodes and the podkit that the hooks prepared; everything it needs is in the environment.

mod bootstrap;
mod ctx;
mod remote;
mod scenarios;

use std::process::ExitCode;

const USAGE: &str = "usage: podkit-e2e bootstrap [--dogfood] | teardown --dogfood | scenario <id>";

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
	let args: Vec<String> = std::env::args().skip(1).collect();
	let args: Vec<&str> = args.iter().map(String::as_str).collect();
	let result = match args.as_slice() {
		["bootstrap"] => bootstrap::lab().await,
		["bootstrap", "--dogfood"] => bootstrap::dogfood().await,
		["teardown", "--dogfood"] => bootstrap::teardown_dogfood().await,
		["scenario", id] => {
			let Some((_, run)) = scenarios::REGISTRY.iter().find(|(name, _)| name == id) else {
				eprintln!("unknown scenario {id}");
				return ExitCode::from(2);
			};
			match ctx::Ctx::from_env() {
				Ok(ctx) => run(&ctx).await,
				Err(e) => Err(e),
			}
		}
		_ => {
			eprintln!("{USAGE}");
			return ExitCode::from(2);
		}
	};
	match result {
		Ok(()) => ExitCode::SUCCESS,
		Err(e) => {
			eprintln!("{e:#}");
			ExitCode::FAILURE
		}
	}
}

#[cfg(test)]
mod tests {
	use std::collections::BTreeSet;

	#[test]
	fn prova_toml_and_registry_name_the_same_scenarios() {
		let text = include_str!("../../prova.toml");
		let doc: toml::Table = text.parse().expect("prova.toml parses");
		let in_toml: BTreeSet<String> = doc["scenario"]
			.as_array()
			.expect("[[scenario]] entries")
			.iter()
			.filter_map(|s| {
				let run: Vec<&str> = s["run"]
					.as_array()?
					.iter()
					.filter_map(toml::Value::as_str)
					.collect();
				match run.as_slice() {
					["bin/podkit-e2e", "scenario", id] => Some((*id).to_owned()),
					_ => None,
				}
			})
			.collect();
		let in_registry: BTreeSet<String> = super::scenarios::REGISTRY
			.iter()
			.map(|(id, _)| (*id).to_owned())
			.collect();
		assert_eq!(in_toml, in_registry);
	}
}
