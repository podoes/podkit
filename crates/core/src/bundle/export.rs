//! Making a bundle: every dump and volume archive is taken to its server's disk first, so
//! what was stopped for it is running again before the first byte is downloaded, however
//! slow the download is. Then the whole bundle is encrypted as it streams out.

use std::collections::hash_map::Entry as Slot;
use std::collections::{BTreeMap, HashMap};
use std::io::{self, Write};
use std::time::Duration;

use bytes::Bytes;
use futures_util::{StreamExt, TryStreamExt};
use proto::{DumpRequest, Event, VolumeDumpRequest};
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio_util::io::{StreamReader, SyncIoBridge};

use super::data::{self, Place, Staged};
use super::format::{self, Data, DataRef, Entry, Manifest, Note, Seal};
use super::restart;
use crate::audit::{self, Diff, Target};
use crate::auth::permission::{Action, Resource, authorize};
use crate::databases::{self, DatabaseStatus};
use crate::error::{AppResult, ServerError};
use crate::iac::doc::{self, Doc, ProjectDoc};
use crate::iac::objects::{Key, Kind};
use crate::iac::service::authorize_reads;
use crate::iac::snapshot::{self, Lookup, Snapshot};
use crate::ids::{BackupId, ProjectId, ServerId, StackId, TeamId, UserId, VolumeBackupId};
use crate::projects::Project;
use crate::state::AppState;
use crate::{applications, deployments, scope, stacks, volume_backups};

/// A download that takes nothing for this long is given up, and its files removed.
const STALL: Duration = Duration::from_mins(15);
const CHUNK: usize = 64 * 1024;

pub struct Options {
	pub seal: Seal,
	/// Stop the project's applications and stacks while their data is read.
	pub stop: bool,
}

/// What was captured: the header of the bundle and the data files, in the manifest's order.
struct Captured {
	manifest: Manifest,
	toml: String,
	secrets: String,
	files: Staged,
}

/// A bundle of `project`, as the slug to name the file after and a stream of its bytes.
///
/// # Errors
/// `Forbidden` without read access to everything the project holds; `MissingScope` for a
/// token that may not reveal secrets; `ProjectNotFound`; a server or database that cannot
/// give its data.
pub async fn export(
	state: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	options: Options,
) -> AppResult<(String, mpsc::Receiver<io::Result<Bytes>>)> {
	crate::auth::tokens::require_reveal()?;
	authorize_reads(state, user, team).await?;
	// The bundle holds secret values and data: what revealing them takes, as for Quadlet.
	for resource in [
		Resource::EnvVar,
		// The git tokens and registry passwords of applications, which nothing else shows.
		Resource::Application,
		Resource::Database,
		Resource::Model,
		Resource::Stack,
		Resource::Volume,
	] {
		authorize(&state.db, user, team, Action::Update, resource).await?;
	}
	authorize(&state.db, user, team, Action::Read, Resource::Backup).await?;
	if options.stop {
		authorize(&state.db, user, team, Action::Update, Resource::Deployment).await?;
		authorize(&state.db, user, team, Action::Update, Resource::Stack).await?;
	}
	let project = scope::project(&state.db, team, project).await?;
	// Checked now, so a bad key is an error answer and not a broken download.
	if let Seal::Recipient(key) = &options.seal {
		format::parse_recipient(key).map_err(|e| ServerError::Validation(e.to_string()))?;
	}

	// A task of its own: a caller that goes away must not leave anything stopped.
	let stop = options.stop;
	let task = {
		let (state, project) = (state.clone(), project.clone());
		tokio::spawn(async move { capture(&state, user, team, &project, stop).await })
	};
	let captured = task.await.map_err(|e| {
		tracing::error!("bundle capture task failed: {e}");
		ServerError::Internal
	})??;

	audit::log(
		&state.db,
		user,
		team,
		"bundle.export",
		Target::new("project", project.id)
			.named(&project.slug)
			.in_project(project.id),
		Diff::new()
			.set("data", captured.manifest.data.len())
			.set("stop", stop)
			.secret("secrets"),
	)
	.await;

	let (tx, rx) = mpsc::channel(4);
	let runtime = Handle::current();
	let seal = options.seal;
	tokio::task::spawn_blocking(move || {
		let sink = Sink {
			tx: tx.clone(),
			runtime: runtime.clone(),
			buf: Vec::with_capacity(CHUNK),
		};
		if let Err(e) = write(&runtime, sink, &seal, captured) {
			tracing::warn!("bundle download failed: {e}");
			let _ = runtime.block_on(tx.send_timeout(Err(e), STALL));
		}
	});
	Ok((project.slug, rx))
}

