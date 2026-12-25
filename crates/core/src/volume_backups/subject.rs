//! Which volume a backup is about: a data volume or a stack's, resolved inside the
//! caller's team so another team's volume is simply not found.

use sqlx::PgPool;

use crate::error::{AppResult, ServerError};
use crate::ids::{ApplicationId, ProjectId, ServerId, StackId, TeamId, VolumeId};
use crate::jobs::LockKey;
use crate::stacks::compose::{self, Inputs};
use crate::stacks::{self, Stack, translate};
use crate::state::AppState;
use crate::volumes::{self, VolumeKind};
use crate::{scope, volumes::Volume};

/// The volume a request names. A data volume is a row, named through an application that
/// mounts it or on its own; a stack volume is a name in its compose file.
#[derive(Debug, Clone)]
pub enum Vol {
	App {
		app: ApplicationId,
		volume: VolumeId,
	},
	Volume(VolumeId),
	Stack {
		stack: StackId,
		/// The volume's name in the compose file.
		key: String,
	},
}

/// Who runs on the volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
	/// Every application that mounts the data volume.
	Volume(VolumeId),
	Stack(StackId),
}

/// A resolved volume.
#[derive(Debug, Clone)]
pub struct Subject {
	pub owner: Owner,
	pub project: ProjectId,
	pub server: ServerId,
	/// Name of the mounting applications or the stack, for messages.
	pub owner_name: String,
	/// Podman name of the volume.
	pub volume_name: String,
	/// Mount path or volume name (data volume) or compose name (stack).
	pub label: String,
	pub volume_id: Option<VolumeId>,
	pub stack_id: Option<StackId>,
	/// The application the volume was named through.
	pub app: Option<ApplicationId>,
}

impl Subject {
	/// The job lock key that serializes work on the same owner. The job claim treats a
	/// volume's key as holding the key of every application that mounts it, so a stop-mode
	/// copy and a deploy of any mounter never run together.
	#[must_use]
	pub fn lock_key(&self) -> LockKey {
		match self.owner {
			Owner::Volume(id) => LockKey::Volume(id),
			Owner::Stack(id) => LockKey::Stack(id),
		}
	}

	async fn volume(
		db: &PgPool,
		project: ProjectId,
		volume: Volume,
		through: Option<(ApplicationId, String)>,
	) -> AppResult<Self> {
		// Only a Podman volume has something to back up: the storage behind a volume source is
		// the administrator's.
		let server = volume
			.server_id
			.filter(|_| volume.source_id.is_none())
			.ok_or(ServerError::VolumeNotFound)?;
		let mounters: Vec<String> = volumes::mounts_of(db, &[volume.id])
			.await?
			.into_iter()
			.map(|m| m.application)
			.collect();
		let owner_name = if mounters.is_empty() {
			volume.label.clone()
		} else {
			mounters.join(", ")
		};
		let (app, label) = match through {
			Some((app, path)) => (Some(app), path),
			None => (None, volume.label.clone()),
		};
		Ok(Self {
			owner: Owner::Volume(volume.id),
			project,
			server,
			owner_name,
			volume_name: volume.name,
			label,
			volume_id: Some(volume.id),
			stack_id: None,
			app,
		})
	}

	fn stack(stack: &Stack, key: &str) -> Self {
		Self {
			owner: Owner::Stack(stack.id),
			project: stack.project_id,
			server: stack.server_id,
			owner_name: stack.name.clone(),
			volume_name: translate::volume_name(stack.id.0, key),
			label: key.to_owned(),
			volume_id: None,
			stack_id: Some(stack.id),
			app: None,
		}
	}
}

/// The compose names of the volumes a stack uses; none when its file no longer
/// resolves.
#[must_use]
pub fn stack_volume_keys(state: &AppState, stack: &Stack) -> Vec<String> {
	let env = stacks::decrypt_env(&state.secrets, stack).unwrap_or_default();
	let files = stacks::decrypt_files(&state.secrets, stack).unwrap_or_default();
	compose::parse_untrusted(
		&stack.compose_yaml,
		&Inputs {
			env: &env,
			files: &files,
		},
	)
	.map(|c| c.volumes.into_iter().collect())
	.unwrap_or_default()
}

