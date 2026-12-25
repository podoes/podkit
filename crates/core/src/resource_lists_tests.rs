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

/// A list reads its resources' tables, or `project_resources`, which has every kind that lives
/// in an environment.
const LISTS: &[List] = &[
	// Nothing of a team is on a server because of a model file it downloaded there alone:
	// the file belongs to the server.
	("scope.rs", &["resource_server"], &["model_files"]),
	// A team's sandboxes are ended by its delete, they do not block it.
	("admin/service.rs", &["resources"], &["sandboxes"]),
	("admin/service.rs", &["borrowers"], &[]),
	// Nothing runs for a volume, an external resource or a model file.
	(
		"admin/stop.rs",
		&["everything", "stop_buckets"],
		&["external_resources", "model_files", "volumes"],
	),
	// Sandboxes and model files belong to a team, not to an environment or a project.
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
	// Neither is in a project, which is what a search leads to; both have a page of their own.
	(
		"search/service.rs",
		&["search"],
		&["model_files", "sandboxes"],
	),
	// What has a state in a project: a volume and an external resource have none.
	(
		"projects/overview.rs",
		&["states"],
		&["external_resources", "model_files", "sandboxes", "volumes"],
	),
	// What has figures of its own: the agent does not report a sandbox as a resource.
	(
		"metrics/overview.rs",
		&["load"],
		&["external_resources", "model_files", "sandboxes", "volumes"],
	),
	// The resources a team has made in its projects and runs on its servers.
	(
		"infrastructure/store.rs",
		&["facts"],
		&["external_resources", "model_files", "sandboxes", "volumes"],
	),
	// Sandboxes' containers are not labelled as resources by the agent.
	(
		"servers/host.rs",
		&["owners"],
		&["model_files", "sandboxes"],
	),
	// The table of what runs where, by project and environment.
	(
		"infrastructure/store.rs",
		&["placements"],
		&["external_resources", "model_files", "sandboxes", "volumes"],
	),
	// What has a metric to watch.
	(
		"notifications/service.rs",
		&["alert_targets"],
		&["external_resources", "model_files", "sandboxes", "volumes"],
	),
	// Only the nodes built from the project cards take their server here: `bucket_nodes`,
	// `external_nodes` and the volume nodes bring their own.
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
	// What a deploy is charged for; a sandbox is admitted by its own check.
	(
		"quotas/guard.rs",
		&["charged"],
		&["external_resources", "model_files", "sandboxes", "volumes"],
	),
	// What runs on a lent server.
	(
		"placement/grants.rs",
		&["list"],
		&["external_resources", "model_files", "volumes"],
	),
	// An external resource is on no server.
	("moves/service.rs", &["inventory"], &["external_resources"]),
	// What a server holds that could go elsewhere; a volume's data is named by what mounts it.
	(
		"failover/mod.rs",
		&["announce"],
		&["external_resources", "model_files", "sandboxes", "volumes"],
	),
];

/// The tables behind `project_resources` and what it calls each.
const IN_VIEW: &[(&str, &str)] = &[
	("applications", "application"),
	("buckets", "bucket"),
	("databases", "database"),
	("external_resources", "external"),
	("models", "model"),
	("stacks", "stack"),
	("volumes", "volume"),
];

/// Whether `body` reads `table` through the view: every kind, unless it says which.
fn in_view(body: &str, table: &str) -> bool {
	body.contains("project_resources")
		&& IN_VIEW.iter().any(|(of, kind)| {
			*of == table
				&& body.split_once("kind IN (").is_none_or(|(_, rest)| {
					rest.split_once(')')
						.is_some_and(|(list, _)| list.contains(&format!("'{kind}'")))
				})
		})
}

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
		"SELECT DISTINCT c.table_name::TEXT FROM information_schema.columns c
		JOIN information_schema.tables t USING (table_schema, table_name)
		WHERE c.table_schema = current_schema() AND t.table_type = 'BASE TABLE'
			AND c.column_name IN ('server_id', 'environment_id')",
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
	let mut viewed: Vec<String> = sqlx::query_scalar(
		"SELECT table_name::TEXT FROM information_schema.view_table_usage
		WHERE view_name = 'project_resources' AND table_name <> 'environments'",
	)
	.fetch_all(&db)
	.await
	.unwrap();
	viewed.sort();
	let known: Vec<&str> = IN_VIEW.iter().map(|(table, _)| *table).collect();
	assert_eq!(viewed, known);
	// What is not in the view does not live in an environment.
	for table in &resources {
		assert!(
			known.contains(table) || ["model_files", "sandboxes"].contains(table),
			"{table} is missing from project_resources"
		);
	}
	let mut wrong = Vec::new();
	for (file, functions, omitted) in LISTS {
		let path = format!("{}/src/{file}", env!("CARGO_MANIFEST_DIR"));
		let src = std::fs::read_to_string(&path).unwrap();
		let body: String = functions.iter().map(|f| body_of(&src, f)).collect();
		for table in &resources {
			match (
				names(&body, table) || in_view(&body, table),
				omitted.contains(table),
			) {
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