/// Hands what is written to the response, waiting for a slow download up to [`STALL`].
struct Sink {
	tx: mpsc::Sender<io::Result<Bytes>>,
	runtime: Handle,
	buf: Vec<u8>,
}

impl Write for Sink {
	fn write(&mut self, data: &[u8]) -> io::Result<usize> {
		let n = data.len().min(CHUNK - self.buf.len());
		self.buf.extend_from_slice(&data[..n]);
		if self.buf.len() == CHUNK {
			self.flush()?;
		}
		Ok(n)
	}

	fn flush(&mut self) -> io::Result<()> {
		if self.buf.is_empty() {
			return Ok(());
		}
		let chunk = Bytes::from(std::mem::replace(&mut self.buf, Vec::with_capacity(CHUNK)));
		self.runtime
			.block_on(self.tx.send_timeout(Ok(chunk), STALL))
			.map_err(|_| io::Error::other("the download stopped"))
	}
}

fn write(runtime: &Handle, sink: Sink, seal: &Seal, captured: Captured) -> io::Result<()> {
	let Captured {
		manifest,
		toml,
		secrets,
		files,
	} = captured;
	let mut out = seal.wrap(sink).map_err(io::Error::other)?;
	let json = serde_json::to_vec(&manifest)?;
	format::append(&mut out, "bundle.json", json.len() as u64, &*json)?;
	format::append(&mut out, "podkit.toml", toml.len() as u64, toml.as_bytes())?;
	format::append(
		&mut out,
		"secrets.toml",
		secrets.len() as u64,
		secrets.as_bytes(),
	)?;
	for (i, ((client, path), data)) in files.0.iter().zip(&manifest.data).enumerate() {
		let stream = runtime
			.block_on(client.bundle_read(path))
			.map_err(io::Error::other)?;
		let reader = SyncIoBridge::new_with_handle(
			StreamReader::new(stream.map_err(io::Error::other).boxed()),
			runtime.clone(),
		);
		format::append(&mut out, &format!("data/{i}"), data.size, reader)?;
	}
	format::end(&mut out)?;
	out.finish()?.flush()
}

/// The data the `podkit.toml` of `doc` has a name for, and what has data that it cannot.
async fn items(
	state: &AppState,
	ids: &snapshot::Ids,
	doc: &ProjectDoc,
	left_out: &mut Vec<Note>,
) -> AppResult<Vec<DataRef>> {
	let mut items = Vec::new();
	for (slug, environment) in &doc.environments {
		for (name, volume) in &environment.volumes {
			if !volume.is_file() {
				items.push(DataRef::Volume {
					environment: slug.clone(),
					name: name.clone(),
				});
			}
		}
		for (name, app) in &environment.apps {
			for path in &app.volumes {
				items.push(DataRef::AppVolume {
					environment: slug.clone(),
					app: name.clone(),
					path: path.clone(),
				});
			}
		}
		for (name, database) in &environment.databases {
			if database.engine == "redis" {
				left_out.push(note(
					"database data",
					&format!("{slug}/{name}"),
					"podkit does not back up Redis: the database is made empty",
				));
			} else {
				items.push(DataRef::Database {
					environment: slug.clone(),
					name: name.clone(),
				});
			}
		}
		for name in environment.stacks.keys() {
			let Some(&id) = ids.objects.get(&Key::of(Kind::Stack, Some(slug), name)) else {
				continue;
			};
			if let Some(stack) = stacks::find_by_id(&state.db, StackId(id)).await? {
				for volume in volume_backups::subject::stack_volume_keys(state, &stack) {
					items.push(DataRef::StackVolume {
						environment: slug.clone(),
						stack: name.clone(),
						volume,
					});
				}
			}
		}
	}
	Ok(items)
}