/// Every data volume an application mounts, each resolved.
///
/// # Errors
/// The application is not in the team's project.
pub async fn of_application(
	db: &PgPool,
	team: TeamId,
	project: ProjectId,
	app: ApplicationId,
) -> AppResult<Vec<Subject>> {
	let app = scope::application(db, team, project, app).await?;
	let mut out = Vec::new();
	for mount in volumes::mounts_of_app(db, app.id).await? {
		if mount.kind != VolumeKind::Data || mount.source_id.is_some() {
			continue;
		}
		if let Some(volume) = volumes::find(db, mount.id).await? {
			out.push(
				Subject::volume(db, app.project_id, volume, Some((app.id, mount.mount_path)))
					.await?,
			);
		}
	}
	Ok(out)
}

/// Every volume of a stack's compose file, each resolved.
///
/// # Errors
/// The stack is not in the team's project.
pub async fn of_stack(
	state: &AppState,
	team: TeamId,
	project: ProjectId,
	stack: StackId,
) -> AppResult<Vec<Subject>> {
	let stack = scope::stack(&state.db, team, project, stack).await?;
	Ok(stack_volume_keys(state, &stack)
		.iter()
		.map(|key| Subject::stack(&stack, key))
		.collect())
}

/// One volume, in the team's project.
///
/// # Errors
/// Not found: the owner is not in the team's project, or has no such volume.
pub async fn resolve(
	state: &AppState,
	team: TeamId,
	project: ProjectId,
	vol: &Vol,
) -> AppResult<Subject> {
	match vol {
		Vol::App { app, volume } => {
			let app = scope::application(&state.db, team, project, *app).await?;
			let mount = volumes::mounts_of_app(&state.db, app.id)
				.await?
				.into_iter()
				.find(|m| m.id == *volume)
				.ok_or(ServerError::VolumeNotFound)?;
			let volume = volumes::find(&state.db, mount.id)
				.await?
				.ok_or(ServerError::VolumeNotFound)?;
			Subject::volume(
				&state.db,
				app.project_id,
				volume,
				Some((app.id, mount.mount_path)),
			)
			.await
		}
		Vol::Volume(id) => {
			let volume = volumes::service::scoped(&state.db, team, project, *id).await?;
			Subject::volume(&state.db, project, volume, None).await
		}
		Vol::Stack { stack, key } => {
			let stack = scope::stack(&state.db, team, project, *stack).await?;
			if !stack_volume_keys(state, &stack).contains(key) {
				return Err(ServerError::VolumeNotFound);
			}
			Ok(Subject::stack(&stack, key))
		}
	}
}

/// The volume a stored policy is about, for jobs and the scheduler, which run
/// without a team. `None` when its owner or volume is gone.
///
/// # Errors
/// A database error.
pub async fn of_policy(
	state: &AppState,
	policy: &super::Policy,
) -> Result<Option<Subject>, sqlx::Error> {
	if let Some(volume_id) = policy.volume_id {
		let Some(volume) = volumes::find(&state.db, volume_id).await? else {
			return Ok(None);
		};
		let project: ProjectId =
			sqlx::query_scalar("SELECT project_id FROM environments WHERE id = $1")
				.bind(volume.environment_id)
				.fetch_one(&state.db)
				.await?;
		return match Subject::volume(&state.db, project, volume, None).await {
			Ok(subject) => Ok(Some(subject)),
			Err(ServerError::Sqlx(e)) => Err(e),
			Err(_) => Ok(None),
		};
	}
	let Some(stack_id) = policy.stack_id else {
		return Ok(None);
	};
	let Some(stack) = stacks::find_by_id(&state.db, stack_id).await? else {
		return Ok(None);
	};
	Ok(Some(Subject::stack(&stack, &policy.label)))
}

/// `[A-Za-z0-9][A-Za-z0-9_.-]*`, at most 60: what a compose volume may be called, and
/// so what a restore may name a new stack volume.
#[must_use]
pub fn valid_volume_key(key: &str) -> bool {
	!key.is_empty()
		&& key.len() <= 60
		&& key.starts_with(|c: char| c.is_ascii_alphanumeric())
		&& key
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}
