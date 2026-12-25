//! Writes the clone's configuration: every resource row, in the caller's transaction.
//!
//! Nothing here starts a container. Ids are fresh, names and slugs are the source's with
//! the new environment's slug as a suffix, and what belongs to the source alone is left
//! out: custom domains, webhooks and git hooks, backup schedules, public database ports.

use std::collections::BTreeMap;

use sqlx::PgConnection;

use super::plan::{Snapshot, suffixed};
use super::{Kind, Options, Pair, Secrets};
use crate::applications::{self, NewApplication};
use crate::cron::store::{self as cron_store, NewTask};
use crate::databases::{self, Credentials, NewDatabase};
use crate::environments::{self, Environment};
use crate::error::{AppResult, ServerError};
use crate::ids::{ApplicationId, DatabaseId, ModelId, ProjectId, StackId, TeamId, UserId};
use crate::models::{self, ModelStatus, NewModel};
use crate::networks::{self, ResourceKind};
use crate::policies::Cleared;
use crate::projects::graph::positions;
use crate::projects::overview;
use crate::quotas::required::Required;
use crate::shared_env::resolve;
use crate::shared_env::{self, Scope};
use crate::stacks::{self, NewStack};
use crate::state::AppState;
use crate::{env_vars, external_resources, volumes};

const MAX_LEN: usize = 60;

fn internal(what: &str, e: impl std::fmt::Display) -> ServerError {
	tracing::error!("environment clone: {what}: {e}");
	ServerError::Internal
}

