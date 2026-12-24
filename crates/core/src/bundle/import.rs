//! Making a project from a bundle. The plan reads the whole bundle and changes nothing.
//! Applying it stages every data file on the server it goes to and checks all of the bundle
//! before the first resource is made, then makes the resources, restores the data while the
//! applications are not running, and only then deploys them.
//!
//! `bundle_imports` remembers which bundle a project came from and what is restored, so
//! running the same import again finishes it without writing over what is there.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::time::Duration;

use axum::body::Body;
use bytes::Bytes;
use futures_util::StreamExt;
use proto::Event;
use proto::bundle::{RestoreStagedDatabase, RestoreStagedVolume};
use serde::{Deserialize, Serialize};
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio_util::io::{StreamReader, SyncIoBridge};

use super::data::{self, Place, Staged};
use super::format::{BundleError, Data, DataRef, Head, Key, Note, Reader};
use crate::agents::AgentClient;
use crate::audit::{self, Diff, Target};
use crate::auth::permission::{Action, Resource, authorize};
use crate::databases::DatabaseStatus;
use crate::error::{AppResult, ServerError};
use crate::iac::doc::{self, Doc, ProjectDoc};
use crate::iac::objects::Secrets;
use crate::iac::service::{self, Input, Outcome, authorize_reads};
use crate::iac::snapshot::{self, Lookup};
use crate::ids::{ProjectId, ServerId, TeamId, UserId};
use crate::state::AppState;
use crate::{applications, deployments, projects, scope, stacks};

/// How long a new database may take to start before its restore gives up.
const DATABASE_START: Duration = Duration::from_secs(600);
/// A database that runs may not accept connections yet; the restore is tried again.
const RESTORE_TRIES: u32 = 12;
const RESTORE_PAUSE: Duration = Duration::from_millis(if cfg!(test) { 10 } else { 5000 });

/// An upload that sends nothing for this long is given up.
const STALL: Duration = Duration::from_secs(15 * 60);

/// What the caller chooses.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Options {
	/// Server name in the bundle to server name in this team.
	pub servers: BTreeMap<String, String>,
	/// Deploy the applications and stacks once their data is in place.
	pub deploy: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
	/// The project is made.
	New,
	/// An import of this bundle stopped half way; the rest is done.
	Resume,
	/// This bundle is already imported; nothing happens.
	Done,
}

