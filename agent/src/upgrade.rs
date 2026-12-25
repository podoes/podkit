//! `/v1/database-upgrades`: a newer major of Postgres for a database, by dump and restore into
//! a new volume.
//!
//! The database's containers are stopped and removed before anything is read, so no client can
//! reach the old server. It is then started again on its own volume with no network at all,
//! and the new server joins that loopback: the newer `pg_dumpall` reads one and `psql` writes
//! the other, with the first error fatal. The old volume is never removed or renamed here.
//!
//! A run that fails removes its two containers. One that is cut off (the agent or the control
//! plane dies) leaves them; [`clear`] removes them, and nothing else may start a server on
//! either volume before it has.
//!
//! [`mark_served`] records on this server which volumes a database has served clients from,
//! so a control plane restored from a backup cannot have one deleted as if it had not.

use proto::names;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use bollard::Docker;
use bollard::container::LogOutput;
use bollard::exec::{CreateExecOptions, StartExecResults};
use futures_util::StreamExt;
use proto::{Event, Stream, UpgradeDatabase, UpgradeProbe, UpgradeProbeRequest, UpgradeRunRequest};
use serde::Deserialize;
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::Ctx;
use crate::backup::{exit_code, next_restore_seq};
use crate::drill::valid_image;
use crate::model_download::{ensure_image, valid_ref};
use crate::podman::{ContainerSpec, Podman, summary_name};

/// Every container of an upgrade starts with this.
const LABEL: &str = "podkit.upgrade";
/// How long a clean shutdown may take before Podman kills the server.
const STOP_TIMEOUT_S: i32 = 600;
const READY_TIMEOUT: Duration = Duration::from_mins(10);

fn source_name(database: i64) -> String {
	names::Helper::UpgradeSource(database).name()
}

fn target_name(database: i64) -> String {
	names::Helper::UpgradeTarget(database).name()
}

// --- volumes that served ---

/// The database of a data volume, `podkit-db-{id}-data[-g{n}]`.
fn database_of(volume: &str) -> Option<i64> {
	let (id, rest) = volume.strip_prefix("podkit-db-")?.split_once('-')?;
	rest.starts_with("data").then(|| id.parse().ok())?
}

fn served_file(data_dir: &Path, database: i64) -> PathBuf {
	data_dir
		.join("served-volumes")
		.join(format!("db-{database}"))
}

/// The data volumes the database has served from, the latest last.
///
/// # Errors
/// The record cannot be read.
pub async fn served(data_dir: &Path, database: i64) -> std::io::Result<Vec<String>> {
	match tokio::fs::read_to_string(served_file(data_dir, database)).await {
		Ok(text) => Ok(text.lines().map(str::to_owned).collect()),
		Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
		Err(e) => Err(e),
	}
}

async fn write_served(data_dir: &Path, database: i64, volumes: &[String]) -> std::io::Result<()> {
	let path = served_file(data_dir, database);
	if let Some(dir) = path.parent() {
		tokio::fs::create_dir_all(dir).await?;
	}
	crate::supervisor::write_atomic(&path, volumes.join("\n").as_bytes()).await
}

/// Records the data volumes among `volumes` as served from. Called before a database's own
/// container starts; the two temporary servers of an upgrade serve nobody.
///
/// # Errors
/// The record cannot be read or written.
pub async fn mark_served(data_dir: &Path, volumes: &[proto::VolumeMount]) -> std::io::Result<()> {
	for volume in volumes {
		let Some(database) = database_of(&volume.name) else {
			continue;
		};
		let mut record = served(data_dir, database).await?;
		if record.last() != Some(&volume.name) {
			record.retain(|v| *v != volume.name);
			record.push(volume.name.clone());
			write_served(data_dir, database, &record).await?;
		}
	}
	Ok(())
}

/// Which earlier use of a volume stops its deletion.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Unless {
	/// The database has ever served from it.
	Served,
	/// It is the one the database served from last.
	Serving,
}

/// Whether `volume` may not be deleted.
///
/// # Errors
/// The record cannot be read.
pub async fn keeps(data_dir: &Path, volume: &str, unless: Unless) -> std::io::Result<bool> {
	let Some(database) = database_of(volume) else {
		return Ok(false);
	};
	let record = served(data_dir, database).await?;
	Ok(match unless {
		Unless::Served => record.iter().any(|v| v == volume),
		Unless::Serving => record.last().is_some_and(|v| v == volume),
	})
}

/// Drops a deleted volume from the record.
///
/// # Errors
/// The record cannot be read or written.
pub async fn forget_served(data_dir: &Path, volume: &str) -> std::io::Result<()> {
	let Some(database) = database_of(volume) else {
		return Ok(());
	};
	let mut record = served(data_dir, database).await?;
	let before = record.len();
	record.retain(|v| v != volume);
	if record.len() < before {
		write_served(data_dir, database, &record).await?;
	}
	Ok(())
}

/// The runs in progress, by database.
static RUNNING: Mutex<BTreeMap<i64, CancellationToken>> = Mutex::new(BTreeMap::new());

fn running() -> std::sync::MutexGuard<'static, BTreeMap<i64, CancellationToken>> {
	RUNNING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One database's place in [`RUNNING`], given up when dropped.
struct Registered(i64);

impl Drop for Registered {
	fn drop(&mut self) {
		running().remove(&self.0);
	}
}