/// Copies `snap` into the new environment `name` / `slug` of `project`. Returns the
/// environment and which new resource came from which.
///
/// # Errors
/// A unique violation (a name or slug is taken), or a database or encryption failure;
/// the caller rolls the transaction back.
///
/// Nothing here may ask the pool for a connection: the caller's transaction holds one, and with
/// every connection held by a transaction that waits for another, nobody would be served. What
/// the copy needs from the pool (`required`, the team's quota demands) is read before the
/// transaction begins.
#[allow(
	clippy::too_many_lines,
	clippy::too_many_arguments,
	reason = "one block per kind of resource, and everything the copy needs is passed in"
)]
pub async fn apply(
	s: &AppState,
	conn: &mut PgConnection,
	user: UserId,
	team: TeamId,
	project: ProjectId,
	snap: &Snapshot,
	name: &str,
	slug: &str,
	options: &Options,
	required: Required,
	cleared: Cleared,
) -> AppResult<(Environment, Vec<Pair>)> {
	let blank = options.secrets == Secrets::Blank;
	let empty = if blank {
		Some(s.secrets.encrypt("").map_err(|e| internal("encrypt", e))?)
	} else {
		None
	};
	let env = environments::insert(&mut *conn, project, name, slug).await?;
	let mut pairs = Vec::new();
	let mut cloned = BTreeMap::new();
	for v in &snap.volumes {
		let id = volumes::copy(&mut *conn, v.id, env.id, v.standalone).await?;
		positions::copy(
			&mut *conn,
			env.id,
			overview::ResourceKind::Volume,
			v.id.0,
			id.0,
		)
		.await?;
		cloned.insert(v.id.0, id);
	}
	// External resources keep their names, so references to them keep working. Blank values
	// are empty literals: not even a secret reference goes along.
	for x in &snap.external {
		let mut x = x.clone();
		if let Some(empty) = &empty {
			for var in &mut x.vars {
				var.source = external_resources::VarSource::Literal;
				var.value.clone_from(empty);
			}
		}
		let id = external_resources::insert(&mut *conn, env.id, &x).await?;
		positions::copy(
			&mut *conn,
			env.id,
			overview::ResourceKind::External,
			x.resource.id.0,
			id.0,
		)
		.await?;
	}
	// The clone's databases have new names, so references to them are moved along.
	let moves: Vec<(&str, String)> = snap
		.databases
		.iter()
		.map(|d| (d.db.name.as_str(), suffixed(&d.db.name, slug, MAX_LEN)))
		.collect();

	for a in &snap.apps {
		let old = &a.app;
		let new = applications::insert(
			&mut *conn,
			NewApplication {
				cleared,
				id: ApplicationId::generate(),
				project_id: project,
				environment_id: env.id,
				server_id: old.server_id,
				name: suffixed(&old.name, slug, MAX_LEN),
				slug: suffixed(&old.slug, slug, MAX_LEN),
				repo_url: old.repo_url.clone(),
				git_ref: old.git_ref.clone(),
				source_kind: old.source_kind,
				image: old.image.clone(),
				registry_auth: if blank {
					None
				} else {
					old.registry_auth.clone()
				},
				deploy_key_id: old.deploy_key_id,
				registry_id: old.registry_id,
				git_token: if blank { None } else { old.git_token.clone() },
				build_strategy: old.build_strategy,
				dockerfile_path: old.dockerfile_path.clone(),
				container_port: old.container_port,
				// The source's webhook would deploy the clone too; a clone starts without one.
				webhook_secret: None,
				memory_limit_mb: required.inherit(old.memory_limit_mb, old.cpu_limit).0,
				cpu_limit: required.inherit(old.memory_limit_mb, old.cpu_limit).1,
				git_provider_id: old.git_provider_id,
				git_repo: old.git_repo.clone(),
			},
		)
		.await?;
		copy_protection(&mut *conn, old.id, new.id, true).await?;
		// The clone builds the same archive as the original.
		crate::uploads::store::copy_latest(&mut *conn, old.id, new.id).await?;
		sqlx::query(
			"INSERT INTO app_static_site (application_id, builder_image, build_command, output_dir, spa) \
			 SELECT $1, builder_image, build_command, output_dir, spa \
			 FROM app_static_site WHERE application_id = $2",
		)
		.bind(new.id)
		.bind(old.id)
		.execute(&mut *conn)
		.await?;
		sqlx::query(
			"UPDATE applications n SET predeploy_command = o.predeploy_command, \
				predeploy_timeout_secs = o.predeploy_timeout_secs \
			 FROM applications o WHERE n.id = $1 AND o.id = $2",
		)
		.bind(new.id)
		.bind(old.id)
		.execute(&mut *conn)
		.await?;
		for v in &a.env_vars {
			// One that does not open is copied as it is: the deploy names it.
			let renamed = if blank || moves.is_empty() {
				None
			} else {
				s.secrets
					.decrypt(&v.value)
					.ok()
					.and_then(|value| resolve::rename_databases(&value, &moves))
					.map(|value| s.secrets.encrypt(&value))
					.transpose()
					.map_err(|e| internal("encrypt", e))?
			};
			let value = empty.as_deref().or(renamed.as_deref()).unwrap_or(&v.value);
			env_vars::upsert(&mut *conn, new.id, &v.key, value).await?;
		}
		for v in &a.volumes {
			if let Some(volume) = cloned.get(&v.id.0) {
				volumes::insert_mount(&mut *conn, *volume, new.id, &v.mount_path, v.read_only)
					.await?;
			}
		}
		for n in &a.networks {
			networks::upsert_member(&mut *conn, *n, ResourceKind::Application, new.id.0, &[])
				.await?;
		}
		pairs.push(Pair {
			kind: Kind::Application,
			source: old.id.0,
			id: new.id.0,
		});
	}

	for d in &snap.databases {
		let old = &d.db;
		let credentials = serde_json::to_string(&Credentials::generate())
			.map_err(|e| internal("credentials", e))?;
		let new = databases::insert(
			&mut *conn,
			NewDatabase {
				cleared,
				id: DatabaseId::generate(),
				project_id: project,
				environment_id: env.id,
				server_id: old.server_id,
				name: suffixed(&old.name, slug, MAX_LEN),
				engine: old.engine,
				version: old.version.clone(),
				credentials: s
					.secrets
					.encrypt(&credentials)
					.map_err(|e| internal("encrypt", e))?,
				// A public port is unique per server and belongs to the source.
				public_port: None,
				memory_limit_mb: required.inherit(old.memory_limit_mb, old.cpu_limit).0,
				cpu_limit: required.inherit(old.memory_limit_mb, old.cpu_limit).1,
			},
		)
		.await?;
		crate::databases::pooler::copy(&mut *conn, s, old.id, new.id).await?;
		for n in &d.networks {
			networks::upsert_member(&mut *conn, *n, ResourceKind::Database, new.id.0, &[]).await?;
		}
		pairs.push(Pair {
			kind: Kind::Database,
			source: old.id.0,
			id: new.id.0,
		});
	}

	for st in &snap.stacks {
		let old = &st.stack;
		let env_blob = if blank {
			let mut vars =
				stacks::decrypt_env(&s.secrets, old).map_err(|e| internal("stack env", e))?;
			vars.values_mut().for_each(String::clear);
			stacks::encrypt_env(&s.secrets, &vars)?
		} else if !moves.is_empty()
			&& let Ok(mut vars) = stacks::decrypt_env(&s.secrets, old)
		{
			for value in vars.values_mut() {
				if let Some(renamed) = resolve::rename_databases(value, &moves) {
					*value = renamed;
				}
			}
			stacks::encrypt_env(&s.secrets, &vars)?
		} else {
			old.env.clone()
		};
		let new = stacks::insert(
			&mut *conn,
			NewStack {
				cleared,
				id: StackId::generate(),
				project_id: project,
				environment_id: env.id,
				server_id: old.server_id,
				name: suffixed(&old.name, slug, MAX_LEN),
				slug: suffixed(&old.slug, slug, MAX_LEN),
				compose_yaml: old.compose_yaml.clone(),
				env: env_blob,
				files: old.files.clone(),
				source: old.source.clone(),
				registry_id: old.registry_id,
			},
		)
		.await?;
		for n in &st.networks {
			networks::upsert_member(&mut *conn, *n, ResourceKind::Stack, new.id.0, &[]).await?;
		}
		pairs.push(Pair {
			kind: Kind::Stack,
			source: old.id.0,
			id: new.id.0,
		});
	}

	for m in &snap.models {
		let old = &m.model;
		let new = models::insert(
			&mut *conn,
			NewModel {
				cleared,
				id: ModelId::generate(),
				project_id: project,
				environment_id: env.id,
				server_id: old.server_id,
				model_files_id: old.model_files_id,
				name: suffixed(&old.name, slug, MAX_LEN),
				slug: suffixed(&old.slug, slug, MAX_LEN),
				engine: old.engine,
				image: old.image.clone(),
				port: old.port,
				model_path: old.model_path.clone(),
				served_name: old.served_name.clone(),
				context_size: old.context_size,
				gpu: old.gpu,
				extra_args: old.extra_args.0.clone(),
				memory_limit_mb: old.memory_limit_mb,
			},
		)
		.await?;
		// Nothing is loading yet: it waits, stopped, until a deploy or a start.
		if !options.deploy {
			models::set_status(&mut *conn, new.id, ModelStatus::Stopped, None).await?;
		}
		for n in &m.networks {
			networks::upsert_member(&mut *conn, *n, ResourceKind::Model, new.id.0, &[]).await?;
		}
		pairs.push(Pair {
			kind: Kind::Model,
			source: old.id.0,
			id: new.id.0,
		});
	}

	// Links follow the models: one to a model of the source environment goes to its clone.
	for a in &snap.apps {
		let Some(new_app) = pair_of(&pairs, Kind::Application, a.app.id.0) else {
			continue;
		};
		for link in &a.links {
			let target = pair_of(&pairs, Kind::Model, link.model_id.0).unwrap_or(link.model_id.0);
			sqlx::query(
				"INSERT INTO application_models (application_id, model_id, is_default)
				VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
			)
			.bind(new_app)
			.bind(target)
			.bind(link.is_default)
			.execute(&mut *conn)
			.await?;
		}
	}

	// Scheduled tasks follow the applications: one that runs in an app runs in its clone.
	// They start paused; the job switches them on when the clone deploys.
	for t in &snap.cron {
		let application_id = t
			.application_id
			.map(|a| ApplicationId(pair_of(&pairs, Kind::Application, a.0).unwrap_or(a.0)));
		let new = cron_store::insert_task(
			&mut *conn,
			&NewTask {
				project_id: project,
				environment_id: env.id,
				server_id: t.server_id,
				application_id,
				name: t.name.clone(),
				kind: t.kind,
				image: t.image.clone(),
				command: t.command.clone(),
				schedule: t.schedule.clone(),
				timezone: t.timezone.clone(),
				timeout_s: t.timeout_s,
				concurrency: t.concurrency,
				max_retries: t.max_retries,
				retry_backoff_s: t.retry_backoff_s,
				enabled: false,
				next_run_at: None,
			},
		)
		.await?;
		pairs.push(Pair {
			kind: Kind::Cron,
			source: t.id.0,
			id: new.id.0,
		});
	}

	// Shared variables of the environment's own scope.
	for v in &snap.shared {
		let value = match (&empty, v.is_secret) {
			(Some(empty), true) => empty.as_slice(),
			_ => v.value.as_slice(),
		};
		shared_env::upsert(
			&mut *conn,
			Scope::Environment(team, project, env.id),
			&v.key,
			value,
			v.is_secret,
			user,
		)
		.await?;
	}

	// Canvas places follow the nodes.
	for pair in &pairs {
		let kind = match pair.kind {
			Kind::Application => overview::ResourceKind::Application,
			Kind::Database => overview::ResourceKind::Database,
			Kind::Stack => overview::ResourceKind::Stack,
			Kind::Model => overview::ResourceKind::Model,
			Kind::Cron => continue,
		};
		positions::copy(&mut *conn, env.id, kind, pair.source, pair.id).await?;
	}

	// The private network of the environment, as private as the source's.
	for n in &snap.env_networks {
		let made = networks::ensure_environment(&mut *conn, env.id, n.server_id).await?;
		if n.internal {
			sqlx::query("UPDATE networks SET internal = TRUE WHERE id = $1")
				.bind(made.id)
				.execute(&mut *conn)
				.await?;
		}
	}
	Ok((env, pairs))
}

