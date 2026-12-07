//! The last check before a container is made: the one place every request that creates a
//! container on an agent passes, whatever made it.
//!
//! The per-resource checks ([`super::service`], [`super::required`]) count what a team
//! reserves and give early, friendly refusals. This guard is the safety net under them: a
//! path that forgot a check, a limit written by another route, or a value that slipped past a
//! validator still cannot start a container the accounting does not know. For a **limited** team
//! (one with a CPU or memory limit) it requires of every container spec:
//!
//! - a memory and a CPU limit that are positive and finite (never absent, zero, negative or
//!   NaN: Podman reads zero as unlimited), except a model's CPU, which podkit does not count;
//! - no single container above the team's whole limit of that kind;
//! - a replica count within bounds and not above what the application's settings say;
//! - limits no larger than the ones the accounting charged the resource (its row), and a
//!   resource the accounting does not know is refused;
//! - build limits within the instance's build cap.
//!
//! A team the instance administrator suspended gets none of them: [`active`] refuses every
//! launch first, whatever started it (a deploy, a restart, a scheduled run, a build, a
//! failover), so a suspended team cannot start a container by any path.
//!
//! Every team, limited or not, gets the sanity checks (no zero, negative or NaN limit). The
//! agent refuses those too.
//!
//! The agent client refuses these requests unless they carry an [`Admitted`], which only this
//! module makes: see [`crate::agents::AgentClient::deploy`], `cron_run` and `build`. A test
//! scans the source for the request paths so a new caller cannot skip it.

use proto::{BuildOptions, BuildRequest, CronRunRequest, CronTarget, DeploySpec, Source};
use sqlx::PgPool;

use super::QuotaKind;
use super::required::build_cap;
use super::service::limits;
use crate::error::{AppResult, ServerError};
use crate::ids::TeamId;
use crate::replicas::MAX_REPLICAS;

const MB: i64 = 1024 * 1024;

/// A request the guard let through. Only this module makes one.
#[derive(Debug, Clone, Copy)]
pub struct Admitted<'a, T>(&'a T);

impl<T> Admitted<'_, T> {
	/// What was admitted.
	#[must_use]
	pub const fn get(&self) -> &T {
		self.0
	}
}

/// Refuses the launch of a container for a suspended team. The first thing every `Admitted`
/// request passes.
async fn active(db: &PgPool, team: TeamId) -> AppResult<()> {
	if crate::auth::permission::team_suspended(db, team).await? {
		return Err(ServerError::TeamSuspended);
	}
	Ok(())
}

fn refuse(message: impl Into<String>) -> ServerError {
	ServerError::QuotaExceeded(message.into())
}

/// What a team's limits make of a container.
struct Team {
	cpu_millis: Option<i64>,
	memory_mb: Option<i64>,
}

impl Team {
	async fn of(db: &PgPool, team: TeamId) -> AppResult<Option<Self>> {
		let limits = limits(db, team).await?;
		let (cpu_millis, memory_mb) = (
			limits.get(&QuotaKind::CpuMillis).copied(),
			limits.get(&QuotaKind::MemoryMb).copied(),
		);
		Ok(
			(cpu_millis.is_some() || memory_mb.is_some()).then_some(Self {
				cpu_millis,
				memory_mb,
			}),
		)
	}
}

/// The most memory one container may be given, whoever asks: 1 PiB.
pub const MAX_LIMIT_BYTES: i64 = 1 << 50;

/// A memory limit in bytes as whole megabytes, rounded up: the one conversion every place that
/// counts memory uses. A limit of zero or less, one above [`MAX_LIMIT_BYTES`], or one above the
/// team's own whole limit (`total_mb`, when the team has one) is refused before anything is
/// computed from it, so no value, however large, wraps into a small or negative count.
///
/// # Errors
/// [`ServerError::QuotaExceeded`] saying what is wrong with the limit.
pub fn megabytes_of(what: &str, bytes: i64, total_mb: Option<i64>) -> AppResult<i64> {
	if bytes <= 0 {
		return Err(refuse(format!(
			"{what}: a memory limit must be more than 0 bytes; leave it out for none"
		)));
	}
	if bytes > MAX_LIMIT_BYTES {
		return Err(refuse(format!(
			"{what}: a memory limit of more than 1 PiB is not a limit"
		)));
	}
	let mb = bytes / MB + i64::from(bytes % MB != 0);
	if let Some(total) = total_mb
		&& mb > total
	{
		return Err(refuse(format!(
			"{what}: one container asks for {mb} MB of memory and the team's limit is {total} MB"
		)));
	}
	Ok(mb)
}