/// One data file of the bundle and what happens to it.
#[derive(Debug, Clone, Serialize)]
pub struct DataPlan {
	pub what: String,
	pub bytes: u64,
	/// What it unpacks to on the server.
	pub unpacked: u64,
	pub restored: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Plan {
	pub project: String,
	pub state: State,
	/// What is created or changed, as a plan of the `podkit.toml`.
	pub changes: Vec<crate::iac::plan::Change>,
	pub data: Vec<DataPlan>,
	/// The bundle's server names and where they go.
	pub servers: BTreeMap<String, String>,
	/// What is not carried over, and why.
	pub left_out: Vec<Note>,
	pub warnings: Vec<String>,
	/// Any of these stops an apply before it changes anything.
	pub issues: Vec<String>,
}

struct Prepared {
	plan: Plan,
	/// The project of the file, with servers mapped and taken host names removed.
	doc: ProjectDoc,
	secrets: Secrets,
	project: Option<ProjectId>,
	restored: BTreeSet<String>,
}

/// A bundle read to its end: what it holds, and the files staged for an apply.
struct Opened {
	head: Head,
	prepared: Prepared,
	staged: Vec<(usize, ServerId, Staged)>,
}

fn invalid(message: impl Into<String>) -> ServerError {
	ServerError::Validation(message.into())
}

fn key_of(what: &DataRef) -> String {
	serde_json::to_string(what).unwrap_or_default()
}

/// The plan of importing the bundle in `body` into `team`. Nothing changes.
///
/// # Errors
/// `Forbidden` without `create project`; `Validation` for a bundle that does not open or is
/// not whole.
pub async fn plan(
	state: &AppState,
	user: UserId,
	team: TeamId,
	body: Body,
	key: Key,
	options: Options,
) -> AppResult<Plan> {
	authorize_import(state, user, team).await?;
	let read = read(state, user, team, body, key, options, false).await?;
	Ok(read.prepared.plan)
}

async fn authorize_import(state: &AppState, user: UserId, team: TeamId) -> AppResult<()> {
	authorize_reads(state, user, team).await?;
	authorize(&state.db, user, team, Action::Create, Resource::Project).await
}

/// How an apply ended before it started, or the lines of its progress.
pub enum Applying {
	/// The plan has issues; nothing changed.
	Refused(Box<Plan>),
	/// [`Event::Log`] lines, then `Done` or `Failed`.
	Running(mpsc::Receiver<Event>),
}

/// Imports the bundle in `body`. The answer comes once all of it is read and checked; what
/// is made and restored then runs to its end even if the caller goes away.
///
/// # Errors
/// As [`plan`]; another import running in the team.
pub async fn apply(
	state: &AppState,
	user: UserId,
	team: TeamId,
	body: Body,
	key: Key,
	options: Options,
) -> AppResult<Applying> {
	authorize_import(state, user, team).await?;
	let deploy = options.deploy;
	let mut lock = state.db.begin().await?;
	let free: bool = sqlx::query_scalar(
		"SELECT pg_try_advisory_xact_lock(hashtextextended('bundle_import', $1))",
	)
	.bind(team.0)
	.fetch_one(&mut *lock)
	.await?;
	if !free {
		return Err(ServerError::Conflict(
			"another bundle is being imported into this team".to_owned(),
		));
	}
	let read = read(state, user, team, body, key, options, true).await?;
	if !read.prepared.plan.issues.is_empty() {
		return Ok(Applying::Refused(Box::new(read.prepared.plan)));
	}
	// Writing data is more than creating what holds it, and a resumed import creates nothing.
	if !read.staged.is_empty() {
		authorize(&state.db, user, team, Action::Update, Resource::Database).await?;
		authorize(&state.db, user, team, Action::Update, Resource::Volume).await?;
	}
	// Recorded here, while the request is at hand: what runs next has no caller to name.
	if read.prepared.plan.state != State::Done {
		audit::log(
			&state.db,
			user,
			team,
			"bundle.import",
			match read.prepared.project {
				Some(id) => Target::new("project", id).in_project(id),
				None => Target::none("project"),
			}
			.named(&read.prepared.plan.project),
			Diff::new()
				.set("data", read.head.manifest.data.len())
				.set("deploy", deploy)
				.secret("secrets"),
		)
		.await;
	}
	let (tx, rx) = mpsc::channel(64);
	let state = state.clone();
	tokio::spawn(async move {
		let work = run(&state, user, team, read, deploy, &tx);
		let event = match audit::quiet(work).await {
			Ok(()) => Event::Done,
			Err(e) => Event::Failed {
				message: format!("{e}. Run the same import again to finish it."),
			},
		};
		drop(lock);
		let _ = tx.send(event).await;
	});
	Ok(Applying::Running(rx))
}

enum ChunkError {
	Bundle(BundleError),
	/// The agent stopped taking the file.
	Agent,
}

impl From<BundleError> for ChunkError {
	fn from(e: BundleError) -> Self {
		Self::Bundle(e)
	}
}

/// Streams entry `name` to the agent of `server` and checks what arrived.
fn stage<R: io::Read>(
	runtime: &Handle,
	reader: &mut Reader<R>,
	name: &str,
	data: &Data,
	client: AgentClient,
) -> AppResult<Staged> {
	let (tx, rx) = mpsc::channel::<Result<Bytes, ServerError>>(8);
	let upload = {
		let (client, size, raw) = (client.clone(), data.size, data.raw_bytes);
		let body = futures_util::stream::unfold(rx, |mut rx| async move {
			rx.recv().await.map(|item| (item, rx))
		})
		.boxed();
		let token = crate::ids::BackupId::generate().0.to_string();
		runtime.spawn(async move { client.bundle_write(&token, size, raw, body).await })
	};
	let sent = reader.entry(name, (data.size, &data.sha256), |chunk| {
		tx.blocking_send(Ok(Bytes::copy_from_slice(chunk)))
			.map_err(|_| ChunkError::Agent)
	});
	if let Err(ChunkError::Bundle(_)) = &sent {
		// The agent must not take what arrived for the whole file.
		let _ = tx.blocking_send(Err(ServerError::AgentUnavailable));
	}
	drop(tx);
	let uploaded = runtime.block_on(upload).map_err(|e| {
		tracing::error!("staging task failed: {e}");
		ServerError::Internal
	})?;
	let mut staged = Staged::default();
	if let Ok(file) = &uploaded {
		staged.0.push((client, file.path.clone()));
	}
	if let Err(ChunkError::Bundle(e)) = sent {
		return Err(invalid(e.to_string()));
	}
	let file = uploaded.map_err(|e| invalid(format!("{}: {e}", data.what.describe())))?;
	if file.sha256 != data.sha256 || file.size != data.size || file.raw_bytes != data.raw_bytes {
		return Err(invalid(format!(
			"{} is not what the bundle says it is",
			data.what.describe()
		)));
	}
	Ok(staged)
}

/// Reads the whole bundle: its head, the plan it makes here, then every data file, each
/// checked, and with `keep` staged where an apply needs it.
async fn read(
	state: &AppState,
	user: UserId,
	team: TeamId,
	body: Body,
	key: Key,
	options: Options,
	keep: bool,
) -> AppResult<Opened> {
	let runtime = Handle::current();
	let state = state.clone();
	let stream = futures_util::stream::unfold(Some(body.into_data_stream()), |body| async move {
		let mut body = body?;
		match tokio::time::timeout(STALL, body.next()).await {
			Ok(chunk) => chunk.map(|c| (c.map_err(io::Error::other), Some(body))),
			Err(_) => Some((Err(io::Error::other("the upload stalled")), None)),
		}
	});
	let input = SyncIoBridge::new(StreamReader::new(Box::pin(stream)));
	tokio::task::spawn_blocking(move || {
		let refused = |e: BundleError| invalid(e.to_string());
		let mut reader = Reader::open(input, &key).map_err(refused)?;
		let head = reader.head().map_err(refused)?;
		let prepared = runtime.block_on(prepare(&state, user, team, &head, &options))?;
		let keep = keep && prepared.plan.issues.is_empty();
		let mut staged = Vec::new();
		for (i, data) in head.manifest.data.iter().enumerate() {
			let name = format!("data/{i}");
			let restored = prepared.restored.contains(&key_of(&data.what));
			if keep && !restored && prepared.plan.state != State::Done {
				let server =
					runtime.block_on(server_of(&state, user, team, &prepared.doc, &data.what))?;
				let client = runtime.block_on(data::agent(&state, team, server))?;
				staged.push((
					i,
					server,
					stage(&runtime, &mut reader, &name, data, client)?,
				));
			} else {
				reader
					.entry(&name, (data.size, &data.sha256), |_| {
						Ok::<_, BundleError>(())
					})
					.map_err(refused)?;
			}
		}
		reader.finish().map_err(refused)?;
		Ok::<_, ServerError>(Opened {
			head,
			prepared,
			staged,
		})
	})
	.await
	.map_err(|e| {
		tracing::error!("bundle reading task failed: {e}");
		ServerError::Internal
	})?
}

/// The server name `what` is on in `doc`, or `None` when the file has no such data.
fn placed_on<'d>(doc: &'d ProjectDoc, what: &DataRef) -> Option<&'d str> {
	match what {
		DataRef::Volume { environment, name } => {
			let volume = doc.environments.get(environment)?.volumes.get(name)?;
			volume.server.as_deref().filter(|_| !volume.is_file())
		}
		DataRef::AppVolume {
			environment,
			app,
			path,
		} => {
			let app = doc.environments.get(environment)?.apps.get(app)?;
			app.volumes.contains(path).then_some(app.server.as_str())
		}
		DataRef::Database { environment, name } => doc
			.environments
			.get(environment)?
			.databases
			.get(name)
			.map(|d| d.server.as_str()),
		// The name becomes part of a Podman volume's.
		DataRef::StackVolume {
			environment,
			stack,
			volume,
		} => doc
			.environments
			.get(environment)?
			.stacks
			.get(stack)
			.filter(|_| crate::volume_backups::subject::valid_volume_key(volume))
			.map(|s| s.server.as_str()),
	}
}