/// The id made from the source resource `source` of `kind`.
#[must_use]
pub fn pair_of(pairs: &[Pair], kind: Kind, source: i64) -> Option<i64> {
	pairs
		.iter()
		.find(|p| p.kind == kind && p.source == source)
		.map(|p| p.id)
}

/// The copy is reached as narrowly as its source: internal only, the same allow and deny
/// lists, and (with `users`) the same basic-auth users with their passwords as stored.
pub(crate) async fn copy_protection(
	conn: &mut PgConnection,
	from: ApplicationId,
	to: ApplicationId,
	users: bool,
) -> AppResult<()> {
	sqlx::query(
		"INSERT INTO access_rules (application_id, allow_cidrs, deny_cidrs, rate_average, \
		 rate_burst, max_body_mb, security_headers, internal_only, redirect_https) \
		 SELECT $1, allow_cidrs, deny_cidrs, rate_average, rate_burst, max_body_mb, \
		 security_headers, internal_only, redirect_https FROM access_rules \
		 WHERE application_id = $2",
	)
	.bind(to)
	.bind(from)
	.execute(&mut *conn)
	.await?;
	if users {
		sqlx::query(
			"INSERT INTO access_users (application_id, username, password_hash) \
			 SELECT $1, username, password_hash FROM access_users WHERE application_id = $2",
		)
		.bind(to)
		.bind(from)
		.execute(conn)
		.await?;
	}
	Ok(())
}
