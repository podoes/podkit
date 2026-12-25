//! A kind of resource is listed by hand in many places. This holds each of those lists to the
//! schema, so a new kind cannot be forgotten in one of them.
//! `cargo test -p podkit-core --lib -- resource_lists`.
//!
//! Uploads are not here: `app_uploads` hangs off an application and goes with it.

use sqlx::PgPool;

use crate::tests::db_test;

/// Tables with a `server_id` or `environment_id` column that are not resources: records,
/// settings and histories of a server, an environment or a resource. A new table with such a
/// column goes here, or into the lists below.
const NOT_RESOURCES: &[&str] = &[
	"bundle_stopped",
	"canvas_positions",
	"control_plane_backup_settings",
	"cron_tasks",
	"environment_clones",
	"environment_servers",
	"failover_attempts",
	"image_scans",
	"jobs",
	"metric_alerts",
	"networks",
	"notification_events",
	"notification_rules",
	"previews",
	"secret_provider_assignments",
	"server_build_settings",
	"server_drains",
	"server_egress",
	"server_firewall_rules",
	"server_firewalls",
	"server_grants",
	"server_metrics",
	"server_tunnels",
	"shared_env_vars",
	"volume_sources",
];

/// A file under `src`, the functions that together make one list, and the resources the list
/// leaves out.
type List = (
	&'static str,
	&'static [&'static str],
	&'static [&'static str],
);

/// `model_files` (downloaded weights, a server's own) is left out of most lists, and
/// `external_resources` (run by someone else) has no server.
const LISTS: &[List] = &[
	// Missing buckets and sandboxes: a team whose grant was revoked is not let back to a server
	// on which it has only those.
	(
		"scope.rs",
		&["resource_server"],
		&["buckets", "external_resources", "model_files", "sandboxes"],
	),
	// A team's sandboxes are ended by its delete, they do not block it.
	("admin/service.rs", &["resources"], &["sandboxes"]),
	("admin/service.rs", &["borrowers"], &["external_resources"]),
	// Nothing runs for a volume, an external resource or a model file.
	(
		"admin/stop.rs",
		&["everything", "stop_buckets"],
		&["external_resources", "model_files", "volumes"],
	),
	// Sandboxes belong to a team, not to an environment or a project.
	(
		"environments/mod.rs",
		&["resources"],
		&["model_files", "sandboxes"],
	),
	(
		"projects/mod.rs",
		&["resources"],
		&["model_files", "sandboxes"],
	),
	(
		"projects/nav.rs",
		&["sidebar"],
		&["model_files", "sandboxes"],
	),
	// Missing stacks: the search does not find them.
	(
		"search/service.rs",
		&["search"],
		&["model_files", "sandboxes", "stacks"],
	),
	// The four below show what runs and how it does; missing buckets.
	(
		"projects/overview.rs",
		&["states"],
		&[
			"buckets",
			"external_resources",
			"model_files",
			"sandboxes",
			"volumes",
		],
	),
	(
		"metrics/overview.rs",
		&["load"],
		&[
			"buckets",
			"external_resources",
			"model_files",
			"sandboxes",
			"volumes",
		],
	),
	(
		"infrastructure/store.rs",
		&["facts"],
		&[
			"buckets",
			"external_resources",
			"model_files",
			"sandboxes",
			"volumes",
		],
	),
	(
		"servers/host.rs",
		&["owners"],
		&[
			"buckets",
			"external_resources",
			"model_files",
			"sandboxes",
			"volumes",
		],
	),
	// Sandboxes are not placed in a project.
	(
		"infrastructure/store.rs",
		&["placements"],
		&["external_resources", "model_files", "sandboxes", "volumes"],
	),
	// Missing buckets: an alert cannot name one.
	(
		"notifications/service.rs",
		&["alert_targets"],
		&[
			"buckets",
			"external_resources",
			"model_files",
			"sandboxes",
			"volumes",
		],
	),
	// Missing buckets: the graph's homes are those of the things put on networks by hand.
	(
		"projects/graph/mod.rs",
		&["homes"],
		&[
			"buckets",
			"external_resources",
			"model_files",
			"sandboxes",
			"volumes",
		],
	),
	// These have no quota of their own.
	(
		"quotas/service.rs",
		&["used"],
		&["external_resources", "model_files", "volumes"],
	),
	// Missing sandboxes, which are admitted by their own check.
	(
		"quotas/guard.rs",
		&["charged"],
		&["external_resources", "model_files", "sandboxes", "volumes"],
	),
	// Missing buckets from the count of what a team runs on a lent server.
	(
		"placement/grants.rs",
		&["list"],
		&[
			"buckets",
			"external_resources",
			"model_files",
			"sandboxes",
			"volumes",
		],
	),
	// What a drain has to say about: missing sandboxes and volumes no application mounts.
	(
		"moves/service.rs",
		&["inventory"],
		&["external_resources", "sandboxes", "volumes"],
	),
	// A volume's data is named by what mounts it.
	(
		"failover/mod.rs",
		&["announce"],
		&["external_resources", "model_files", "sandboxes", "volumes"],
	),
];

/// The body of the top level `fn name` in `src`, without its comment lines.
fn body_of(src: &str, name: &str) -> String {
	let mut lines = src.lines();
	let opens = |line: &str| {
		!line.starts_with(char::is_whitespace)
			&& line.split_once("fn ").is_some_and(|(_, rest)| {
				rest.strip_prefix(name)
					.is_some_and(|after| after.starts_with(['(', '<']))
			})
	};
	assert!(lines.any(opens), "no fn {name}");
	lines
		.take_while(|line| *line != "}")
		.filter(|line| !line.trim_start().starts_with("//"))
		.collect::<Vec<_>>()
		.join("\n")
}

/// Whether `body` reads `table`, or goes through the module of the same name.
fn names(body: &str, table: &str) -> bool {
	let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
	body.match_indices(table).any(|(at, _)| {
		let (before, after) = (&body[..at], &body[at + table.len()..]);
		!after.starts_with(word)
			&& (before.ends_with("FROM ")
				|| before.ends_with("JOIN ")
				|| (!before.ends_with(word) && after.starts_with("::")))
	})
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn every_resource_list_is_complete(db: PgPool) {
	let tables: Vec<String> = sqlx::query_scalar(
		"SELECT DISTINCT table_name::TEXT FROM information_schema.columns
		WHERE table_schema = current_schema() AND column_name IN ('server_id', 'environment_id')",
	)
	.fetch_all(&db)
	.await
	.unwrap();
	for table in NOT_RESOURCES {
		assert!(
			tables.iter().any(|t| t == table),
			"{table} has no server_id or environment_id column: drop it from NOT_RESOURCES"
		);
	}
	let resources: Vec<&str> = tables
		.iter()
		.map(String::as_str)
		.filter(|t| !NOT_RESOURCES.contains(t))
		.collect();
	let mut wrong = Vec::new();
	for (file, functions, omitted) in LISTS {
		let path = format!("{}/src/{file}", env!("CARGO_MANIFEST_DIR"));
		let src = std::fs::read_to_string(&path).unwrap();
		let body: String = functions.iter().map(|f| body_of(&src, f)).collect();
		for table in &resources {
			match (names(&body, table), omitted.contains(table)) {
				(false, false) => wrong.push(format!("{file} {functions:?} misses {table}")),
				(true, true) => wrong.push(format!(
					"{file} {functions:?} names {table}: drop it from the omissions"
				)),
				_ => {}
			}
		}
	}
	assert!(wrong.is_empty(), "{wrong:#?}");
}