/// A CPU limit in cores as thousandths of a core, rounded up: the one conversion every place
/// that counts CPU uses. NaN, infinity, zero or less, anything below [`proto::MIN_CPU_CORES`] (a
/// quota Podman would read as none) and anything above [`proto::MAX_CPU_CORES`] is refused, so a
/// value that is allowed never becomes 0 and none can wrap. A value within a thousandth of a
/// millicore of a whole one is that one, so a limit typed as `0.6` and stored in a `REAL` is 600.
///
/// # Errors
/// [`ServerError::QuotaExceeded`] saying what is wrong with the limit.
#[allow(
	clippy::cast_possible_truncation,
	reason = "bounded by MAX_CPU_CORES: at most 65,536,000"
)]
pub fn cpu_millis_of(what: &str, cores: f64) -> AppResult<i64> {
	if !cores.is_finite() || cores <= 0.0 {
		return Err(refuse(format!(
			"{what}: a CPU limit must be a positive number of cores; leave it out for none"
		)));
	}
	if cores < proto::MIN_CPU_CORES {
		return Err(refuse(format!(
			"{what}: a CPU limit must be at least {} core",
			proto::MIN_CPU_CORES
		)));
	}
	if cores > proto::MAX_CPU_CORES {
		return Err(refuse(format!(
			"{what}: a CPU limit of more than {} cores is not a limit",
			proto::MAX_CPU_CORES
		)));
	}
	let millis = cores * 1000.0;
	let near = millis.round();
	Ok(if (millis - near).abs() < 1e-3 {
		near
	} else {
		millis.ceil()
	} as i64)
}

/// Sanity every limit passes: absent, or within what a limit can be.
fn sane(what: &str, memory: Option<i64>, cpu: Option<f64>) -> AppResult<()> {
	memory.map(|b| megabytes_of(what, b, None)).transpose()?;
	cpu.map(|c| cpu_millis_of(what, c)).transpose()?;
	Ok(())
}

/// What a limited team's container must carry.
fn needed(
	what: &str,
	team: &Team,
	memory: Option<i64>,
	cpu: Option<f64>,
	cpu_optional: bool,
) -> AppResult<(i64, Option<i64>)> {
	let Some(bytes) = memory else {
		return Err(refuse(format!(
			"{what}: this team has a CPU or memory limit, so every container needs a memory limit"
		)));
	};
	let mb = megabytes_of(what, bytes, team.memory_mb)?;
	let millis = match cpu {
		Some(c) => Some(cpu_millis_of(what, c)?),
		None if cpu_optional => None,
		None => {
			return Err(refuse(format!(
				"{what}: this team has a CPU or memory limit, so every container needs a CPU limit"
			)));
		}
	};
	if let (Some(total), Some(m)) = (team.cpu_millis, millis)
		&& m > total
	{
		return Err(refuse(format!(
			"{what}: one container asks for {m} millicores and the team's limit is {total}"
		)));
	}
	Ok((mb, millis))
}

/// The limits the accounting charged the resource a service name stands for: memory in MB and
/// CPU in millicores per container, and how many containers it may run.
struct Charged {
	memory_mb: Option<i64>,
	cpu_millis: Option<i64>,
	copies: i64,
	cpu_optional: bool,
}

fn id_after(service: &str, prefix: &str) -> Option<i64> {
	service
		.strip_prefix(prefix)?
		.split('-')
		.next()?
		.parse()
		.ok()
}