fn note(what: &str, name: &str, reason: &str) -> Note {
	Note {
		what: what.to_owned(),
		name: name.to_owned(),
		reason: reason.to_owned(),
	}
}

/// Everything of the project that neither the `podkit.toml` nor the data carries.
async fn not_carried(state: &AppState, project: ProjectId, secrets: &str) -> AppResult<Vec<Note>> {
	// One row per thing: what it is, its name, and why it stays behind.
	const SQL: &str = "
		WITH apps AS (SELECT id, name, git_provider_id FROM applications WHERE project_id = $1),
		envs AS (SELECT id, slug FROM environments WHERE project_id = $1)
		SELECT 'path route', d.hostname || d.path_prefix, 'path routes are not in podkit.toml: add it again'
			FROM custom_domains d JOIN apps a ON a.id = d.application_id WHERE d.path_prefix <> ''
		UNION ALL SELECT 'git provider', a.name, 'connect the repository again: provider and webhooks stay here'
			FROM apps a WHERE a.git_provider_id IS NOT NULL
		UNION ALL SELECT 'database backup schedule', d.name, 'backup targets and schedules belong to this podkit'
			FROM databases d WHERE d.project_id = $1 AND d.backup_schedule IS NOT NULL
		UNION ALL SELECT 'volume backup schedule', p.label, 'backup targets and schedules belong to this podkit'
			FROM volume_backup_policies p
			WHERE p.schedule IS NOT NULL AND (
				p.volume_id IN (SELECT v.id FROM volumes v JOIN envs e ON e.id = v.environment_id)
				OR p.stack_id IN (SELECT id FROM stacks WHERE project_id = $1))
		UNION ALL SELECT 'volume', e.slug || '/' || v.label, 'it is a volume source or memory: the storage belongs to the server'
			FROM volumes v JOIN envs e ON e.id = v.environment_id
			WHERE v.source_id IS NOT NULL OR v.kind = 'tmpfs'
		UNION ALL SELECT 'external resource', e.slug || '/' || x.name, 'make it again there; variables keep their reference to it'
			FROM external_resources x JOIN envs e ON e.id = x.environment_id
		UNION ALL SELECT 'shared variable', s.key, 'set it again at its project or environment'
			FROM shared_env_vars s WHERE s.project_id = $1
		UNION ALL SELECT 'bucket', e.slug || '/' || b.name, 'buckets and their objects are not in a bundle: make it again there and copy them'
			FROM buckets b JOIN envs e ON e.id = b.environment_id
		UNION ALL SELECT 'tailnet exposure', a.name, 'the tailnet belongs to the team'
			FROM tailscale_exposures t JOIN apps a ON a.id = t.application_id";
	let rows: Vec<(String, String, String)> = sqlx::query_as(SQL)
		.bind(project)
		.fetch_all(&state.db)
		.await?;
	let mut notes: Vec<Note> = rows
		.iter()
		.map(|(what, name, reason)| note(what, name, reason))
		.collect();
	if secrets.contains("${{secret.") {
		notes.push(note(
			"secret provider",
			"${{secret.…}} references",
			"providers belong to the team: connect one with the same name there",
		));
	}
	notes.push(note(
		"settings outside podkit.toml",
		"replicas, health checks, canary, sleep, edge and access rules",
		"they start at their defaults",
	));
	Ok(notes)
}

/// Variables that hold the password of one of the project's databases. It is made anew on
/// import, so a copied connection string stops working.
async fn copied_passwords(
	state: &AppState,
	ids: &snapshot::Ids,
	snapshot_secrets: &BTreeMap<String, String>,
) -> AppResult<Vec<String>> {
	let mut warnings = Vec::new();
	for (key, &id) in &ids.objects {
		if key.kind != Kind::Database {
			continue;
		}
		let Some(database) = databases::find_by_id(&state.db, crate::ids::DatabaseId(id)).await?
		else {
			continue;
		};
		let password = databases::decrypt_credentials(&state.secrets, &database)
			.map_err(|e| {
				tracing::error!(database = id, "{e}");
				ServerError::Internal
			})?
			.password;
		for (name, value) in snapshot_secrets {
			if value.contains(&password) {
				warnings.push(format!(
					"{name} holds the password of database {}, which is made anew on import: use a reference instead of a copy",
					key.name
				));
			}
		}
	}
	Ok(warnings)
}

