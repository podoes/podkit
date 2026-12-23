//! Backups: the team's S3 destinations (`targets`) and the Backups tab of a database
//! (`history`: schedule, history, back up now, restore; `drills`: restore drills) and a
//! volume's own page (`volume`).

use axum::Router;

use crate::extract::TeamCtx;
use podkit_core::ids::{DatabaseId, ProjectId};
use podkit_core::state::AppState;

mod drills;
pub(crate) mod history;
mod targets;
#[cfg(test)]
mod tests;
mod volume;
pub(crate) use volume::{kind_of as volume_kind, new_dialog as new_volume_dialog};

pub fn router() -> Router<AppState> {
	Router::new()
		.merge(targets::router())
		.merge(history::router())
		.merge(drills::router())
		.merge(volume::router())
}

/// The applications that hold a database's address, by name, for a dialog that says who is
/// affected. Somebody who may not read variables gets no names.
pub(super) async fn consumer_names(
	s: &AppState,
	ctx: &TeamCtx,
	project: ProjectId,
	database: DatabaseId,
) -> Vec<String> {
	podkit_core::databases::service::consumers(s, ctx.user.id, ctx.team.id, project, database)
		.await
		.map(|found| found.into_iter().map(|c| c.name).collect())
		.unwrap_or_default()
}