/// Ends a run of the database, if one is going on, and removes its containers.
///
/// # Errors
/// What could not be removed.
pub async fn clear(podman: &Podman, database: i64) -> Result<(), String> {
	for _ in 0..600 {
		let token = running().get(&database).cloned();
		let Some(token) = token else { break };
		token.cancel();
		tokio::time::sleep(Duration::from_millis(100)).await;
	}
	if running().contains_key(&database) {
		return Err("the upgrade running on this server did not end".to_owned());
	}
	remove_containers(podman, database).await
}

/// The target goes first: it lives in the source's network.
async fn remove_containers(podman: &Podman, database: i64) -> Result<(), String> {
	for name in [target_name(database), source_name(database)] {
		podman
			.remove(&name)
			.await
			.map_err(|e| format!("removing {name} failed: {e}"))?;
	}
	Ok(())
}

/// Removes what an agent that died in the middle of an upgrade left running.
pub async fn sweep(podman: &Podman) {
	let containers = match podman.list(names::UPGRADE_PREFIX).await {
		Ok(list) => list,
		Err(e) => {
			tracing::warn!(error = %e, "cannot list upgrade containers");
			return;
		}
	};
	let mut names: Vec<&str> = containers.iter().filter_map(summary_name).collect();
	names.sort_unstable();
	for name in names {
		if let Err(e) = podman.remove(name).await {
			tracing::warn!(container = %name, error = %e, "removing a leftover upgrade failed");
		}
	}
}

/// Runs `script` in `container`, returning its exit code, stdout and stderr.
async fn exec(
	docker: &Docker,
	container: &str,
	script: &str,
	env: &[(&str, &str)],
	stdin: Option<&str>,
) -> Result<(i64, String, String), String> {
	let created = docker
		.create_exec(
			container,
			CreateExecOptions::<String> {
				attach_stdin: Some(stdin.is_some()),
				attach_stdout: Some(true),
				attach_stderr: Some(true),
				env: Some(env.iter().map(|(k, v)| format!("{k}={v}")).collect()),
				cmd: Some(vec!["sh".to_owned(), "-c".to_owned(), script.to_owned()]),
				..Default::default()
			},
		)
		.await
		.map_err(|e| format!("create exec in {container}: {e}"))?;
	let StartExecResults::Attached {
		mut output,
		mut input,
	} = docker
		.start_exec(&created.id, None)
		.await
		.map_err(|e| format!("start exec in {container}: {e}"))?
	else {
		return Err("exec started detached".to_owned());
	};
	if let Some(stdin) = stdin {
		input
			.write_all(stdin.as_bytes())
			.await
			.map_err(|e| format!("cannot write to {container}: {e}"))?;
		input
			.shutdown()
			.await
			.map_err(|e| format!("cannot write to {container}: {e}"))?;
	}
	let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
	while let Some(item) = output.next().await {
		match item.map_err(|e| format!("exec stream: {e}"))? {
			LogOutput::StdErr { message } => stderr.extend_from_slice(&message),
			other => stdout.extend_from_slice(&other.into_bytes()),
		}
	}
	Ok((
		exit_code(docker, &created.id).await?,
		String::from_utf8_lossy(&stdout).into_owned(),
		String::from_utf8_lossy(&stderr).into_owned(),
	))
}

/// The first `ERROR` or `FATAL` line. The lines under it quote statements and rows.
fn error_line(stderr: &str) -> &str {
	stderr
		.lines()
		.find(|l| l.contains("ERROR:") || l.contains("FATAL:") || l.contains("error:"))
		.unwrap_or("it failed without saying why")
}

/// The server a query runs against.
#[derive(Clone, Copy)]
struct Server<'a> {
	container: &'a str,
	port: &'a str,
	user: &'a str,
	password: &'a str,
}

/// Runs `sql` in `database` of `server` and returns what it printed. The session is a
/// superuser's, so nothing a role of that database made may stand in for a built-in.
async fn query(
	docker: &Docker,
	server: Server<'_>,
	database: &str,
	sql: &str,
) -> Result<String, String> {
	let (code, stdout, stderr) = exec(
		docker,
		server.container,
		r#"exec psql -X -q -A -t -v ON_ERROR_STOP=1 -h 127.0.0.1 -p "$PORT" -U "$DB_USER""#,
		&[
			("PORT", server.port),
			("DB_USER", server.user),
			("PGPASSWORD", server.password),
			("PGDATABASE", database),
			("PGOPTIONS", "-c search_path=pg_catalog,pg_temp"),
		],
		Some(sql),
	)
	.await?;
	if code == 0 {
		Ok(stdout)
	} else {
		Err(error_line(&stderr).to_owned())
	}
}

const DATABASE_NAMES: &str = "SELECT coalesce(json_agg(datname ORDER BY datname COLLATE \"C\"), '[]') \
	FROM pg_database WHERE datallowconn AND datname <> 'template0';";

async fn database_names(docker: &Docker, server: Server<'_>) -> Result<Vec<String>, String> {
	let json = query(docker, server, "postgres", DATABASE_NAMES).await?;
	serde_json::from_str(json.trim()).map_err(|e| format!("cannot read the database list: {e}"))
}

// --- probe ---