async fn server_of(
	state: &AppState,
	user: UserId,
	team: TeamId,
	doc: &ProjectDoc,
	what: &DataRef,
) -> AppResult<ServerId> {
	let name = placed_on(doc, what).ok_or_else(|| invalid("the data has no server"))?;
	Lookup::load(state, user, team)
		.await?
		.servers
		.get(name)
		.copied()
		.ok_or_else(|| invalid(format!("no server named \"{name}\" in this team")))
}

/// Every server field of the file.
fn server_fields(doc: &mut ProjectDoc) -> Vec<&mut String> {
	let mut fields = Vec::new();
	for environment in doc.environments.values_mut() {
		fields.extend(
			environment
				.volumes
				.values_mut()
				.filter_map(|v| v.server.as_mut()),
		);
		fields.extend(environment.apps.values_mut().map(|a| &mut a.server));
		fields.extend(environment.databases.values_mut().map(|d| &mut d.server));
		fields.extend(environment.stacks.values_mut().map(|s| &mut s.server));
		fields.extend(environment.models.values_mut().map(|m| &mut m.server));
		fields.extend(
			environment
				.cron
				.values_mut()
				.filter_map(|c| c.server.as_mut()),
		);
	}
	fields.extend(doc.networks.iter_mut().map(|n| &mut n.server));
	fields
}