async fn capture(
	state: &AppState,
	user: UserId,
	team: TeamId,
	project: &Project,
	stop: bool,
) -> AppResult<Captured> {
	let lookup = Lookup::load(state, user, team).await?;
	let Snapshot { doc, secrets, ids } = snapshot::read(state, project, &lookup).await?;
	let secrets_toml = toml::to_string(&secrets.0).map_err(|e| {
		tracing::error!("cannot write the secrets file: {e}");
		ServerError::Internal
	})?;
	let mut left_out = not_carried(
		state,
		project.id,
		&secrets.0.values().cloned().collect::<Vec<_>>().join("\n"),
	)
	.await?;
	let mut warnings = copied_passwords(state, &ids, &secrets.0).await?;
	for environment in doc.environments.values() {
		for (name, _) in environment.apps.iter().filter(|(_, app)| app.upload) {
			warnings.push(format!(
				"the code of {name} was uploaded with `podkit up` and is not in the bundle: run `podkit up` for it after the import"
			));
		}
	}
	let items = items(state, &ids, &doc, &mut left_out).await?;

	// Every target and agent is found before anything is stopped.
	let mut plan = Vec::new();
	let mut clients = HashMap::new();
	for what in items {
		let target = data::resolve(state, &ids, &what).await?;
		if let Place::Database {
			status, container, ..
		} = &target.place
			&& (*status != DatabaseStatus::Running || container.is_none())
		{
			return Err(ServerError::Conflict(format!(
				"{} is not running, so it cannot be dumped: start it first",
				what.describe()
			)));
		}
		if let Slot::Vacant(slot) = clients.entry(target.server) {
			slot.insert(data::agent(state, team, target.server).await?);
		}
		plan.push((what, target));
	}

	let restart = if stop {
		stop_project(state, user, team, project.id).await?
	} else {
		if !plan.is_empty() {
			warnings.push(
				"data was read while the project ran, each piece at its own moment; use --stop for a consistent copy"
					.to_owned(),
			);
		}
		None
	};

	let (files, entries, failure) = take_all(plan, &clients, &mut left_out).await;
	// Started again whatever the reads did.
	let problems = match restart {
		Some(restart) => restart::finish(state, restart).await,
		None => None,
	};
	// A project that did not come back is what the caller must hear, not a download.
	if let Some(problems) = problems {
		return Err(ServerError::Conflict(format!(
			"{}{problems}. podkit keeps trying to start them; export again once they run",
			failure.map_or_else(
				|| "the export stopped the project: ".to_owned(),
				|f| format!("the export failed at {f}; and ")
			)
		)));
	}
	if let Some(failure) = failure {
		return Err(ServerError::Conflict(format!(
			"the export failed at {failure}"
		)));
	}

	let toml = {
		let mut file = Doc::new();
		file.projects.insert(project.slug.clone(), doc);
		doc::render(&file).map_err(|e| ServerError::Validation(e.to_string()))?
	};
	let manifest = Manifest {
		format: format::FORMAT.to_owned(),
		version: format::VERSION,
		bundle_id: random_id(),
		project: project.slug.clone(),
		toml: Entry::of(toml.as_bytes()),
		secrets: Entry::of(secrets_toml.as_bytes()),
		data: entries,
		left_out,
		warnings,
	};
	Ok(Captured {
		manifest,
		toml,
		secrets: secrets_toml,
		files,
	})
}

/// Takes every piece of data to its server's disk and measures it. Stops at the first
/// failure, which is returned so the caller can start what it stopped.
async fn take_all(
	plan: Vec<(DataRef, data::Target)>,
	clients: &HashMap<ServerId, crate::agents::AgentClient>,
	left_out: &mut Vec<Note>,
) -> (Staged, Vec<Data>, Option<String>) {
	let mut files = Staged::default();
	let mut entries = Vec::new();
	for (what, target) in plan {
		let client = clients[&target.server].clone();
		match take(&client, &target.place).await {
			Ok(path) => {
				files.0.push((client.clone(), path.clone()));
				match client.bundle_measure(&path).await {
					Ok(file) => entries.push(Data {
						what,
						size: file.size,
						sha256: file.sha256,
						raw_bytes: file.raw_bytes,
					}),
					Err(e) => {
						return (files, entries, Some(format!("{}: {e}", what.describe())));
					}
				}
			}
			// Never deployed, so there is nothing to copy.
			Err(message) if message.contains("is not available") && message.contains("404") => {
				left_out.push(note(
					"volume data",
					&what.describe(),
					"the volume does not exist on the server yet",
				));
			}
			Err(message) => {
				return (
					files,
					entries,
					Some(format!("{}: {message}", what.describe())),
				);
			}
		}
	}
	(files, entries, None)
}