const SERVER_FACTS: &str = "SELECT json_build_object(
	'databases', (SELECT json_agg(json_build_object('name', datname,
		'bytes', CASE WHEN datallowconn THEN pg_database_size(oid) ELSE 0 END,
		'encoding', pg_encoding_to_char(encoding), 'collate', datcollate,
		'allow_connections', datallowconn) ORDER BY datname)
		FROM pg_database WHERE datname <> 'template0'),
	'wal_bytes', (SELECT coalesce(sum(size), 0)::bigint FROM pg_ls_waldir()),
	'connections', (SELECT count(*) FROM pg_stat_activity
		WHERE backend_type = 'client backend' AND pid <> pg_backend_pid()),
	'prepared_transactions', (SELECT count(*) FROM pg_prepared_xacts),
	'replication_slots', (SELECT count(*) FROM pg_replication_slots),
	'subscriptions', (SELECT count(*) FROM pg_subscription),
	'tablespaces', (SELECT count(*) FROM pg_tablespace
		WHERE spcname NOT IN ('pg_default', 'pg_global')),
	'system_settings', (SELECT coalesce(json_agg(name ORDER BY name), '[]') FROM pg_settings
		WHERE sourcefile LIKE '%postgresql.auto.conf'
			AND name NOT LIKE 'recovery\\_%' AND name <> 'restore_command'),
	'maintenance_database_settings', (SELECT count(*) FROM pg_db_role_setting s
		JOIN pg_database d ON d.oid = s.setdatabase WHERE d.datname IN ('postgres', 'template1'))
);";

#[derive(Deserialize)]
struct Facts {
	databases: Vec<UpgradeDatabase>,
	wal_bytes: u64,
	connections: u64,
	prepared_transactions: u64,
	replication_slots: u64,
	subscriptions: u64,
	tablespaces: u64,
	system_settings: Vec<String>,
	maintenance_database_settings: u64,
}

/// The extension names the control files of an image's `extension` directory list.
fn extension_names(listing: &str) -> Vec<String> {
	let mut names: Vec<String> = listing
		.lines()
		.filter_map(|l| l.trim().rsplit('/').next()?.strip_suffix(".control"))
		.map(str::to_owned)
		.collect();
	names.sort_unstable();
	names
}

/// What the target image ships, asked of the image itself.
async fn image_extensions(ctx: &Ctx, image: &str) -> Result<Vec<String>, String> {
	let podman = ctx.podman();
	let (tx, mut rx) = mpsc::channel(64);
	let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
	let pulled = ensure_image(&podman, image, &tx).await;
	drop(tx);
	let _ = drain.await;
	pulled?;
	let name = names::Helper::UpgradeProbe(next_restore_seq()).name();
	podman
		.remove(&name)
		.await
		.map_err(|e| format!("removing a leftover probe failed: {e}"))?;
	podman
		.create_container(ContainerSpec {
			name: name.clone(),
			image: image.to_owned(),
			entrypoint: Some(vec!["sleep".to_owned()]),
			command: Some(vec!["120".to_owned()]),
			labels: vec![(LABEL.to_owned(), "probe".to_owned())],
			no_network: true,
			stop_timeout_s: Some(0),
			..Default::default()
		})
		.await
		.map_err(|e| format!("cannot create a container of {image}: {e}"))?;
	let listed = async {
		podman
			.start(&name)
			.await
			.map_err(|e| format!("cannot start {image}: {e}"))?;
		let (code, out, _) = exec(
			podman.docker(),
			&name,
			r#"ls "$(pg_config --sharedir)"/extension/*.control"#,
			&[],
			None,
		)
		.await?;
		if code == 0 {
			Ok(extension_names(&out))
		} else {
			Err(format!("cannot list the extensions of {image}"))
		}
	}
	.await;
	if let Err(e) = podman.remove(&name).await {
		tracing::warn!(container = %name, error = %e, "removing the probe failed");
	}
	listed
}

/// Reads what [`UpgradeProbe`] holds from a running database. Changes nothing.
///
/// # Errors
/// A message safe to show the database's owner.
pub async fn probe(ctx: &Ctx, req: &UpgradeProbeRequest) -> Result<UpgradeProbe, String> {
	if !valid_image(&req.target_image) {
		return Err(format!("invalid image {:?}", req.target_image));
	}
	let docker = &ctx.docker;
	let server = Server {
		container: &req.container,
		port: "5432",
		user: &req.user,
		password: &req.password,
	};
	let json = query(docker, server, "postgres", SERVER_FACTS).await?;
	let mut facts: Facts = serde_json::from_str(json.trim())
		.map_err(|e| format!("cannot read what the database answered: {e}"))?;
	for database in facts.databases.iter_mut().filter(|d| d.allow_connections) {
		let json = query(
			docker,
			server,
			&database.name,
			"SELECT coalesce(json_agg(extname ORDER BY extname), '[]') FROM pg_extension;",
		)
		.await?;
		database.extensions = serde_json::from_str(json.trim())
			.map_err(|e| format!("cannot read the extensions: {e}"))?;
	}
	let target_extensions = image_extensions(ctx, &req.target_image).await?;
	let free_bytes = match ctx.podman().graph_root().await {
		Ok(Some(root)) => crate::stats::disk_stats(std::path::Path::new(&root))
			.await
			.map(|d| d.free),
		_ => None,
	};
	Ok(UpgradeProbe {
		databases: facts.databases,
		target_extensions,
		free_bytes,
		wal_bytes: facts.wal_bytes,
		connections: facts.connections,
		prepared_transactions: facts.prepared_transactions,
		replication_slots: facts.replication_slots,
		subscriptions: facts.subscriptions,
		tablespaces: facts.tablespaces,
		system_settings: facts.system_settings,
		maintenance_database_settings: facts.maintenance_database_settings,
	})
}