/// Puts every resource on the server its name is mapped to; an unmapped one is an issue.
fn map_servers(
	doc: &mut ProjectDoc,
	map: &BTreeMap<String, String>,
	here: &BTreeMap<String, ServerId>,
	issues: &mut Vec<String>,
) -> BTreeMap<String, String> {
	let mut used = BTreeMap::new();
	let mut unmapped = BTreeSet::new();
	let choices = here.keys().cloned().collect::<Vec<_>>().join(", ");
	for field in server_fields(doc) {
		match map.get(field.as_str()) {
			Some(to) if here.contains_key(to) => {
				used.insert(field.clone(), to.clone());
				field.clone_from(to);
			}
			Some(to) => {
				unmapped.insert(format!(
					"this team has no server \"{to}\" (it has: {choices})"
				));
			}
			None => {
				unmapped.insert(format!(
					"server \"{field}\" is not mapped: add --map-server {field}=<one of: {choices}>"
				));
			}
		}
	}
	issues.extend(unmapped);
	used
}

fn taken_note(what: &str, host: &str) -> Note {
	Note {
		what: what.to_owned(),
		name: host.to_owned(),
		reason: "another project here serves this host name".to_owned(),
	}
}

async fn host_taken(state: &AppState, host: &str, project: Option<ProjectId>) -> AppResult<bool> {
	Ok(sqlx::query_scalar(
		"SELECT EXISTS (
			SELECT 1 FROM custom_domains d JOIN applications a ON a.id = d.application_id
				WHERE LOWER(d.hostname) = LOWER($1) AND a.project_id IS DISTINCT FROM $2
			UNION ALL
			SELECT 1 FROM stack_services s JOIN stacks st ON st.id = s.stack_id
				WHERE LOWER(s.domain) = LOWER($1) AND st.project_id IS DISTINCT FROM $2)",
	)
	.bind(host)
	.bind(project)
	.fetch_one(&state.db)
	.await?)
}

/// Removes the host names another project serves, and says so.
async fn strip_taken_hosts(
	state: &AppState,
	doc: &mut ProjectDoc,
	project: Option<ProjectId>,
	left_out: &mut Vec<Note>,
) -> AppResult<()> {
	for environment in doc.environments.values_mut() {
		for app in environment.apps.values_mut() {
			let mut free = Vec::new();
			for host in std::mem::take(&mut app.domains) {
				if host_taken(state, &host, project).await? {
					left_out.push(taken_note("domain", &host));
				} else {
					free.push(host);
				}
			}
			app.domains = free;
		}
		for stack in environment.stacks.values_mut() {
			let mut taken = Vec::new();
			for (service, domain) in &stack.domains {
				if host_taken(state, &domain.host, project).await? {
					left_out.push(taken_note("domain", &domain.host));
					taken.push(service.clone());
				}
			}
			for service in taken {
				stack.domains.remove(&service);
			}
		}
	}
	Ok(())
}