async fn charged(db: &PgPool, team: TeamId, service: &str) -> AppResult<Option<Charged>> {
	let row = |memory: Option<i64>, cpu: Option<f64>, copies, cpu_optional| Charged {
		memory_mb: memory,
		cpu_millis: cpu.map(|c| cpu_millis_of("", c).unwrap_or(i64::MAX)),
		copies,
		cpu_optional,
	};
	if let Some(id) = id_after(service, "app-") {
		let found: Option<(Option<i32>, Option<f32>)> = sqlx::query_as(
			"SELECT a.memory_limit_mb, a.cpu_limit FROM applications a
			JOIN projects p ON p.id = a.project_id WHERE a.id = $1 AND p.team_id = $2",
		)
		.bind(id)
		.bind(team.0)
		.fetch_optional(db)
		.await?;
		let copies = crate::replicas::config(db, crate::ids::ApplicationId(id))
			.await?
			.map_or(1, |c| i64::from(c.replicas));
		return Ok(found.map(|(m, c)| row(m.map(i64::from), c.map(f64::from), copies, false)));
	}
	if let Some(id) = id_after(service, "db-") {
		let found: Option<(Option<i32>, Option<f32>)> = sqlx::query_as(
			"SELECT d.memory_limit_mb, d.cpu_limit FROM databases d
			JOIN projects p ON p.id = d.project_id WHERE d.id = $1 AND p.team_id = $2",
		)
		.bind(id)
		.bind(team.0)
		.fetch_optional(db)
		.await?;
		return Ok(found.map(|(m, c)| row(m.map(i64::from), c.map(f64::from), 1, false)));
	}
	if let Some(id) = id_after(service, "model-") {
		let found: Option<(Option<i32>,)> = sqlx::query_as(
			"SELECT m.memory_limit_mb FROM models m
			JOIN projects p ON p.id = m.project_id WHERE m.id = $1 AND p.team_id = $2",
		)
		.bind(id)
		.bind(team.0)
		.fetch_optional(db)
		.await?;
		return Ok(found.map(|(m,)| row(m.map(i64::from), None, 1, true)));
	}
	if let Some(stack) = id_after(service, "stack-") {
		let name = service
			.strip_prefix("stack-")
			.and_then(|rest| rest.split_once('-'))
			.map(|(_, name)| name);
		let found: Option<(Option<i64>, Option<i64>)> = sqlx::query_as(
			"SELECT ss.memory_mb, ss.cpu_millis FROM stack_services ss
			JOIN stacks s ON s.id = ss.stack_id JOIN projects p ON p.id = s.project_id
			WHERE ss.stack_id = $1 AND ss.name = $2 AND p.team_id = $3",
		)
		.bind(stack)
		.bind(name)
		.bind(team.0)
		.fetch_optional(db)
		.await?;
		return Ok(found.map(|(m, c)| Charged {
			memory_mb: m,
			cpu_millis: c,
			copies: 1,
			cpu_optional: false,
		}));
	}
	Ok(None)
}

/// The most a team's own helper container (the Tailscale node) may ask for.
const SIDECAR_MEMORY_MB: i64 = 256;
const SIDECAR_CPU_MILLIS: i64 = 500;

/// Gives the Tailscale node of a limited team the limits it runs under.
pub fn size_sidecar(spec: &mut DeploySpec) {
	spec.memory_bytes.get_or_insert(128 * MB);
	spec.cpu_cores.get_or_insert(0.25);
}