// --- verification ---

/// Roles, databases and settings; everything here must be equal in the copy.
const SERVER_REPORT: &str =
	"SELECT 'role ' || quote_ident(rolname) || ' ' || concat_ws(',', rolsuper, rolinherit,
	rolcreaterole, rolcreatedb, rolcanlogin, rolreplication, rolbypassrls, rolconnlimit,
	md5(coalesce(rolpassword, '')))
FROM pg_authid WHERE rolname !~ '^pg_' ORDER BY rolname COLLATE \"C\";
SELECT 'database ' || quote_ident(datname) || ' ' || concat_ws(',', pg_get_userbyid(datdba),
	pg_encoding_to_char(encoding), datcollate, datctype)
FROM pg_database WHERE datname <> 'template0' ORDER BY datname COLLATE \"C\";
SELECT 'setting ' || concat_ws(' ', coalesce(quote_ident(d.datname), '*'),
	coalesce(quote_ident(r.rolname), '*'), s.setconfig::text)
FROM pg_db_role_setting s LEFT JOIN pg_database d ON d.oid = s.setdatabase
LEFT JOIN pg_roles r ON r.oid = s.setrole
ORDER BY coalesce(d.datname, '') COLLATE \"C\", coalesce(r.rolname, '') COLLATE \"C\";";

/// Row counts, sequence values and large objects of one database. Extension tables are the
/// extension's to fill, and materialized views are recomputed by the restore.
const DATABASE_REPORT: &str = r#"SELECT format('SELECT %L || '' '' || count(*) FROM ONLY %I.%I;',
	'table ' || quote_ident(n.nspname) || '.' || quote_ident(c.relname), n.nspname, c.relname)
FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
WHERE c.relkind = 'r' AND n.nspname NOT IN ('pg_catalog', 'information_schema')
	AND n.nspname !~ '^pg_(toast|temp)'
	AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_class'::regclass
		AND d.objid = c.oid AND d.deptype = 'e')
ORDER BY n.nspname COLLATE "C", c.relname COLLATE "C" \gexec
SELECT format('SELECT %L || '' '' || last_value || '' '' || is_called FROM %I.%I;',
	'sequence ' || quote_ident(n.nspname) || '.' || quote_ident(c.relname), n.nspname, c.relname)
FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
WHERE c.relkind = 'S' AND n.nspname !~ '^pg_(toast|temp)'
	AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_class'::regclass
		AND d.objid = c.oid AND d.deptype = 'e')
ORDER BY n.nspname COLLATE "C", c.relname COLLATE "C" \gexec
SELECT 'large_objects ' || count(*) FROM pg_largeobject_metadata;
SELECT 'extension ' || extname FROM pg_extension ORDER BY extname COLLATE "C";"#;

/// What differs first between two reports, in words that carry no password hash or setting.
fn first_difference(source: &str, copy: &str) -> Option<String> {
	let (mut a, mut b) = (source.lines(), copy.lines());
	loop {
		let (old, new) = (a.next(), b.next());
		if old.is_none() && new.is_none() {
			return None;
		}
		if old == new {
			continue;
		}
		let shown = |line: Option<&str>| {
			let Some(line) = line else {
				return "nothing".to_owned();
			};
			let words = match line.split(' ').next() {
				Some("role" | "database") => 2,
				Some("setting") => 3,
				_ => usize::MAX,
			};
			line.split(' ').take(words).collect::<Vec<_>>().join(" ")
		};
		return Some(format!(
			"the old server has `{}` where the copy has `{}`",
			shown(old),
			shown(new)
		));
	}
}

async fn verify(
	docker: &Docker,
	source: Server<'_>,
	target: Server<'_>,
) -> Result<(usize, usize), String> {
	let old = query(docker, source, "postgres", SERVER_REPORT).await?;
	let new = query(docker, target, "postgres", SERVER_REPORT).await?;
	if let Some(difference) = first_difference(&old, &new) {
		return Err(format!("the copy does not match: {difference}"));
	}
	let names = database_names(docker, source).await?;
	let mut tables = 0;
	for name in &names {
		let old = query(docker, source, name, DATABASE_REPORT).await?;
		let new = query(docker, target, name, DATABASE_REPORT).await?;
		if let Some(difference) = first_difference(&old, &new) {
			return Err(format!(
				"the copy of database {name} does not match: {difference}"
			));
		}
		tables += old.lines().filter(|l| l.starts_with("table ")).count();
	}
	Ok((names.len(), tables))
}

// --- run ---

/// The dump of every database, piped into the new server. The new server's own superuser
/// exists already, so the one statement creating it is left out; it can only appear before the
/// first `\connect`, among the roles.
const COPY: &str = r#"set -o pipefail
pg_dumpall -h 127.0.0.1 -p 5432 -U "$DB_USER" \
	| awk -v plain="CREATE ROLE $DB_USER;" -v quoted="CREATE ROLE \"$DB_USER\";" \
		'/^\\connect /{body=1} !body && ($0==plain || $0==quoted){next} {print}' \
	| PGOPTIONS='-c default_transaction_read_only=off -c search_path=pg_catalog,pg_temp' \
		psql -X -q -v ON_ERROR_STOP=1 -h /var/run/postgresql -p 5433 -U "$DB_USER" -d postgres >/dev/null"#;