fn input(slug: &str, doc: ProjectDoc, secrets: Secrets, prune: bool) -> AppResult<Input> {
	let mut file = Doc::new();
	file.projects.insert(slug.to_owned(), doc);
	Ok(Input {
		text: doc::render(&file).map_err(|e| invalid(e.to_string()))?,
		secrets,
		prune,
		deploy: false,
	})
}

/// The file with every scheduled task paused: nothing may run before its data is there.
fn held(doc: &ProjectDoc) -> ProjectDoc {
	let mut doc = doc.clone();
	for environment in doc.environments.values_mut() {
		for task in environment.cron.values_mut() {
			task.enabled = Some(false);
		}
	}
	doc
}

#[allow(
	clippy::too_many_lines,
	reason = "one check after the other, in the order shown"
)]
async fn prepare(
	state: &AppState,
	user: UserId,
	team: TeamId,
	head: &Head,
	options: &Options,
) -> AppResult<Prepared> {
	let manifest = &head.manifest;
	let slug = manifest.project.clone();
	let file = doc::parse(&head.toml).map_err(|e| invalid(e.to_string()))?;
	let mut projects_of = file.projects.into_iter();
	let (Some((named, mut doc)), None) = (projects_of.next(), projects_of.next()) else {
		return Err(invalid("a bundle holds exactly one project"));
	};
	if named != slug || !crate::validate::slug(&slug) {
		return Err(invalid(
			"the bundle's manifest and podkit.toml disagree on the project",
		));
	}
	let secrets = Secrets::parse(&head.secrets).map_err(invalid)?;
	if let Some(stray) = manifest
		.data
		.iter()
		.find(|d| placed_on(&doc, &d.what).is_none())
	{
		return Err(invalid(format!(
			"the bundle holds {}, which its podkit.toml does not describe",
			stray.what.describe()
		)));
	}

	let lookup = Lookup::load(state, user, team).await?;
	let mut issues = Vec::new();
	let mut left_out = manifest.left_out.clone();
	let servers = map_servers(&mut doc, &options.servers, &lookup.servers, &mut issues);

	let existing = projects::list_by_team(&state.db, team)
		.await?
		.into_iter()
		.find(|p| p.project.slug == slug)
		.map(|p| p.project.id);
	let mut plan_state = State::New;
	let mut restored = BTreeSet::new();
	if let Some(project) = existing {
		let record: Option<(String, Vec<String>, bool)> = sqlx::query_as(
			"SELECT bundle_id, restored, completed_at IS NOT NULL FROM bundle_imports
			WHERE project_id = $1",
		)
		.bind(project)
		.fetch_optional(&state.db)
		.await?;
		match record {
			Some((bundle, done, completed)) if bundle == manifest.bundle_id => {
				plan_state = if completed {
					State::Done
				} else {
					State::Resume
				};
				restored = done.into_iter().collect();
			}
			_ => issues.push(format!(
				"a project \"{slug}\" already exists here with other content; importing never writes into it"
			)),
		}
	}
	let ours = existing.filter(|_| plan_state != State::New);
	strip_taken_hosts(state, &mut doc, ours, &mut left_out).await?;

	// An application's public name is unique on its server.
	for environment in doc.environments.values() {
		for app in environment.apps.values() {
			let Some(&server) = lookup.servers.get(&app.server) else {
				continue;
			};
			let taken: bool = sqlx::query_scalar(
				"SELECT EXISTS (SELECT 1 FROM applications
				WHERE server_id = $1 AND slug = $2 AND project_id IS DISTINCT FROM $3)",
			)
			.bind(server)
			.bind(&app.slug)
			.bind(ours)
			.fetch_one(&state.db)
			.await?;
			if taken {
				issues.push(format!(
					"the application name \"{}\" is taken on server \"{}\"",
					app.slug, app.server
				));
			}
		}
	}

	let mut changes = Vec::new();
	if issues.is_empty() && plan_state != State::Done {
		let wanted = input(&slug, held(&doc), secrets.clone(), false)?;
		let iac = if let Some(project) = ours {
			service::plan(state, user, team, project, &wanted).await?
		} else {
			service::import_plan(state, user, team, &wanted)
				.await?
				.pop()
				.ok_or_else(|| invalid("a bundle holds exactly one project"))?
				.plan
		};
		issues.extend(
			iac.issues
				.iter()
				.map(|i| format!("{}: {}", i.path, i.message)),
		);
		changes = iac.changes;
	}

	let mut checked = std::collections::HashSet::new();
	for data in &manifest.data {
		if plan_state == State::Done || restored.contains(&key_of(&data.what)) {
			continue;
		}
		let Some(&server) = placed_on(&doc, &data.what).and_then(|n| lookup.servers.get(n)) else {
			continue;
		};
		if checked.insert(server)
			&& let Err(e) = data::agent(state, team, server).await
		{
			issues.push(e.to_string());
		}
	}
	if let Some(project) = ours.filter(|_| plan_state == State::Resume)
		&& manifest
			.data
			.iter()
			.any(|d| !restored.contains(&key_of(&d.what)))
		&& has_run(state, project).await?
	{
		issues.push(
			"something in the project has been deployed since the import stopped, and data is still to restore: restoring would write over it. Delete the project and import again"
				.to_owned(),
		);
	}

	let data = manifest
		.data
		.iter()
		.map(|d| DataPlan {
			what: d.what.describe(),
			bytes: d.size,
			unpacked: d.raw_bytes,
			restored: plan_state == State::Done || restored.contains(&key_of(&d.what)),
		})
		.collect();
	Ok(Prepared {
		plan: Plan {
			project: slug,
			state: plan_state,
			changes,
			data,
			servers,
			left_out,
			warnings: manifest.warnings.clone(),
			issues,
		},
		doc,
		secrets,
		project: ours,
		restored,
	})
}