/// Checks a deploy spec. See the module docs.
///
/// # Errors
/// [`ServerError::QuotaExceeded`] saying which invariant the spec breaks.
pub async fn deploy<'a>(
	db: &PgPool,
	team: TeamId,
	spec: &'a DeploySpec,
) -> AppResult<Admitted<'a, DeploySpec>> {
	active(db, team).await?;
	let what = format!("container {}", spec.service);
	sane(&what, spec.memory_bytes, spec.cpu_cores)?;
	if let Source::Git { options, .. } = &spec.source {
		build_options(db, team, &what, options).await?;
	}
	if let Some(r) = &spec.replicas {
		let max = u32::try_from(MAX_REPLICAS).unwrap_or(10);
		if r.count == 0 || r.count > max || r.max_surge > max || r.max_unavailable > max {
			return Err(refuse(format!(
				"{what}: replicas must be between 1 and {MAX_REPLICAS}"
			)));
		}
	}
	let Some(limited) = Team::of(db, team).await? else {
		return Ok(Admitted(spec));
	};
	let copies = spec.replicas.map_or(1, |r| i64::from(r.count));
	if spec.service.starts_with(proto::TAILSCALE_SERVICE_PREFIX) {
		let (mb, millis) = needed(&what, &limited, spec.memory_bytes, spec.cpu_cores, false)?;
		if mb > SIDECAR_MEMORY_MB || millis.is_some_and(|m| m > SIDECAR_CPU_MILLIS) {
			return Err(refuse(format!(
				"{what}: a helper container may use at most {SIDECAR_MEMORY_MB} MB and {SIDECAR_CPU_MILLIS} millicores"
			)));
		}
		return Ok(Admitted(spec));
	}
	let Some(charged) = charged(db, team, &spec.service).await? else {
		return Err(refuse(format!(
			"{what} is not a resource of this team that its limits account for"
		)));
	};
	let (mb, millis) = needed(
		&what,
		&limited,
		spec.memory_bytes,
		spec.cpu_cores,
		charged.cpu_optional,
	)?;
	if copies > charged.copies {
		return Err(refuse(format!(
			"{what}: {copies} replicas were asked for and the team is charged for {}",
			charged.copies
		)));
	}
	if charged.memory_mb.is_none_or(|m| mb > m) {
		return Err(refuse(format!(
			"{what}: its memory limit ({mb} MB) is not what the team's usage counts"
		)));
	}
	if !charged.cpu_optional
		&& charged
			.cpu_millis
			.is_none_or(|c| millis.is_none_or(|m| m > c))
	{
		return Err(refuse(format!(
			"{what}: its CPU limit is not what the team's usage counts"
		)));
	}
	if let Some(total) = limited.memory_mb
		&& mb.saturating_mul(copies) > total
	{
		return Err(refuse(format!(
			"{what}: {copies} replicas of {mb} MB are more than the team's {total} MB"
		)));
	}
	if let (Some(total), Some(m)) = (limited.cpu_millis, millis)
		&& m.saturating_mul(copies) > total
	{
		return Err(refuse(format!(
			"{what}: {copies} replicas of {m} millicores are more than the team's {total}"
		)));
	}
	Ok(Admitted(spec))
}

/// Checks the limits of a build.
async fn build_options(
	db: &PgPool,
	team: TeamId,
	what: &str,
	options: &BuildOptions,
) -> AppResult<()> {
	sane(what, options.memory_bytes, options.cpu_cores)?;
	let Some(cap) = build_cap(db, team).await? else {
		return Ok(());
	};
	let (Some(bytes), Some(cores)) = (options.memory_bytes, options.cpu_cores) else {
		return Err(refuse(format!(
			"{what}: the build of a team with a CPU or memory limit needs a CPU and a memory cap"
		)));
	};
	if megabytes_of(what, bytes, Some(cap.memory_mb)).is_err()
		|| cpu_millis_of(what, cores)? > cpu_millis_of(what, cap.cpu_cores)?
	{
		return Err(refuse(format!(
			"{what}: the build is above the instance's build cap"
		)));
	}
	Ok(())
}

/// Checks a one-off run: a command in a container that runs already costs nothing new; a
/// one-shot container carries limits like any other.
///
/// # Errors
/// [`ServerError::QuotaExceeded`] saying which invariant the request breaks.
pub async fn cron_run<'a>(
	db: &PgPool,
	team: TeamId,
	request: &'a CronRunRequest,
) -> AppResult<Admitted<'a, CronRunRequest>> {
	active(db, team).await?;
	let CronTarget::Container {
		memory_bytes,
		cpu_cores,
		..
	} = &request.target
	else {
		return Ok(Admitted(request));
	};
	let what = format!("scheduled run {}", request.run_id);
	sane(&what, *memory_bytes, *cpu_cores)?;
	if let Some(limited) = Team::of(db, team).await? {
		needed(&what, &limited, *memory_bytes, *cpu_cores, false)?;
	}
	Ok(Admitted(request))
}

/// Checks a build on a build server.
///
/// # Errors
/// [`ServerError::QuotaExceeded`] saying which invariant the request breaks.
pub async fn build<'a>(
	db: &PgPool,
	team: TeamId,
	request: &'a BuildRequest,
) -> AppResult<Admitted<'a, BuildRequest>> {
	active(db, team).await?;
	build_options(
		db,
		team,
		&format!("build {}", request.service),
		&request.options,
	)
	.await?;
	Ok(Admitted(request))
}
