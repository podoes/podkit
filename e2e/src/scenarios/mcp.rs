//! `podkit mcp`'s stdio relay against the lab's real server.

use anyhow::{Context, Result, ensure};
use cli::{Target, relay};
use serde_json::{Value, json};

use crate::ctx::Ctx;

/// What an MCP client sends over stdio: initialize, list the tools, call `list_projects`. The
/// relay (the loop `podkit mcp` runs) carries them to the server's `/mcp` endpoint with the API
/// token, and the three answers come back one per line: the server's own name, a tool list that
/// has `list_projects`, and a call that did not fail.
pub async fn stdio_lists_projects(ctx: &Ctx) -> Result<()> {
	let token = std::env::var("PODKIT_TOKEN").context("PODKIT_TOKEN is not set")?;
	let input = [
		json!({
			"jsonrpc": "2.0", "id": 1, "method": "initialize",
			"params": {
				"protocolVersion": "2025-06-18",
				"capabilities": {},
				"clientInfo": { "name": "podkit-e2e", "version": "0" },
			},
		}),
		json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
		json!({
			"jsonrpc": "2.0", "id": 3, "method": "tools/call",
			"params": { "name": "list_projects", "arguments": {} },
		}),
	]
	.iter()
	.map(Value::to_string)
	.collect::<Vec<_>>()
	.join("\n");

	let mut out = Vec::new();
	relay(
		input.as_bytes(),
		&mut out,
		&cli::client(),
		&Target::new(&ctx.url, &token),
	)
	.await
	.context("relay")?;
	let replies = String::from_utf8(out)?
		.lines()
		.map(serde_json::from_str)
		.collect::<Result<Vec<Value>, _>>()
		.context("a reply is not one line of JSON")?;
	ensure!(replies.len() == 3, "expected 3 replies, got {replies:?}");

	ensure!(
		replies[0]["result"]["serverInfo"]["name"] == "podkit",
		"initialize: {}",
		replies[0]
	);
	let tools = replies[1]["result"]["tools"]
		.as_array()
		.with_context(|| format!("tools/list: {}", replies[1]))?;
	ensure!(
		tools.iter().any(|t| t["name"] == "list_projects"),
		"list_projects is not among the tools: {}",
		replies[1]
	);
	ensure!(
		replies[2]["result"]["isError"] != json!(true)
			&& replies[2]["result"]["content"][0]["text"].is_string(),
		"list_projects: {}",
		replies[2]
	);
	Ok(())
}