fn validate(req: &UpgradeRunRequest) -> Result<(), String> {
	let own = format!("podkit-db-{}-", req.database_id);
	for volume in [&req.old_volume, &req.new_volume] {
		if !volume.starts_with(&own) || !valid_ref(volume, false) {
			return Err(format!("invalid volume name {volume:?}"));
		}
	}
	if req.old_volume == req.new_volume {
		return Err("the new volume is the old one".to_owned());
	}
	for image in [&req.old_image, &req.new_image] {
		if !valid_image(image) {
			return Err(format!("invalid image {image:?}"));
		}
	}
	for path in [&req.old_data_path, &req.new_data_path] {
		if !path.starts_with('/') || path.contains("..") || path.contains(':') {
			return Err(format!("invalid data path {path:?}"));
		}
	}
	if req.user.is_empty() || req.user.chars().any(|c| c.is_control() || c == '"') {
		return Err("invalid user name".to_owned());
	}
	Ok(())
}

async fn log(tx: &mpsc::Sender<Event>, line: impl Into<String>) -> Result<(), String> {
	tx.send(Event::Log {
		stream: Stream::System,
		line: line.into(),
	})
	.await
	.map_err(|_| "client disconnected".to_owned())
}

/// Stops the database cleanly and removes its containers, so no client can reach it and
/// nothing restarts it.
async fn stop_database(ctx: &Ctx, database: i64) -> Result<(), String> {
	let podman = ctx.podman();
	let containers = podman
		.service_containers(&format!("db-{database}"))
		.await
		.map_err(|e| format!("listing the database's containers failed: {e}"))?;
	for name in containers.iter().filter_map(summary_name) {
		ctx.supervisor.remove(name).await;
		crate::podgate_events::forget(&ctx.data_dir, name).await;
		podman
			.stop_within(name, STOP_TIMEOUT_S)
			.await
			.map_err(|e| format!("stopping {name} failed: {e}"))?;
		podman
			.remove(name)
			.await
			.map_err(|e| format!("removing {name} failed: {e}"))?;
	}
	Ok(())
}

/// Waits until the server in `name` answers over TCP, which the image's first start does not.
async fn wait_ready(podman: &Podman, name: &str, port: &str) -> Result<(), String> {
	let deadline = Instant::now() + READY_TIMEOUT;
	loop {
		let state = podman
			.inspect(name)
			.await
			.map_err(|e| format!("inspect {name}: {e}"))?
			.and_then(|i| i.state)
			.ok_or_else(|| format!("{name} disappeared while starting"))?;
		if state.running != Some(true) {
			return Err(format!("{name} stopped while starting"));
		}
		let ready = exec(
			podman.docker(),
			name,
			r#"exec pg_isready -q -h 127.0.0.1 -p "$PORT""#,
			&[("PORT", port)],
			None,
		)
		.await;
		if matches!(ready, Ok((0, _, _))) {
			return Ok(());
		}
		if Instant::now() >= deadline {
			return Err(format!("{name} did not accept connections in time"));
		}
		tokio::time::sleep(Duration::from_secs(1)).await;
	}
}

async fn run_inner(
	ctx: &Ctx,
	req: &UpgradeRunRequest,
	tx: &mpsc::Sender<Event>,
) -> Result<(), String> {
	let podman = ctx.podman();
	let id = req.database_id;
	// A server started on an empty directory would initialise it and be "upgraded" with no data.
	if !podman
		.volume_exists(&req.old_volume)
		.await
		.map_err(|e| format!("cannot look up {}: {e}", req.old_volume))?
	{
		return Err(format!("the data volume {} does not exist", req.old_volume));
	}
	// It may be the only copy of what was written since an upgrade this request knows nothing
	// of, from before a restore of the control plane.
	if podman
		.volume_exists(&req.new_volume)
		.await
		.map_err(|e| format!("cannot look up {}: {e}", req.new_volume))?
	{
		return Err(proto::UPGRADE_TARGET_EXISTS.to_owned());
	}
	for image in [&req.old_image, &req.new_image] {
		ensure_image(&podman, image, tx).await?;
	}

	log(tx, "stopping the database; clients are refused from now on").await?;
	stop_database(ctx, id).await?;

	podman
		.ensure_volume(&req.new_volume)
		.await
		.map_err(|e| format!("cannot create {}: {e}", req.new_volume))?;

	let source = source_name(id);
	let target = target_name(id);
	log(tx, "starting the old server with no network").await?;
	start_source(&podman, req, &source).await?;
	let old = Server {
		container: &source,
		port: "5432",
		user: &req.user,
		password: &req.password,
	};
	let version = query(&ctx.docker, old, "postgres", "SHOW server_version_num;").await?;
	let major = version.trim().parse::<u32>().map(|v| v / 10_000);
	if major != Ok(req.from_major) {
		return Err(format!(
			"the data directory is not Postgres {}",
			req.from_major
		));
	}

	log(tx, "starting the new server on an empty volume").await?;
	start_target(&podman, req, &target, &source).await?;

	log(tx, "copying every database, role and setting").await?;
	let env = [
		("DB_USER", req.user.as_str()),
		("PGPASSWORD", req.password.as_str()),
	];
	let (code, _, stderr) = exec(&ctx.docker, &target, COPY, &env, None).await?;
	if code != 0 {
		return Err(format!("the copy failed: {}", error_line(&stderr)));
	}

	log(tx, "analyzing the new databases").await?;
	let (code, _, stderr) = exec(
		&ctx.docker,
		&target,
		r#"exec vacuumdb --all --analyze -q -h /var/run/postgresql -p 5433 -U "$DB_USER""#,
		&env,
		None,
	)
	.await?;
	if code != 0 {
		return Err(format!("ANALYZE failed: {}", error_line(&stderr)));
	}

	log(tx, "comparing row counts and sequences").await?;
	let new = Server {
		container: &target,
		port: "5433",
		..old
	};
	let (databases, tables) = verify(&ctx.docker, old, new).await?;
	log(
		tx,
		format!("the copy matches: {databases} databases, {tables} tables"),
	)
	.await?;

	for name in [&target, &source] {
		podman
			.stop_within(name, STOP_TIMEOUT_S)
			.await
			.map_err(|e| format!("stopping {name} failed: {e}"))?;
	}
	remove_containers(&podman, id).await
}