/// Whether any application or stack of the project has been started. An import deploys only
/// once all data is restored, so before that it was someone else.
async fn has_run(state: &AppState, project: ProjectId) -> AppResult<bool> {
	Ok(sqlx::query_scalar(
		"SELECT EXISTS (
			SELECT 1 FROM deployments d JOIN applications a ON a.id = d.application_id
				WHERE a.project_id = $1
			UNION ALL
			SELECT 1 FROM stack_services s JOIN stacks st ON st.id = s.stack_id
				WHERE st.project_id = $1 AND s.container_id IS NOT NULL)",
	)
	.bind(project)
	.fetch_one(&state.db)
	.await?)
}

async fn say(tx: &mpsc::Sender<Event>, line: impl Into<String>) {
	// A caller that went away misses the lines; the import goes on.
	let _ = tx.try_send(Event::Log {
		stream: proto::Stream::System,
		line: line.into(),
	});
}

async fn apply_file(
	state: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	wanted: &Input,
) -> AppResult<()> {
	match service::apply(state, user, team, project, wanted).await? {
		Outcome::Refused(plan) => Err(invalid(
			plan.issues
				.iter()
				.map(|i| format!("{}: {}", i.path, i.message))
				.collect::<Vec<_>>()
				.join("; "),
		)),
		Outcome::Done(done) => match done.report.failed {
			Some(failed) => Err(invalid(format!(
				"making {} {} failed: {}",
				failed.kind.as_str(),
				failed.name,
				failed.message
			))),
			None => Ok(()),
		},
	}
}

