//! Where the image of a deployment came from. A deployment that reuses an image (a restart, a
//! rollback, a promotion, a move) sends the agent a local image, which says nothing of the
//! registry or the repository behind it; the facts are kept on the deployment that made it.

use sqlx::PgPool;

use super::{Fact, hosts};
use crate::applications::{Application, BuildStrategy, SourceKind};
use crate::builds;
use crate::deployments::Deployment;
use crate::ids::DeploymentId;

/// Where a deployment's image comes from.
#[derive(Debug)]
pub struct Origin {
	/// [`Fact::key`]s: the image, or the repository; and a static site's builder image.
	pub facts: Vec<String>,
	/// The image to pull instead of the application's tag: the digest that ran, for a
	/// deploy that puts it on a server which does not have it.
	pub pin: Option<String>,
}

/// What `app` is set to run now.
///
/// # Errors
/// Database failures only.
pub async fn current(db: &PgPool, app: &Application) -> Result<Vec<String>, sqlx::Error> {
	let mut facts = Vec::new();
	match app.source_kind {
		SourceKind::Image => facts.extend(app.image.as_deref().map(|i| Fact::Image(i).key())),
		SourceKind::Git => facts.extend(app.repo_url.as_deref().map(|u| Fact::GitRepo(u).key())),
		SourceKind::Upload => {}
	}
	if app.source_kind != SourceKind::Image && app.build_strategy == BuildStrategy::Static {
		let site = builds::static_settings(db, app.id).await?;
		facts.push(Fact::Image(&site.builder_image).key());
	}
	Ok(facts)
}

/// Where the image of the deployment `id` came from: what it recorded, else what its
/// application is set to run.
///
/// # Errors
/// Database failures only.
pub async fn of_deployment(db: &PgPool, id: DeploymentId) -> Result<Vec<String>, sqlx::Error> {
	let row: Option<(Option<Vec<String>>, i64)> =
		sqlx::query_as("SELECT policy_origin, application_id FROM deployments WHERE id = $1")
			.bind(id.0)
			.fetch_optional(db)
			.await?;
	let Some((recorded, app)) = row else {
		return Ok(Vec::new());
	};
	if let Some(facts) = recorded {
		return Ok(facts);
	}
	match crate::applications::find_by_id(db, crate::ids::ApplicationId(app)).await? {
		Some(app) => current(db, &app).await,
		None => Ok(Vec::new()),
	}
}

/// `image` without its tag, at the digest `ran` names.
fn pinned(image: &str, ran: &str) -> Option<String> {
	let digest = ran.split_once('@')?.1;
	let name = image.split('@').next().unwrap_or(image);
	let repository = match name.rsplit_once(':') {
		Some((repository, tag)) if !tag.contains('/') => repository,
		_ => name,
	};
	Some(format!("{repository}@{digest}"))
}

/// Whether `a` and `b` are pulled from one registry, so that one's login may be sent for the
/// other.
#[must_use]
pub fn same_registry(a: &str, b: &str) -> bool {
	hosts::registry_of(a) == hosts::registry_of(b)
}

/// Where the image `deployment` of `app` is about to run comes from. `moved` says it puts
/// what already ran on another server.
///
/// # Errors
/// Database failures only.
pub async fn of(
	db: &PgPool,
	app: &Application,
	deployment: &Deployment,
	moved: bool,
) -> Result<Origin, sqlx::Error> {
	let done = |facts| Origin { facts, pin: None };
	if let Some(tag) = &deployment.image_tag {
		let recorded: Option<Vec<String>> = sqlx::query_scalar(
			"SELECT policy_origin FROM deployments
			WHERE application_id = $1 AND image_tag = $2 AND policy_origin IS NOT NULL
			ORDER BY id DESC LIMIT 1",
		)
		.bind(app.id)
		.bind(tag)
		.fetch_optional(db)
		.await?;
		return Ok(done(match (recorded, deployment.promoted_from) {
			(Some(facts), _) => facts,
			(None, Some(source)) => of_deployment(db, source).await?,
			(None, None) => current(db, app).await?,
		}));
	}
	if moved && app.source_kind == SourceKind::Image {
		let ran: Option<(Option<Vec<String>>, String)> = sqlx::query_as(
			"SELECT policy_origin, image_tag FROM deployments
			WHERE application_id = $1 AND id <> $2 AND image_tag LIKE '%@sha256:%'
				AND (status IN ('running', 'stopped') OR deployed_config IS NOT NULL)
			ORDER BY id DESC LIMIT 1",
		)
		.bind(app.id)
		.bind(deployment.id.0)
		.fetch_optional(db)
		.await?;
		if let Some((recorded, tag)) = ran {
			let facts = match recorded {
				Some(facts) => facts,
				None => current(db, app).await?,
			};
			let image = facts.iter().find_map(|k| match Fact::parse(k)? {
				Fact::Image(image) => Some(image),
				_ => None,
			});
			let pin = image.and_then(|image| pinned(image, &tag));
			return Ok(Origin { facts, pin });
		}
	}
	Ok(done(current(db, app).await?))
}

/// Records where the image of a deployment comes from, as soon as that is decided: a later
/// rollback to it is judged by this, whether it came up or not.
///
/// # Errors
/// Database failures only.
pub async fn record(db: &PgPool, id: DeploymentId, facts: &[String]) -> Result<(), sqlx::Error> {
	sqlx::query("UPDATE deployments SET policy_origin = $2 WHERE id = $1")
		.bind(id.0)
		.bind(facts)
		.execute(db)
		.await?;
	Ok(())
}

/// Records what the container of a deployment ran with.
///
/// # Errors
/// Database failures only.
pub async fn record_facts(
	db: &PgPool,
	id: DeploymentId,
	facts: &[String],
) -> Result<(), sqlx::Error> {
	sqlx::query("UPDATE deployments SET policy_facts = $2 WHERE id = $1")
		.bind(id.0)
		.bind(facts)
		.execute(db)
		.await?;
	Ok(())
}

/// What the deployment `deployment` goes back to ran with: the last one of the application
/// that ran the same image. One marked as run before there were records (`*`) keeps everything
/// only until the application has a real record; then it keeps `origin`, its image or
/// repository and builder image.
///
/// # Errors
/// Database failures only.
pub async fn ran_before(
	db: &PgPool,
	deployment: &Deployment,
	origin: &[String],
) -> Result<Vec<String>, sqlx::Error> {
	let Some(tag) = &deployment.image_tag else {
		return Ok(Vec::new());
	};
	let facts: Option<Vec<String>> = sqlx::query_scalar(
		"SELECT policy_facts FROM deployments
		WHERE application_id = $1 AND image_tag = $2 AND id <> $3 AND policy_facts IS NOT NULL
		ORDER BY id DESC LIMIT 1",
	)
	.bind(deployment.application_id)
	.bind(tag)
	.bind(deployment.id.0)
	.fetch_optional(db)
	.await?;
	let facts = facts.unwrap_or_default();
	if !facts.iter().any(|f| f == super::EVERYTHING) {
		return Ok(facts);
	}
	let recorded: bool = sqlx::query_scalar(
		"SELECT EXISTS (SELECT 1 FROM policy_ran WHERE service = $1 AND NOT $2 = ANY(facts))",
	)
	.bind(format!("app-{}", deployment.application_id))
	.bind(super::EVERYTHING)
	.fetch_one(db)
	.await?;
	Ok(if recorded { origin.to_vec() } else { facts })
}