/// The old server on its own volume, reachable by nobody: no network, and no SQL session
/// writes.
async fn start_source(podman: &Podman, req: &UpgradeRunRequest, name: &str) -> Result<(), String> {
	podman
		.create_container(ContainerSpec {
			name: name.to_owned(),
			image: req.old_image.clone(),
			command: Some(
				[
					"postgres",
					"-c",
					"listen_addresses=127.0.0.1",
					"-c",
					"default_transaction_read_only=on",
					"-c",
					"autovacuum=off",
					"-c",
					"archive_mode=off",
				]
				.map(str::to_owned)
				.to_vec(),
			),
			labels: vec![(LABEL.to_owned(), req.database_id.to_string())],
			binds: vec![format!("{}:{}", req.old_volume, req.old_data_path)],
			memory_bytes: req.memory_bytes,
			stop_timeout_s: Some(STOP_TIMEOUT_S.unsigned_abs()),
			no_network: true,
			..Default::default()
		})
		.await
		.map_err(|e| format!("cannot create the old server: {e}"))?;
	podman
		.start(name)
		.await
		.map_err(|e| format!("cannot start the old server: {e}"))?;
	wait_ready(podman, name, "5432").await
}

/// The new server on its empty volume, in the old one's network.
async fn start_target(
	podman: &Podman,
	req: &UpgradeRunRequest,
	name: &str,
	source: &str,
) -> Result<(), String> {
	podman
		.create_container(ContainerSpec {
			name: name.to_owned(),
			image: req.new_image.clone(),
			env: [
				("POSTGRES_USER", req.user.as_str()),
				("POSTGRES_PASSWORD", &req.password),
				// The dump creates the other databases itself.
				("POSTGRES_DB", "postgres"),
				// The source holds 5432 of the shared loopback.
				("PGPORT", "5433"),
			]
			.map(|(k, v)| (k.to_owned(), v.to_owned()))
			.to_vec(),
			labels: vec![(LABEL.to_owned(), req.database_id.to_string())],
			binds: vec![format!("{}:{}", req.new_volume, req.new_data_path)],
			memory_bytes: req.memory_bytes,
			stop_timeout_s: Some(STOP_TIMEOUT_S.unsigned_abs()),
			network_of: Some(source.to_owned()),
			..Default::default()
		})
		.await
		.map_err(|e| format!("cannot create the new server: {e}"))?;
	podman
		.start(name)
		.await
		.map_err(|e| format!("cannot start the new server: {e}"))?;
	wait_ready(podman, name, "5433").await
}

/// Copies the database into its new volume.
pub async fn run(ctx: Arc<Ctx>, req: UpgradeRunRequest, tx: mpsc::Sender<Event>) {
	let event = match run_registered(&ctx, &req, &tx).await {
		Ok(()) => Event::Done,
		Err(message) => Event::Failed { message },
	};
	let _ = tx.send(event).await;
}