async fn run(
	state: &AppState,
	user: UserId,
	team: TeamId,
	read: Opened,
	deploy: bool,
	tx: &mpsc::Sender<Event>,
) -> AppResult<()> {
	let Opened {
		head,
		prepared,
		staged,
	} = read;
	if prepared.plan.state == State::Done {
		say(tx, "this bundle is already imported; nothing to do").await;
		return Ok(());
	}
	let slug = prepared.plan.project.clone();
	let fresh = prepared.project.is_none();
	let project = if let Some(project) = prepared.project {
		project
	} else {
		let made = projects::service::create(&state.db, user, team, &slug, &slug).await?;
		sqlx::query("INSERT INTO bundle_imports (project_id, bundle_id) VALUES ($1, $2)")
			.bind(made.id)
			.bind(&head.manifest.bundle_id)
			.execute(&state.db)
			.await?;
		made.id
	};

	say(tx, format!("making the resources of {slug}")).await;
	let wanted = input(&slug, held(&prepared.doc), prepared.secrets.clone(), fresh)?;
	apply_file(state, user, team, project, &wanted).await?;

	let row = scope::project(&state.db, team, project).await?;
	let lookup = Lookup::load(state, user, team).await?;
	for (index, server, staged) in staged {
		let data = &head.manifest.data[index];
		let ids = snapshot::read(state, &row, &lookup).await?.ids;
		let target = data::resolve(state, &ids, &data.what).await?;
		if target.server != server {
			return Err(invalid(format!(
				"{} moved to another server since the import began",
				data.what.describe()
			)));
		}
		let Some((client, path)) = staged.0.first().cloned() else {
			continue;
		};
		say(tx, format!("restoring {}", data.what.describe())).await;
		restore(state, &client, &path, &ids, data, target.place).await?;
		sqlx::query(
			"UPDATE bundle_imports SET restored = array_append(restored, $2) WHERE project_id = $1",
		)
		.bind(project)
		.bind(key_of(&data.what))
		.execute(&state.db)
		.await?;
	}

	// Everything is in place: the scheduled tasks may run.
	let wanted = input(&slug, prepared.doc.clone(), prepared.secrets.clone(), false)?;
	apply_file(state, user, team, project, &wanted).await?;
	if deploy {
		start_project(state, user, team, project, tx).await?;
	}
	sqlx::query("UPDATE bundle_imports SET completed_at = NOW() WHERE project_id = $1")
		.bind(project)
		.execute(&state.db)
		.await?;
	Ok(())
}

async fn restore(
	state: &AppState,
	client: &AgentClient,
	path: &str,
	ids: &snapshot::Ids,
	data: &Data,
	place: Place,
) -> AppResult<()> {
	let failed =
		|message: String| invalid(format!("restoring {}: {message}", data.what.describe()));
	match place {
		Place::Volume(volume) => {
			let request = RestoreStagedVolume {
				volume,
				path: path.to_owned(),
			};
			data::finish(client, "/v1/bundle/restore-volume", &request)
				.await
				.map_err(failed)?;
		}
		Place::Database { .. } => {
			let deadline = tokio::time::Instant::now() + DATABASE_START;
			let (container, engine) = loop {
				match data::resolve(state, ids, &data.what).await?.place {
					Place::Database {
						container: Some(container),
						engine,
						status: DatabaseStatus::Running,
						..
					} => break (container, engine),
					Place::Database {
						status: DatabaseStatus::Failed,
						..
					} => return Err(failed("the database did not start".to_owned())),
					_ if tokio::time::Instant::now() > deadline => {
						return Err(failed("the database did not start in time".to_owned()));
					}
					_ => tokio::time::sleep(Duration::from_secs(1)).await,
				}
			};
			let request = RestoreStagedDatabase {
				container,
				engine,
				path: path.to_owned(),
			};
			let mut tries = 1;
			while let Err(message) =
				data::finish(client, "/v1/bundle/restore-database", &request).await
			{
				if tries == RESTORE_TRIES {
					return Err(failed(message));
				}
				tries += 1;
				tokio::time::sleep(RESTORE_PAUSE).await;
			}
		}
	}
	Ok(())
}

/// Deploys the applications and stacks that have never run.
async fn start_project(
	state: &AppState,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	tx: &mpsc::Sender<Event>,
) -> AppResult<()> {
	for environment in crate::environments::list_by_project(&state.db, project).await? {
		for app in applications::list_by_environment(&state.db, environment.id).await? {
			let ran: bool = sqlx::query_scalar(
				"SELECT EXISTS (SELECT 1 FROM deployments WHERE application_id = $1)",
			)
			.bind(app.id)
			.fetch_one(&state.db)
			.await?;
			if !ran {
				say(tx, format!("deploying {}", app.name)).await;
				deployments::service::deploy(state, user, team, project, app.id).await?;
			}
		}
		for stack in stacks::list_by_environment(&state.db, environment.id).await? {
			let never = stacks::list_services(&state.db, stack.id)
				.await?
				.iter()
				.all(|s| s.container_id.is_none());
			if never {
				say(tx, format!("deploying {}", stack.name)).await;
				stacks::service::deploy(state, user, team, project, stack.id).await?;
			}
		}
	}
	Ok(())
}