/// Dumps a database or archives a volume on its server, and returns the file's path there.
async fn take(client: &crate::agents::AgentClient, place: &Place) -> Result<String, String> {
	match place {
		Place::Volume(volume) => {
			let request = VolumeDumpRequest {
				backup_id: VolumeBackupId::generate().0,
				volume: volume.clone(),
			};
			match data::outcome(client.dump_volume(&request).await).await? {
				Event::VolumeDumped { path, .. } => Ok(path),
				_ => Err("the agent finished the archive without a file".to_owned()),
			}
		}
		Place::Database {
			container, engine, ..
		} => {
			let request = DumpRequest {
				bundle: true,
				backup_id: BackupId::generate().0,
				container: container.clone().unwrap_or_default(),
				engine: *engine,
				access: None,
				age_recipient: None,
			};
			match data::finish(client, "/v1/backups/dump", &request).await? {
				Event::DumpWritten { path, .. } => Ok(path),
				_ => Err("the agent finished the dump without a file".to_owned()),
			}
		}
	}
}

/// Stops the running containers of the project's applications and stacks, written down first,
/// and returns the id they are started again by. When one does not stop, all are started.
async fn stop_project(
	state: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
) -> AppResult<Option<i64>> {
	let mut running: Vec<(ServerId, Vec<String>)> = Vec::new();
	let mut clients = HashMap::new();
	for environment in crate::environments::list_by_project(&state.db, project).await? {
		let mut found: Vec<(ServerId, Option<crate::ids::ApplicationId>, Vec<String>)> = Vec::new();
		for app in applications::list_by_environment(&state.db, environment.id).await? {
			if deployments::latest_running(&state.db, app.id)
				.await?
				.is_some()
			{
				found.push((app.server_id, Some(app.id), Vec::new()));
			}
		}
		for stack in stacks::list_by_environment(&state.db, environment.id).await? {
			let ids = stacks::list_services(&state.db, stack.id)
				.await?
				.into_iter()
				.filter(|s| s.status == stacks::ServiceStatus::Running)
				.filter_map(|s| s.container_id)
				.collect::<Vec<_>>();
			found.push((stack.server_id, None, ids));
		}
		for (server, app, mut ids) in found {
			if let Slot::Vacant(slot) = clients.entry(server) {
				let row = scope::resource_server(&state.db, team, server).await?;
				slot.insert(state.agents.client(state, &row).await?);
			}
			if let Some(app) = app
				&& let Some(live) = deployments::latest_running(&state.db, app).await?
			{
				ids = crate::moves::run::containers(&clients[&server], app, &live).await;
			}
			running.push((server, ids));
		}
	}

	let running: Vec<(ServerId, String)> = running
		.into_iter()
		.flat_map(|(server, ids)| ids.into_iter().map(move |id| (server, id)))
		.collect();
	if running.is_empty() {
		return Ok(None);
	}
	let restart = restart::record(state, user, team, project, &running).await?;
	for (server, id) in &running {
		if let Err(e) = clients[server]
			.stop_container_within(data::STOP_TIMEOUT, id)
			.await
		{
			let problems = restart::finish(state, restart).await;
			return Err(ServerError::Conflict(format!(
				"could not stop the project: {e}{}",
				problems.map(|p| format!("; and {p}")).unwrap_or_default()
			)));
		}
	}
	Ok(Some(restart))
}

fn random_id() -> String {
	let mut bytes = [0u8; 16];
	getrandom::fill(&mut bytes).expect("OS RNG unavailable");
	format::hex(&bytes)
}