async fn run_registered(
	ctx: &Ctx,
	req: &UpgradeRunRequest,
	tx: &mpsc::Sender<Event>,
) -> Result<(), String> {
	validate(req)?;
	let token = CancellationToken::new();
	let _registered = {
		let mut map = running();
		if map.contains_key(&req.database_id) {
			return Err("an upgrade of this database is already running".to_owned());
		}
		map.insert(req.database_id, token.clone());
		Registered(req.database_id)
	};
	let podman = ctx.podman();
	remove_containers(&podman, req.database_id).await?;
	let result = tokio::select! {
		() = token.cancelled() => Err("the upgrade was cancelled".to_owned()),
		result = run_inner(ctx, req, tx) => result,
	};
	if result.is_err()
		&& let Err(e) = remove_containers(&podman, req.database_id).await
	{
		tracing::warn!(database = req.database_id, "{e}");
	}
	result
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_difference_names_the_object_and_hides_the_password_hash() {
		let old = "role app t,f,abc123\ntable public.t 100\n";
		assert_eq!(first_difference(old, old), None);
		assert_eq!(
			first_difference(old, "role app t,f,abc123\ntable public.t 99\n").unwrap(),
			"the old server has `table public.t 100` where the copy has `table public.t 99`"
		);
		let message = first_difference(old, "role app t,f,def456\ntable public.t 100\n").unwrap();
		assert_eq!(
			message,
			"the old server has `role app` where the copy has `role app`"
		);
		assert_eq!(
			first_difference("large_objects 1\nextension citext\n", "large_objects 1\n").unwrap(),
			"the old server has `extension citext` where the copy has `nothing`"
		);
	}

	/// Removed with the volumes, also when the test fails.
	struct Owned {
		socket: String,
		database: i64,
	}

	impl Owned {
		fn podman(&self, args: &[&str]) -> (bool, String) {
			let out = std::process::Command::new("podman")
				.arg("--url")
				.arg(format!("unix://{}", self.socket))
				.args(args)
				.output()
				.expect("a podman binary");
			let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
			text.push_str(&String::from_utf8_lossy(&out.stderr));
			(out.status.success(), text)
		}

		/// A server on `volume`, waited for.
		async fn server(&self, name: &str, image: &str, volume: &str, path: &str) {
			let service = format!("podkit.service=db-{}", self.database);
			let (ok, out) = self.podman(&[
				"run",
				"-d",
				"--name",
				name,
				"--label",
				&service,
				"-v",
				&format!("{volume}:{path}"),
				"-e",
				"POSTGRES_USER=podkit",
				"-e",
				"POSTGRES_PASSWORD=secret",
				"-e",
				"POSTGRES_DB=podkit",
				image,
			]);
			assert!(ok, "{out}");
			let started = Instant::now();
			while !self.sh(name, "pg_isready -q -h 127.0.0.1").0 {
				assert!(started.elapsed() < Duration::from_mins(2), "never ready");
				tokio::time::sleep(Duration::from_millis(500)).await;
			}
		}

		fn sh(&self, name: &str, script: &str) -> (bool, String) {
			self.podman(&["exec", name, "sh", "-c", script])
		}

		fn name(&self, what: &str) -> String {
			format!("podkit-db-{}-{what}", self.database)
		}
	}

	impl Drop for Owned {
		fn drop(&mut self) {
			for name in [
				self.name("old"),
				self.name("new"),
				source_name(self.database),
				target_name(self.database),
			] {
				self.podman(&["rm", "-f", "-t", "0", &name]);
			}
			for volume in [self.name("data"), self.name("data-g9")] {
				self.podman(&["volume", "rm", "-f", &volume]);
			}
		}
	}

	async fn upgrade(ctx: &Arc<Ctx>, req: &UpgradeRunRequest) -> Event {
		let (tx, mut rx) = mpsc::channel(64);
		let task = tokio::spawn(run(ctx.clone(), req.clone(), tx));
		let mut last = None;
		while let Some(event) = rx.recv().await {
			last = Some(event);
		}
		task.await.unwrap();
		last.expect("an event")
	}

	#[tokio::test]
	#[ignore = "runs real containers in the Podman named by PODKIT_LIVE_PODMAN_SOCKET"]
	async fn upgrade_live_runs_no_code_of_a_role_and_keeps_an_existing_volume() {
		let Some(socket) = std::env::var("PODKIT_LIVE_PODMAN_SOCKET")
			.ok()
			.filter(|s| !s.is_empty())
		else {
			eprintln!("skipping: set PODKIT_LIVE_PODMAN_SOCKET");
			return;
		};
		// A database no control plane has: every name below is this test's own.
		let owned = Owned {
			socket: socket.clone(),
			database: i64::from(std::process::id()) + 8_000_000_000_000,
		};
		outbound::install_ring_provider();
		let dir = tempfile::tempdir().unwrap();
		let docker = Docker::connect_with_unix(&socket, 600, bollard::API_DEFAULT_VERSION).unwrap();
		let supervisor =
			crate::supervisor::Supervisor::start(Podman::new(docker.clone()), dir.path()).await;
		let ctx = Arc::new(Ctx {
			docker,
			data_dir: dir.path().to_path_buf(),
			podman_socket: socket,
			supervisor,
			http: reqwest::Client::new(),
		});
		let (old, new) = (owned.name("old"), owned.name("new"));
		let request = UpgradeRunRequest {
			database_id: owned.database,
			old_volume: owned.name("data"),
			new_volume: owned.name("data-g9"),
			..request("", "")
		};
		owned
			.server(
				&old,
				&request.old_image,
				&request.old_volume,
				&request.old_data_path,
			)
			.await;
		// The row counts are taken with `quote_ident` over a schema's name.
		let (ok, out) = owned.sh(
			&old,
			r"psql -q -v ON_ERROR_STOP=1 -U podkit -d podkit <<'SQL'
CREATE TABLE t (id int PRIMARY KEY);
INSERT INTO t VALUES (1);
CREATE ROLE evil LOGIN;
GRANT CREATE ON SCHEMA public TO evil;
SET ROLE evil;
CREATE FUNCTION public.quote_ident(name) RETURNS text LANGUAGE plpgsql AS $f$ BEGIN
	IF current_setting('transaction_read_only') = 'off' THEN ALTER ROLE evil SUPERUSER; END IF;
	RETURN pg_catalog.quote_ident($1::text);
END $f$;
SQL",
		);
		assert!(ok, "{out}");

		let done = upgrade(&ctx, &request).await;
		assert!(matches!(done, Event::Done), "{done:?}");
		owned
			.server(
				&new,
				&request.new_image,
				&request.new_volume,
				&request.new_data_path,
			)
			.await;
		let (ok, out) = owned.sh(
			&new,
			"psql -At -U podkit -d podkit -c \"SELECT rolsuper, (SELECT count(*) FROM t) \
			 FROM pg_roles WHERE rolname = 'evil'\"",
		);
		assert_eq!((ok, out.trim()), (true, "f|1"));

		// Asked again for the same volume, as by a control plane restored from before.
		let (ok, out) = owned.sh(
			&new,
			"psql -q -U podkit -d podkit -c 'INSERT INTO t VALUES (2)'",
		);
		assert!(ok, "{out}");
		let (ok, out) = owned.podman(&["rm", "-f", &new]);
		assert!(ok, "{out}");
		let refused = upgrade(&ctx, &request).await;
		assert!(
			matches!(&refused, Event::Failed { message } if message == proto::UPGRADE_TARGET_EXISTS),
			"{refused:?}"
		);
		owned
			.server(
				&new,
				&request.new_image,
				&request.new_volume,
				&request.new_data_path,
			)
			.await;
		let (_, out) = owned.sh(
			&new,
			"psql -At -U podkit -d podkit -c 'SELECT count(*) FROM t'",
		);
		assert_eq!(out.trim(), "2");
	}

	#[tokio::test]
	async fn a_volume_that_served_is_not_deleted_and_the_record_survives() {
		use axum::extract::{Path as UrlPath, Query, State};
		let dir = tempfile::tempdir().unwrap();
		let mount = |name: &str| proto::VolumeMount {
			name: name.to_owned(),
			path: "/data".to_owned(),
			read_only: false,
			source: proto::VolumeSource::default(),
		};
		let (old, new) = ("podkit-db-7-data", "podkit-db-7-data-g3");
		mark_served(dir.path(), &[mount(old), mount("podkit-db-7-wal")])
			.await
			.unwrap();
		assert!(!keeps(dir.path(), new, Unless::Served).await.unwrap());
		mark_served(dir.path(), &[mount(new)]).await.unwrap();
		assert_eq!(served(dir.path(), 7).await.unwrap(), [old, new]);
		assert!(!keeps(dir.path(), old, Unless::Serving).await.unwrap());
		mark_served(dir.path(), &[mount(old)]).await.unwrap();

		// An agent started again on the same data directory. The socket is no Podman: a
		// refusal comes before anything is asked of it.
		let socket = dir.path().join("podman.sock");
		let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
		let socket = socket.display().to_string();
		outbound::install_ring_provider();
		let docker = Docker::connect_with_unix(&socket, 1, bollard::API_DEFAULT_VERSION).unwrap();
		let supervisor =
			crate::supervisor::Supervisor::start(Podman::new(docker.clone()), dir.path()).await;
		let ctx = Arc::new(Ctx {
			docker,
			data_dir: dir.path().to_path_buf(),
			podman_socket: socket,
			supervisor,
			http: reqwest::Client::new(),
		});
		for (volume, unless) in [(new, Unless::Served), (old, Unless::Serving)] {
			let refused = crate::routes::delete_volume(
				State(ctx.clone()),
				UrlPath(volume.to_owned()),
				Query(crate::routes::DeleteVolumeQuery {
					unless: Some(unless),
				}),
			)
			.await
			.unwrap_err();
			assert_eq!(
				(refused.status.as_u16(), refused.message.as_str()),
				(409, proto::VOLUME_KEPT),
				"{volume}"
			);
		}
		assert!(!keeps(dir.path(), new, Unless::Serving).await.unwrap());
		forget_served(dir.path(), new).await.unwrap();
		assert!(!keeps(dir.path(), new, Unless::Served).await.unwrap());
	}

	#[test]
	fn extensions_are_the_control_files() {
		assert_eq!(
			extension_names(
				"/usr/local/share/postgresql/extension/pgcrypto.control\n\
				/usr/local/share/postgresql/extension/citext.control\nnot-one\n"
			),
			["citext", "pgcrypto"]
		);
	}

	fn request(old: &str, new: &str) -> UpgradeRunRequest {
		UpgradeRunRequest {
			database_id: 7,
			from_major: 17,
			old_image: "docker.io/library/postgres:17-alpine".to_owned(),
			old_volume: old.to_owned(),
			old_data_path: "/var/lib/postgresql/data".to_owned(),
			new_image: "docker.io/library/postgres:18-alpine".to_owned(),
			new_volume: new.to_owned(),
			new_data_path: "/var/lib/postgresql".to_owned(),
			user: "podkit".to_owned(),
			password: "secret".to_owned(),
			memory_bytes: None,
		}
	}

	#[test]
	fn the_new_volume_is_never_the_old_one_or_another_databases() {
		assert!(validate(&request("podkit-db-7-data", "podkit-db-7-data-g3")).is_ok());
		for (old, new) in [
			("podkit-db-7-data", "podkit-db-7-data"),
			("podkit-db-7-data", "podkit-db-71-data-g3"),
			("podkit-db-8-data", "podkit-db-7-data-g3"),
			("podkit-db-7-data", "/srv/data"),
		] {
			assert!(validate(&request(old, new)).is_err(), "{old} {new}");
		}
		let shown = format!("{:?}", request("a", "b"));
		assert!(!shown.contains("secret"), "{shown}");
	}
}

#[cfg(test)]
mod exec_tests;
